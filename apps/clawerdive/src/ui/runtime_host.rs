//! Live desktop UI runtime host: bridges bounded UI channels to the real
//! `SessionEngine`, confirmations, overlay, MCP router, telemetry and DPAPI
//! configuration reloads.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use dive_core::config::{AppConfig, ExecutionMode, UiConfigMetadata, VadMode};
use dive_core::events::RuntimeEvent;
use dive_core::logging::{init_logging_with_counter, LoggingGuard};
use dive_core::metrics::MetricsRegistry;
use dive_core::secret::LogRedactor;
use dive_core::state::SessionState;
use dive_core::telemetry::TelemetryWriter;
use dive_mcp::McpServerStatus;
use dive_providers::realtime::{
    RealtimeModality, RealtimeProvider, RealtimeSessionConfig, WireTraceSink,
};
use dive_providers::BoxFuture;
use dive_safety::PrivacyFilter;
use dive_windows::dpapi::EncryptedSecretVault;
use tokio::sync::{broadcast, mpsc as tokio_mpsc, oneshot};
use tokio::task::JoinHandle as TokioJoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cli::{
    build_grounding_provider, build_realtime_provider, build_system_prompt,
    load_app_config_with_dpapi_overrides, load_optional_mcp_router, ChannelConfirmationHandler,
    PendingConfirmation,
};
use crate::runtime::{
    core_tool_definitions, ConfirmationHandler, EngineDependencies, EngineOptions, SessionEngine,
};
use crate::ui::bridge::{
    UiCommand, UiLaunchConfig, UiUpdate, UI_COMMAND_CAPACITY, UI_UPDATE_CAPACITY,
};

/// Options parsed from `--run-ui` (or the no-argument default desktop launch).
#[derive(Debug, Clone, Default)]
pub struct RunUiOptions {
    pub config_path: Option<String>,
    pub provider: Option<String>,
    pub dry_run: bool,
    pub no_capture: bool,
    pub trace_wire: bool,
}

/// Runtime cleanup hook for capture sessions (Windows capture guard in
/// production, lightweight mock in tests).
pub(crate) trait CaptureStopper: Send {
    fn stop(&mut self) -> Result<(), String>;
}

#[cfg(target_os = "windows")]
impl CaptureStopper for crate::runtime::win_adapter::WindowsCaptureGuard {
    fn stop(&mut self) -> Result<(), String> {
        crate::runtime::win_adapter::WindowsCaptureGuard::stop(self)
    }
}

/// One live engine session returned by a [`RuntimeSessionFactory`].
pub(crate) struct RuntimeSession {
    pub engine: SessionEngine,
    pub confirm_rx: tokio_mpsc::Receiver<PendingConfirmation>,
    pub metrics: Arc<MetricsRegistry>,
    pub mcp_statuses: Vec<McpServerStatus>,
    pub active_realtime: String,
    pub active_grounding: String,
    pub redactor: Arc<LogRedactor>,
    pub capture_guard: Option<Box<dyn CaptureStopper>>,
    pub overlay_capture_excluded: bool,
}

/// Parameters for creating or hot-switching one runtime session.
#[derive(Debug, Clone)]
pub(crate) struct SessionBuildRequest {
    pub realtime_override: Option<String>,
    pub grounding_override: Option<String>,
    pub mode: ExecutionMode,
}

/// Factory boundary that lets the core host loop be tested offline without
/// any network or Win32 dependencies.
pub(crate) trait RuntimeSessionFactory: Send {
    fn build<'a>(
        &'a mut self,
        request: SessionBuildRequest,
    ) -> BoxFuture<'a, Result<RuntimeSession, String>>;
    fn metrics(&self) -> Arc<MetricsRegistry>;
    fn redactor(&self) -> Arc<LogRedactor> {
        Arc::new(LogRedactor::default())
    }
    fn on_mode_changed(&mut self, _mode: ExecutionMode) {}
    fn finish(&mut self) {}
}

/// Production factory: strict config + DPAPI reload, logging/telemetry (once),
/// providers, MCP router, Windows runtime parts and SessionEngine startup.
struct LiveRuntimeFactory {
    options: RunUiOptions,
    metrics: Arc<MetricsRegistry>,
    telemetry: Option<Arc<TelemetryWriter>>,
    logging_guard: Option<LoggingGuard>,
    redactor: Arc<LogRedactor>,
}

impl LiveRuntimeFactory {
    fn new(options: RunUiOptions) -> Self {
        Self {
            options,
            metrics: Arc::new(MetricsRegistry::new()),
            telemetry: None,
            logging_guard: None,
            redactor: Arc::new(LogRedactor::default()),
        }
    }

    fn redact(&self, message: &str) -> String {
        self.redactor.redact(message)
    }

    async fn build_inner(
        &mut self,
        request: SessionBuildRequest,
    ) -> Result<RuntimeSession, String> {
        let loaded = load_app_config_with_dpapi_overrides(
            self.options.config_path.as_deref(),
            request.realtime_override.as_deref(),
            request.grounding_override.as_deref(),
        )
        .map_err(|error| self.redact(&format!("加载配置失败: {error}")))?;
        let config = loaded.config;
        let secrets = config.collect_secret_values();
        let redactor = Arc::new(LogRedactor::new(secrets.clone()));
        self.redactor = Arc::clone(&redactor);

        let mut logging_config = config.logging.clone();
        if self.options.trace_wire {
            logging_config.trace_wire = true;
        }
        // Global tracing is initialized at most once for the lifetime of this
        // runtime host (subsequent provider hot-switches reuse the guard).
        if self.logging_guard.is_none() {
            let guard = init_logging_with_counter(
                &logging_config,
                &secrets,
                self.metrics.dropped_log_counter(),
            )
            .map_err(|error| redactor.redact(&format!("初始化日志失败: {error}")))?;
            self.logging_guard = Some(guard);
        }
        if self.telemetry.is_none() {
            let writer =
                TelemetryWriter::open(&logging_config, &secrets, Arc::clone(&self.metrics))
                    .map_err(|error| redactor.redact(&format!("初始化遥测失败: {error}")))?;
            self.telemetry = Some(Arc::new(writer));
        }
        let Some(telemetry) = self.telemetry.clone() else {
            return Err("初始化遥测失败: 遥测写入器不可用".to_owned());
        };
        let wire_sink: Option<WireTraceSink> = if logging_config.trace_wire {
            let writer = Arc::clone(&telemetry);
            Some(Arc::new(move |direction, value| {
                writer.write_wire(direction, value);
            }))
        } else {
            None
        };

        let provider_name = config.realtime.active_provider.clone();
        let provider_config = config
            .realtime
            .providers
            .get(&provider_name)
            .cloned()
            .ok_or_else(|| {
                redactor.redact(&format!("未找到 realtime provider `{provider_name}`"))
            })?;
        let voice = provider_config
            .voice
            .clone()
            .filter(|value| !value.trim().is_empty());
        let vad_mode = provider_config.vad_mode.unwrap_or(VadMode::SemanticVad);
        let session = RealtimeSessionConfig {
            modalities: vec![RealtimeModality::Text, RealtimeModality::Audio],
            instructions: Some(build_system_prompt(config.safety.confirm_high_risk)),
            voice,
            input_audio_format: Some("pcm".to_owned()),
            vad_mode,
            tools: core_tool_definitions(),
        };
        let provider = build_realtime_provider(&provider_name, provider_config, wire_sink.clone())
            .map_err(|error| redactor.redact(&format!("创建实时 Provider 失败: {error}")))?;

        let grounding_name = config.grounding.active_provider.clone();
        let grounding_config = config.grounding.providers.get(&grounding_name).cloned();
        let grounding =
            build_grounding_provider(&grounding_name, grounding_config, wire_sink.clone());
        let privacy_filter = Arc::new(
            PrivacyFilter::from_patterns(&config.safety.privacy_window_patterns)
                .map_err(|error| redactor.redact(&format!("隐私窗口正则无效: {error}")))?,
        );
        let mcp = load_optional_mcp_router().await;
        let mcp_statuses = mcp.statuses;
        let mcp_router = mcp.router;

        #[cfg(target_os = "windows")]
        let parts = crate::runtime::win_adapter::build_runtime_parts(
            &config,
            self.options.dry_run,
            self.options.no_capture,
            Arc::clone(&self.metrics),
        )
        .map_err(|error| redactor.redact(&format!("初始化 Windows 运行时失败: {error}")))?;
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (&config, &grounding, &privacy_filter, &mcp_router);
            return Err("实时桌面宿主仅支持 Windows".to_owned());
        }

        #[cfg(target_os = "windows")]
        {
            let (confirm_tx, confirm_rx) = tokio_mpsc::channel::<PendingConfirmation>(4);
            let confirmation: Arc<dyn ConfirmationHandler> =
                Arc::new(ChannelConfirmationHandler::new(confirm_tx));
            let mut capture_guard: Option<Box<dyn CaptureStopper>> = parts
                .capture_guard
                .map(|guard| Box::new(guard) as Box<dyn CaptureStopper>);
            let dependencies = EngineDependencies {
                executor: parts.executor,
                confirmation,
                kill_switch_factory: parts.kill_switch_factory,
                frames: parts.frames,
                force_encode: parts.force_encode,
                metrics: Some(Arc::clone(&self.metrics)),
                telemetry: Some(Arc::clone(&telemetry)),
                redactor: Some(Arc::clone(&redactor)),
                grounding,
                high_res_frame: parts.high_res_frame,
                ocr: parts.ocr,
                grounding_max_width: config.capture.grounding_max_width,
                jpeg_quality: config.capture.jpeg_quality,
                privacy_filter: Some(privacy_filter),
                capture_signals: parts.capture_signals,
                stream_max_width: config.capture.stream_max_width,
                mcp_router,
                overlay: parts.overlay,
                realtime_provider: Some(Arc::clone(&provider)),
            };
            let engine_options = EngineOptions {
                mode: request.mode,
                confirm_high_risk: config.safety.confirm_high_risk,
                idle_fps: config.capture.idle_fps,
                include_sensitive_content: config.logging.include_sensitive_content,
                verify_delay_ms: config
                    .capture
                    .verify_delays_ms
                    .first()
                    .copied()
                    .unwrap_or(250),
                max_tool_rounds: config.general.max_tool_rounds,
                cursor_glide_delay_ms: 360,
            };
            let engine = match SessionEngine::start(
                provider.as_ref() as &dyn RealtimeProvider,
                session,
                dependencies,
                engine_options,
            )
            .await
            {
                Ok(engine) => engine,
                Err(error) => {
                    if let Some(guard) = capture_guard.as_mut() {
                        let _ = guard.stop();
                    }
                    return Err(redactor.redact(&format!("启动实时会话失败: {error}")));
                }
            };
            let overlay_capture_excluded = engine.overlay_capture_excluded();
            Ok(RuntimeSession {
                engine,
                confirm_rx,
                metrics: Arc::clone(&self.metrics),
                mcp_statuses,
                active_realtime: provider_name,
                active_grounding: grounding_name,
                redactor,
                capture_guard,
                overlay_capture_excluded,
            })
        }
    }
}

impl RuntimeSessionFactory for LiveRuntimeFactory {
    fn build<'a>(
        &'a mut self,
        request: SessionBuildRequest,
    ) -> BoxFuture<'a, Result<RuntimeSession, String>> {
        Box::pin(async move { self.build_inner(request).await })
    }

    fn metrics(&self) -> Arc<MetricsRegistry> {
        Arc::clone(&self.metrics)
    }

    fn redactor(&self) -> Arc<LogRedactor> {
        Arc::clone(&self.redactor)
    }

    fn finish(&mut self) {
        if let Some(writer) = self.telemetry.as_ref() {
            writer.flush();
            writer.shutdown();
        }
        if let Some(guard) = self.logging_guard.as_ref() {
            guard.flush();
        }
    }
}

struct HostState {
    pending_confirmation: Option<PendingUiConfirmation>,
    next_confirm_id: u64,
    pending_mode: Option<ExecutionMode>,
    current_realtime: String,
    current_grounding: String,
    mode: ExecutionMode,
}

struct PendingUiConfirmation {
    confirm_id: u64,
    reply: oneshot::Sender<bool>,
}

enum IdleAction {
    Shutdown,
    Switch {
        realtime: Option<String>,
        grounding: Option<String>,
    },
}

struct TurnOutcome {
    shutdown: bool,
}

struct EventTask {
    shutdown: CancellationToken,
    handle: TokioJoinHandle<()>,
}

impl EventTask {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.handle.await;
    }
}

struct ActiveSession {
    engine: SessionEngine,
    confirm_rx: tokio_mpsc::Receiver<PendingConfirmation>,
    metrics: Arc<MetricsRegistry>,
    mcp_statuses: Vec<McpServerStatus>,
    active_realtime: String,
    active_grounding: String,
    redactor: Arc<LogRedactor>,
    capture_guard: Option<Box<dyn CaptureStopper>>,
    event_task: EventTask,
}

/// Bounded worker handle returned to the desktop UI launcher.
pub struct RuntimeHost {
    pub launch_config: UiLaunchConfig,
    pub command_tx: SyncSender<UiCommand>,
    pub update_rx: Receiver<UiUpdate>,
    pub worker: Option<JoinHandle<()>>,
}

impl RuntimeHost {
    /// Spawn the dedicated `clawerdive-ui-runtime` thread and Tokio runtime.
    pub fn spawn(options: RunUiOptions) -> Result<Self, String> {
        let launch_config = build_initial_launch_config(&options);
        let (command_tx, command_rx) = sync_channel::<UiCommand>(UI_COMMAND_CAPACITY);
        let (update_tx, update_rx) = sync_channel::<UiUpdate>(UI_UPDATE_CAPACITY);
        let worker_options = options.clone();
        let worker = thread::Builder::new()
            .name("clawerdive-ui-runtime".to_owned())
            .spawn(move || run_runtime_worker(worker_options, command_rx, update_tx))
            .map_err(|error| format!("failed to spawn runtime host thread: {error}"))?;
        Ok(Self {
            launch_config,
            command_tx,
            update_rx,
            worker: Some(worker),
        })
    }
}

fn run_runtime_worker(
    options: RunUiOptions,
    command_rx: Receiver<UiCommand>,
    update_tx: SyncSender<UiUpdate>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let message = format!("初始化后台 Tokio 运行时失败: {error}");
            let _ = update_tx.try_send(UiUpdate::ErrorBanner(message));
            let _ = update_tx.try_send(UiUpdate::StateChanged(SessionState::Idle));
            return;
        }
    };
    runtime.block_on(async move {
        run_runtime_host_entry(options, command_rx, update_tx).await;
    });
}

async fn run_runtime_host_entry(
    options: RunUiOptions,
    command_rx: Receiver<UiCommand>,
    update_tx: SyncSender<UiUpdate>,
) {
    let launch_config = build_initial_launch_config(&options);
    let (tokio_cmd_tx, tokio_cmd_rx) = tokio_mpsc::channel::<UiCommand>(UI_COMMAND_CAPACITY);
    let bridge_stop = Arc::new(AtomicBool::new(false));
    let bridge_stop_thread = Arc::clone(&bridge_stop);
    let bridge = thread::Builder::new()
        .name("clawerdive-ui-cmd-bridge".to_owned())
        .spawn(move || loop {
            if bridge_stop_thread.load(Ordering::Acquire) {
                break;
            }
            match command_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(command) => {
                    if tokio_cmd_tx.blocking_send(command).is_err() {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        });
    let bridge = match bridge {
        Ok(handle) => Some(handle),
        Err(error) => {
            emit_error_banner(
                &update_tx,
                &LogRedactor::default(),
                &format!("启动命令桥接线程失败: {error}"),
            )
            .await;
            emit_critical_update(&update_tx, UiUpdate::StateChanged(SessionState::Idle)).await;
            None
        }
    };
    let mut factory = LiveRuntimeFactory::new(options);
    run_host_loop(&mut factory, &update_tx, tokio_cmd_rx, &launch_config).await;
    bridge_stop.store(true, Ordering::Release);
    if let Some(bridge) = bridge {
        let _ = bridge.join();
    }
}

fn build_initial_launch_config(options: &RunUiOptions) -> UiLaunchConfig {
    let path = options
        .config_path
        .as_ref()
        .map(PathBuf::from)
        .or_else(AppConfig::discover_config_path);
    let metadata = path
        .as_ref()
        .and_then(|path| AppConfig::inspect_ui_metadata_from_file(path).ok())
        .unwrap_or_else(default_ui_metadata);
    let mut active_realtime = metadata.active_realtime;
    let mut available_realtime = metadata.available_realtime;
    if let Some(override_name) = options
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        active_realtime = override_name.to_owned();
        if !available_realtime
            .iter()
            .any(|provider| provider == override_name)
        {
            available_realtime.push(override_name.to_owned());
            available_realtime.sort();
        }
    }
    if active_realtime.trim().is_empty() {
        active_realtime = available_realtime.first().cloned().unwrap_or_default();
    }
    let mut active_grounding = metadata.active_grounding;
    let available_grounding = metadata.available_grounding;
    if active_grounding.trim().is_empty() {
        active_grounding = available_grounding.first().cloned().unwrap_or_default();
    }
    UiLaunchConfig {
        mode: metadata.mode,
        hotkey_toggle: if metadata.hotkey_toggle.trim().is_empty() {
            "Ctrl+Shift+Space".to_owned()
        } else {
            metadata.hotkey_toggle
        },
        active_realtime,
        available_realtime,
        active_grounding,
        available_grounding,
        confirm_high_risk: metadata.confirm_high_risk,
        overlay_capture_excluded: true,
        mcp_statuses: Vec::new(),
        secret_vault_path: EncryptedSecretVault::default_vault_path(),
    }
}

fn default_ui_metadata() -> UiConfigMetadata {
    UiConfigMetadata {
        mode: ExecutionMode::Drive,
        hotkey_toggle: "Ctrl+Shift+Space".to_owned(),
        active_realtime: String::new(),
        available_realtime: Vec::new(),
        active_grounding: String::new(),
        available_grounding: Vec::new(),
        confirm_high_risk: true,
    }
}

fn emit_update(update_tx: &SyncSender<UiUpdate>, update: UiUpdate) {
    if update_tx.try_send(update).is_err() {
        tracing::debug!("desktop UI update queue is full or disconnected; dropping update");
    }
}

/// Critical control updates tolerate a temporarily full UI queue by retrying
/// briefly (20 × 15 ms = ~300 ms, beyond the 120 ms hidden-window poll period)
/// while preserving strict ordering and never blocking indefinitely.
async fn emit_critical_update(update_tx: &SyncSender<UiUpdate>, update: UiUpdate) {
    match update_tx.try_send(update) {
        Ok(()) => {}
        Err(TrySendError::Disconnected(_)) => {}
        Err(TrySendError::Full(mut pending)) => {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(15)).await;
                match update_tx.try_send(pending) {
                    Ok(()) => return,
                    Err(TrySendError::Disconnected(_)) => return,
                    Err(TrySendError::Full(value)) => pending = value,
                }
            }
            tracing::warn!(
                "desktop UI update queue stayed full; dropping critical update after retry budget"
            );
        }
    }
}

async fn emit_error_banner(
    update_tx: &SyncSender<UiUpdate>,
    redactor: &LogRedactor,
    message: &str,
) {
    emit_critical_update(update_tx, UiUpdate::ErrorBanner(redactor.redact(message))).await;
}

fn emit_stats_and_mcp(
    update_tx: &SyncSender<UiUpdate>,
    metrics: &Arc<MetricsRegistry>,
    mcp_statuses: &[McpServerStatus],
) {
    emit_update(update_tx, UiUpdate::StatsSnapshot(metrics.snapshot()));
    emit_update(update_tx, UiUpdate::McpStatuses(mcp_statuses.to_vec()));
}

fn reject_pending(pending: &mut Option<PendingUiConfirmation>) {
    if let Some(pending) = pending.take() {
        let _ = pending.reply.send(false);
    }
}

fn resolve_pending(pending: &mut Option<PendingUiConfirmation>, action_id: u64, approved: bool) {
    if pending
        .as_ref()
        .is_some_and(|current| current.confirm_id == action_id)
    {
        if let Some(pending) = pending.take() {
            let _ = pending.reply.send(approved);
        }
    }
}

fn spawn_event_task(
    mut event_rx: broadcast::Receiver<RuntimeEvent>,
    update_tx: SyncSender<UiUpdate>,
    redactor: Arc<LogRedactor>,
) -> EventTask {
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let handle = tokio::spawn(async move {
        let mut delta_buffer = String::new();
        let mut flush_deadline = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    if !delta_buffer.is_empty() {
                        let batch = std::mem::take(&mut delta_buffer);
                        emit_update(&update_tx, UiUpdate::AssistantDelta(batch));
                    }
                    break;
                }
                _ = tokio::time::sleep_until(flush_deadline), if !delta_buffer.is_empty() => {
                    let batch = std::mem::take(&mut delta_buffer);
                    emit_update(&update_tx, UiUpdate::AssistantDelta(batch));
                }
                event = event_rx.recv() => match event {
                    Ok(RuntimeEvent::AssistantTextDelta { text }) => {
                        if delta_buffer.is_empty() {
                            flush_deadline =
                                tokio::time::Instant::now() + Duration::from_millis(50);
                        }
                        delta_buffer.push_str(&text);
                    }
                    Ok(event) => {
                        // Preserve strict ordering: flush buffered deltas before
                        // forwarding any non-delta event.
                        if !delta_buffer.is_empty() {
                            let batch = std::mem::take(&mut delta_buffer);
                            emit_update(&update_tx, UiUpdate::AssistantDelta(batch));
                        }
                        match event {
                            RuntimeEvent::StateChanged { to, .. } => {
                                emit_critical_update(&update_tx, UiUpdate::StateChanged(to)).await;
                            }
                            RuntimeEvent::AssistantTextDone { text } => {
                                emit_critical_update(&update_tx, UiUpdate::AssistantDone(text)).await;
                            }
                            RuntimeEvent::ToolStarted { tool_name, .. } => {
                                emit_update(
                                    &update_tx,
                                    UiUpdate::ToolActivity {
                                        tool_name,
                                        running: true,
                                        success: None,
                                    },
                                );
                            }
                            RuntimeEvent::ToolFinished { tool_name, success, .. } => {
                                emit_update(
                                    &update_tx,
                                    UiUpdate::ToolActivity {
                                        tool_name,
                                        running: false,
                                        success: Some(success),
                                    },
                                );
                            }
                            RuntimeEvent::PrivacyPauseChanged { paused, reason } => {
                                emit_critical_update(
                                    &update_tx,
                                    UiUpdate::PrivacyPaused { paused, reason },
                                )
                                .await;
                            }
                            RuntimeEvent::ProviderError { message } => {
                                emit_critical_update(
                                    &update_tx,
                                    UiUpdate::ErrorBanner(redactor.redact(&message)),
                                )
                                .await;
                            }
                            RuntimeEvent::Aborted { reason } => {
                                emit_critical_update(
                                    &update_tx,
                                    UiUpdate::StateChanged(SessionState::Aborted),
                                )
                                .await;
                                emit_critical_update(
                                    &update_tx,
                                    UiUpdate::AssistantDone(format!(
                                        "已急停：{}",
                                        redactor.redact(&reason)
                                    )),
                                )
                                .await;
                            }
                            RuntimeEvent::TaskPlanUpdated { summary } => {
                                emit_critical_update(
                                    &update_tx,
                                    UiUpdate::TaskPlanUpdated(summary),
                                )
                                .await;
                            }
                            RuntimeEvent::TurnBudgetReached {
                                completed_rounds,
                                max_rounds,
                            } => {
                                emit_critical_update(
                                    &update_tx,
                                    UiUpdate::TurnBudgetReached {
                                        completed_rounds,
                                        max_rounds,
                                    },
                                )
                                .await;
                            }
                            // Confirmation publication is owned solely by
                            // confirm_rx in the host loop (single source of
                            // truth for confirm IDs).
                            RuntimeEvent::ConfirmationRequested { .. }
                            | RuntimeEvent::SessionStopped
                            | RuntimeEvent::AssistantTextDelta { .. } => {}
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        if !delta_buffer.is_empty() {
                            let batch = std::mem::take(&mut delta_buffer);
                            emit_update(&update_tx, UiUpdate::AssistantDelta(batch));
                        }
                        break;
                    }
                }
            }
        }
    });
    EventTask { shutdown, handle }
}

fn attach_session(session: RuntimeSession, update_tx: &SyncSender<UiUpdate>) -> ActiveSession {
    let RuntimeSession {
        engine,
        confirm_rx,
        metrics,
        mcp_statuses,
        active_realtime,
        active_grounding,
        redactor,
        capture_guard,
        overlay_capture_excluded,
    } = session;
    tracing::info!(
        overlay_capture_excluded,
        realtime = %active_realtime,
        grounding = %active_grounding,
        "desktop UI runtime session attached"
    );
    let event_rx = engine.subscribe_events();
    let event_task = spawn_event_task(event_rx, update_tx.clone(), Arc::clone(&redactor));
    ActiveSession {
        engine,
        confirm_rx,
        metrics,
        mcp_statuses,
        active_realtime,
        active_grounding,
        redactor,
        capture_guard,
        event_task,
    }
}

async fn stop_active_session(session: ActiveSession) {
    let ActiveSession {
        engine,
        event_task,
        capture_guard,
        redactor,
        ..
    } = session;
    event_task.stop().await;
    let shutdown_result = engine.shutdown().await;
    if let Some(mut guard) = capture_guard {
        if let Err(error) = guard.stop() {
            tracing::warn!(
                error = %redactor.redact(&error),
                "capture guard stop failed during session teardown"
            );
        }
    }
    if let Err(error) = shutdown_result {
        tracing::warn!(
            error = %redactor.redact(&error.to_string()),
            "session engine shutdown failed"
        );
    }
}

fn nonempty_override(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn request_overrides(realtime: &str, grounding: &str, mode: ExecutionMode) -> SessionBuildRequest {
    SessionBuildRequest {
        realtime_override: nonempty_override(realtime),
        grounding_override: nonempty_override(grounding),
        mode,
    }
}

async fn announce_initial_session(
    update_tx: &SyncSender<UiUpdate>,
    session_state: SessionState,
    metrics: Arc<MetricsRegistry>,
    mcp_statuses: Vec<McpServerStatus>,
) {
    emit_critical_update(update_tx, UiUpdate::StateChanged(session_state)).await;
    emit_update(update_tx, UiUpdate::StatsSnapshot(metrics.snapshot()));
    emit_update(update_tx, UiUpdate::McpStatuses(mcp_statuses));
}

async fn announce_switched_session(
    update_tx: &SyncSender<UiUpdate>,
    realtime: String,
    grounding: String,
    metrics: Arc<MetricsRegistry>,
    mcp_statuses: Vec<McpServerStatus>,
) {
    emit_critical_update(update_tx, UiUpdate::ErrorBanner(String::new())).await;
    emit_critical_update(update_tx, UiUpdate::TaskPlanUpdated(None)).await;
    let status_reply = format!("已切换模型并重连：Realtime={realtime} / Grounding={grounding}");
    emit_critical_update(
        update_tx,
        UiUpdate::ProviderSwitched {
            realtime,
            grounding,
        },
    )
    .await;
    emit_update(update_tx, UiUpdate::McpStatuses(mcp_statuses));
    emit_update(update_tx, UiUpdate::StatsSnapshot(metrics.snapshot()));
    emit_critical_update(update_tx, UiUpdate::StateChanged(SessionState::Listening)).await;
    emit_critical_update(update_tx, UiUpdate::AssistantDone(status_reply)).await;
}

#[allow(clippy::large_enum_variant)]
enum BuildSessionOutcome {
    Built(Result<RuntimeSession, String>),
    Shutdown,
}

/// Build/cancel-aware session creation: while a slow provider/MCP handshake
/// is pending, Shutdown or UI channel disconnect immediately drops the build
/// future so worker.join() completes promptly.
async fn build_session_cancellable<F: RuntimeSessionFactory>(
    factory: &mut F,
    request: SessionBuildRequest,
    command_rx: &mut tokio_mpsc::Receiver<UiCommand>,
    update_tx: &SyncSender<UiUpdate>,
) -> BuildSessionOutcome {
    let mut build = factory.build(request);
    let mut notified = false;
    loop {
        tokio::select! {
            result = &mut build => return BuildSessionOutcome::Built(result),
            command = command_rx.recv() => match command {
                Some(UiCommand::Shutdown) | None => {
                    return BuildSessionOutcome::Shutdown;
                }
                Some(_) => {
                    if !notified {
                        notified = true;
                        emit_critical_update(
                            update_tx,
                            UiUpdate::ErrorBanner("正在建立模型连接，请稍候…".to_owned()),
                        )
                        .await;
                    }
                }
            },
        }
    }
}

/// Core async host loop decoupled from Win32/network through the factory.
pub(crate) async fn run_host_loop<F: RuntimeSessionFactory>(
    factory: &mut F,
    update_tx: &SyncSender<UiUpdate>,
    mut command_rx: tokio_mpsc::Receiver<UiCommand>,
    launch_config: &UiLaunchConfig,
) {
    let mut state = HostState {
        pending_confirmation: None,
        next_confirm_id: 1,
        pending_mode: None,
        current_realtime: launch_config.active_realtime.clone(),
        current_grounding: launch_config.active_grounding.clone(),
        mode: launch_config.mode,
    };

    // Initial strict startup attempt: on failure keep host alive and let the
    // user save DPAPI keys then click "应用 / 重新连接".
    let initial_request = request_overrides(
        &state.current_realtime,
        &state.current_grounding,
        state.mode,
    );
    let initial_outcome =
        build_session_cancellable(factory, initial_request, &mut command_rx, update_tx).await;
    let mut session: Option<ActiveSession> = None;
    let mut shutdown_now = false;
    match initial_outcome {
        BuildSessionOutcome::Shutdown => {
            reject_pending(&mut state.pending_confirmation);
            shutdown_now = true;
        }
        BuildSessionOutcome::Built(Ok(runtime_session)) => {
            let active = attach_session(runtime_session, update_tx);
            state.current_realtime = active.active_realtime.clone();
            state.current_grounding = active.active_grounding.clone();
            announce_initial_session(
                update_tx,
                active.engine.state(),
                Arc::clone(&active.metrics),
                active.mcp_statuses.clone(),
            )
            .await;
            session = Some(active);
        }
        BuildSessionOutcome::Built(Err(error)) => {
            let redactor = factory.redactor();
            emit_error_banner(update_tx, &redactor, &format!("启动实时会话失败: {error}")).await;
            emit_critical_update(update_tx, UiUpdate::StateChanged(SessionState::Idle)).await;
        }
    }

    loop {
        if shutdown_now {
            break;
        }
        if let Some(active) = session.take() {
            let (active, action) =
                run_active_loop(active, &mut state, factory, update_tx, &mut command_rx).await;
            match action {
                IdleAction::Shutdown => {
                    reject_pending(&mut state.pending_confirmation);
                    stop_active_session(active).await;
                    break;
                }
                IdleAction::Switch {
                    realtime,
                    grounding,
                } => {
                    reject_pending(&mut state.pending_confirmation);
                    stop_active_session(active).await;
                    let desired_realtime = realtime
                        .and_then(|value| nonempty_override(&value))
                        .unwrap_or_else(|| state.current_realtime.clone());
                    let desired_grounding = grounding
                        .and_then(|value| nonempty_override(&value))
                        .unwrap_or_else(|| state.current_grounding.clone());
                    let request =
                        request_overrides(&desired_realtime, &desired_grounding, state.mode);
                    match build_session_cancellable(factory, request, &mut command_rx, update_tx)
                        .await
                    {
                        BuildSessionOutcome::Shutdown => {
                            reject_pending(&mut state.pending_confirmation);
                            break;
                        }
                        BuildSessionOutcome::Built(Ok(runtime_session)) => {
                            let active = attach_session(runtime_session, update_tx);
                            state.current_realtime = active.active_realtime.clone();
                            state.current_grounding = active.active_grounding.clone();
                            announce_switched_session(
                                update_tx,
                                active.active_realtime.clone(),
                                active.active_grounding.clone(),
                                Arc::clone(&active.metrics),
                                active.mcp_statuses.clone(),
                            )
                            .await;
                            session = Some(active);
                        }
                        BuildSessionOutcome::Built(Err(error)) => {
                            let redactor = factory.redactor();
                            emit_error_banner(
                                update_tx,
                                &redactor,
                                &format!("模型切换/重连失败: {error}"),
                            )
                            .await;
                            emit_critical_update(
                                update_tx,
                                UiUpdate::StateChanged(SessionState::Idle),
                            )
                            .await;
                        }
                    }
                }
            }
            continue;
        }

        // No active session yet (initial startup failed or hot-switch failed):
        // remain alive for retry/Shutdown commands.
        match wait_no_session_command(factory, &mut state, update_tx, &mut command_rx).await {
            NoSessionOutcome::Shutdown => break,
            NoSessionOutcome::Reconnected(active) => {
                session = Some(*active);
            }
            NoSessionOutcome::Continue => {}
        }
    }
    reject_pending(&mut state.pending_confirmation);
    factory.finish();
}

enum NoSessionOutcome {
    Shutdown,
    Reconnected(Box<ActiveSession>),
    Continue,
}

async fn wait_no_session_command<F: RuntimeSessionFactory>(
    factory: &mut F,
    state: &mut HostState,
    update_tx: &SyncSender<UiUpdate>,
    command_rx: &mut tokio_mpsc::Receiver<UiCommand>,
) -> NoSessionOutcome {
    let Some(command) = command_rx.recv().await else {
        return NoSessionOutcome::Shutdown;
    };
    match command {
        UiCommand::Shutdown => NoSessionOutcome::Shutdown,
        UiCommand::SwitchProvider {
            realtime,
            grounding,
        } => {
            let desired_realtime = realtime
                .and_then(|value| nonempty_override(&value))
                .unwrap_or_else(|| state.current_realtime.clone());
            let desired_grounding = grounding
                .and_then(|value| nonempty_override(&value))
                .unwrap_or_else(|| state.current_grounding.clone());
            let request = request_overrides(&desired_realtime, &desired_grounding, state.mode);
            match build_session_cancellable(factory, request, command_rx, update_tx).await {
                BuildSessionOutcome::Shutdown => NoSessionOutcome::Shutdown,
                BuildSessionOutcome::Built(Ok(runtime_session)) => {
                    let active = attach_session(runtime_session, update_tx);
                    state.current_realtime = active.active_realtime.clone();
                    state.current_grounding = active.active_grounding.clone();
                    announce_switched_session(
                        update_tx,
                        active.active_realtime.clone(),
                        active.active_grounding.clone(),
                        Arc::clone(&active.metrics),
                        active.mcp_statuses.clone(),
                    )
                    .await;
                    NoSessionOutcome::Reconnected(Box::new(active))
                }
                BuildSessionOutcome::Built(Err(error)) => {
                    let redactor = factory.redactor();
                    emit_error_banner(update_tx, &redactor, &format!("模型切换/重连失败: {error}"))
                        .await;
                    emit_critical_update(update_tx, UiUpdate::StateChanged(SessionState::Idle))
                        .await;
                    NoSessionOutcome::Continue
                }
            }
        }
        UiCommand::SetMode(mode) => {
            state.mode = mode;
            state.pending_mode = None;
            factory.on_mode_changed(mode);
            NoSessionOutcome::Continue
        }
        UiCommand::RefreshStats => {
            emit_update(
                update_tx,
                UiUpdate::StatsSnapshot(factory.metrics().snapshot()),
            );
            emit_update(update_tx, UiUpdate::McpStatuses(Vec::new()));
            NoSessionOutcome::Continue
        }
        UiCommand::ResolveConfirmation {
            action_id,
            approved,
        } => {
            resolve_pending(&mut state.pending_confirmation, action_id, approved);
            NoSessionOutcome::Continue
        }
        UiCommand::Abort => {
            reject_pending(&mut state.pending_confirmation);
            NoSessionOutcome::Continue
        }
        UiCommand::SubmitText(text) => {
            if !text.trim().is_empty() {
                let redactor = factory.redactor();
                emit_error_banner(
                    update_tx,
                    &redactor,
                    "尚未连接模型，请先在设置中保存 DPAPI 密钥并点击“应用 / 重新连接”",
                )
                .await;
            }
            NoSessionOutcome::Continue
        }
        UiCommand::ContinueTask => {
            let redactor = factory.redactor();
            emit_error_banner(
                update_tx,
                &redactor,
                "尚未连接模型，请先在设置中保存 DPAPI 密钥并点击“应用 / 重新连接”",
            )
            .await;
            NoSessionOutcome::Continue
        }
    }
}

async fn run_active_loop<F: RuntimeSessionFactory>(
    active: ActiveSession,
    state: &mut HostState,
    factory: &mut F,
    update_tx: &SyncSender<UiUpdate>,
    command_rx: &mut tokio_mpsc::Receiver<UiCommand>,
) -> (ActiveSession, IdleAction) {
    let ActiveSession {
        mut engine,
        mut confirm_rx,
        metrics,
        mcp_statuses,
        active_realtime,
        active_grounding,
        redactor,
        capture_guard,
        event_task,
    } = active;

    let action = loop {
        if let Some(mode) = state.pending_mode.take() {
            engine.set_mode(mode);
            state.mode = mode;
            factory.on_mode_changed(mode);
        }
        let Some(command) = command_rx.recv().await else {
            reject_pending(&mut state.pending_confirmation);
            break IdleAction::Shutdown;
        };
        match command {
            UiCommand::Shutdown => {
                reject_pending(&mut state.pending_confirmation);
                break IdleAction::Shutdown;
            }
            UiCommand::SwitchProvider {
                realtime,
                grounding,
            } => {
                reject_pending(&mut state.pending_confirmation);
                break IdleAction::Switch {
                    realtime,
                    grounding,
                };
            }
            UiCommand::SetMode(mode) => {
                engine.set_mode(mode);
                state.mode = mode;
                state.pending_mode = None;
                factory.on_mode_changed(mode);
            }
            UiCommand::RefreshStats => {
                emit_stats_and_mcp(update_tx, &metrics, &mcp_statuses);
            }
            UiCommand::ResolveConfirmation {
                action_id,
                approved,
            } => {
                resolve_pending(&mut state.pending_confirmation, action_id, approved);
            }
            UiCommand::Abort => {
                reject_pending(&mut state.pending_confirmation);
            }
            UiCommand::SubmitText(text) => {
                if text.trim().is_empty() {
                    continue;
                }
                let outcome = run_turn(
                    &mut engine,
                    &mut confirm_rx,
                    state,
                    &metrics,
                    &mcp_statuses,
                    &redactor,
                    update_tx,
                    command_rx,
                    &text,
                    false,
                )
                .await;
                if let Some(mode) = state.pending_mode.take() {
                    engine.set_mode(mode);
                    state.mode = mode;
                    factory.on_mode_changed(mode);
                }
                emit_stats_and_mcp(update_tx, &metrics, &mcp_statuses);
                if outcome.shutdown {
                    reject_pending(&mut state.pending_confirmation);
                    break IdleAction::Shutdown;
                }
            }
            UiCommand::ContinueTask => {
                let outcome = run_turn(
                    &mut engine,
                    &mut confirm_rx,
                    state,
                    &metrics,
                    &mcp_statuses,
                    &redactor,
                    update_tx,
                    command_rx,
                    "",
                    true,
                )
                .await;
                if let Some(mode) = state.pending_mode.take() {
                    engine.set_mode(mode);
                    state.mode = mode;
                    factory.on_mode_changed(mode);
                }
                emit_stats_and_mcp(update_tx, &metrics, &mcp_statuses);
                if outcome.shutdown {
                    reject_pending(&mut state.pending_confirmation);
                    break IdleAction::Shutdown;
                }
            }
        }
    };

    (
        ActiveSession {
            engine,
            confirm_rx,
            metrics,
            mcp_statuses,
            active_realtime,
            active_grounding,
            redactor,
            capture_guard,
            event_task,
        },
        action,
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    engine: &mut SessionEngine,
    confirm_rx: &mut tokio_mpsc::Receiver<PendingConfirmation>,
    state: &mut HostState,
    metrics: &Arc<MetricsRegistry>,
    mcp_statuses: &[McpServerStatus],
    redactor: &Arc<LogRedactor>,
    update_tx: &SyncSender<UiUpdate>,
    command_rx: &mut tokio_mpsc::Receiver<UiCommand>,
    text: &str,
    continue_task: bool,
) -> TurnOutcome {
    while let Ok(stale) = confirm_rx.try_recv() {
        let _ = stale.reply.send(false);
    }
    let turn_abort = engine.abort_handle();
    let mut turn = Box::pin(async {
        if continue_task {
            engine.continue_current_task().await
        } else {
            engine.handle_user_text(text).await
        }
    });
    let mut shutdown = false;
    loop {
        tokio::select! {
            result = &mut turn => {
                if let Err(error) = result {
                    emit_error_banner(
                        update_tx,
                        redactor,
                        &format!("会话回合失败: {error}"),
                    )
                    .await;
                }
                reject_pending(&mut state.pending_confirmation);
                break;
            }
            Some(request) = confirm_rx.recv() => {
                reject_pending(&mut state.pending_confirmation);
                let confirm_id = state.next_confirm_id;
                state.next_confirm_id = state.next_confirm_id.wrapping_add(1);
                let tool_name = request.tool_name;
                let summary = redactor.redact(&request.summary);
                emit_critical_update(
                    update_tx,
                    UiUpdate::ConfirmationRequested {
                        action_id: confirm_id,
                        tool_name,
                        summary,
                    },
                )
                .await;
                state.pending_confirmation = Some(PendingUiConfirmation {
                    confirm_id,
                    reply: request.reply,
                });
            }
            command = command_rx.recv() => match command {
                Some(UiCommand::Abort) => {
                    reject_pending(&mut state.pending_confirmation);
                    turn_abort.cancel();
                }
                Some(UiCommand::Shutdown) => {
                    reject_pending(&mut state.pending_confirmation);
                    turn_abort.cancel();
                    shutdown = true;
                    break;
                }
                Some(UiCommand::ResolveConfirmation {
                    action_id,
                    approved,
                }) => {
                    resolve_pending(&mut state.pending_confirmation, action_id, approved);
                }
                Some(UiCommand::SetMode(mode)) => {
                    state.pending_mode = Some(mode);
                }
                Some(UiCommand::RefreshStats) => {
                    emit_stats_and_mcp(update_tx, metrics, mcp_statuses);
                }
                Some(UiCommand::SwitchProvider { .. }) => {
                    emit_error_banner(
                        update_tx,
                        redactor,
                        "当前有任务执行中，请先停止后再切换或重连模型",
                    )
                    .await;
                }
                Some(UiCommand::SubmitText(_)) | Some(UiCommand::ContinueTask) => {
                    emit_error_banner(
                        update_tx,
                        redactor,
                        "当前有任务执行中，请等待完成或先停止",
                    )
                    .await;
                }
                None => {
                    reject_pending(&mut state.pending_confirmation);
                    turn_abort.cancel();
                    shutdown = true;
                    break;
                }
            },
        }
    }
    TurnOutcome { shutdown }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::Instant;

    use dive_core::metrics::MetricsSnapshot;
    use dive_providers::realtime::{
        FunctionCallRequest, RealtimeCommand, RealtimeConnection, RealtimeEvent,
    };
    use dive_providers::ProviderError;
    use dive_windows::{
        ClipboardProvider, InputController, MonitorRect, MouseButton, PhysicalPoint,
        ScrollDirection, UiaProvider, UiaTreeSnapshot, VirtualKey, WindowsError,
    };
    use tokio::sync::mpsc as tokio_mpsc;

    use crate::runtime::engine::{KillSwitch, KillSwitchFactory};
    use crate::runtime::executor::{DesktopToolExecutor, ShellOutput, SystemToolRunner};
    use crate::ui::bridge::preview_launch_config;

    struct TestProvider {
        connection: Mutex<Option<RealtimeConnection>>,
    }

    impl RealtimeProvider for TestProvider {
        fn provider_name(&self) -> &str {
            "mock-realtime"
        }

        fn model_name(&self) -> &str {
            "mock-model"
        }

        fn connect(
            &self,
            _session: RealtimeSessionConfig,
        ) -> BoxFuture<'_, Result<RealtimeConnection, ProviderError>> {
            Box::pin(async move {
                self.connection
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .ok_or_else(|| {
                        ProviderError::Connection("mock connection already consumed".to_owned())
                    })
            })
        }
    }

    struct TestInput;

    impl InputController for TestInput {
        fn move_cursor(&mut self, _point: PhysicalPoint) -> Result<(), WindowsError> {
            Ok(())
        }
        fn click(
            &mut self,
            _point: PhysicalPoint,
            _button: MouseButton,
        ) -> Result<(), WindowsError> {
            Ok(())
        }
        fn double_click(&mut self, _point: PhysicalPoint) -> Result<(), WindowsError> {
            Ok(())
        }
        fn scroll(
            &mut self,
            _direction: ScrollDirection,
            _amount: i32,
            _at: Option<PhysicalPoint>,
        ) -> Result<(), WindowsError> {
            Ok(())
        }
        fn hotkey(&mut self, _keys: &[VirtualKey]) -> Result<(), WindowsError> {
            Ok(())
        }
        fn type_text(&mut self, _text: &str) -> Result<(), WindowsError> {
            Ok(())
        }
    }

    struct TestUia;

    impl UiaProvider for TestUia {
        fn foreground_tree(&self, _limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
            Ok(UiaTreeSnapshot {
                controls: Vec::new(),
                elapsed_ms: 0.0,
                visited_nodes: 0,
                truncated: false,
                timed_out: false,
            })
        }
    }

    struct TestClipboard;

    impl ClipboardProvider for TestClipboard {
        fn read_text(&self) -> Result<Option<String>, WindowsError> {
            Ok(None)
        }
        fn write_text(&self, _text: &str) -> Result<(), WindowsError> {
            Ok(())
        }
    }

    struct TestSystem;

    impl SystemToolRunner for TestSystem {
        fn open_app(&self, _name_or_path: &str, _args: &[String]) -> Result<(), WindowsError> {
            Ok(())
        }
        fn run_shell(
            &self,
            command: &str,
            _cwd: Option<&str>,
        ) -> Result<ShellOutput, WindowsError> {
            Ok(ShellOutput {
                exit_code: 0,
                stdout: format!("ran:{command}"),
                stderr: String::new(),
            })
        }
    }

    struct TestKillSwitch {
        token: CancellationToken,
    }

    impl KillSwitch for TestKillSwitch {
        fn token(&self) -> CancellationToken {
            self.token.clone()
        }
        fn arm(&self) {}
        fn disarm(&self) {}
        fn stop(&self) {}
    }

    struct TestKillSwitchFactory;

    impl KillSwitchFactory for TestKillSwitchFactory {
        fn create(&self) -> Result<Box<dyn KillSwitch>, String> {
            Ok(Box::new(TestKillSwitch {
                token: CancellationToken::new(),
            }))
        }
    }

    struct TestCaptureStopper {
        stops: Arc<AtomicUsize>,
    }

    impl CaptureStopper for TestCaptureStopper {
        fn stop(&mut self) -> Result<(), String> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn test_executor() -> Arc<DesktopToolExecutor> {
        Arc::new(DesktopToolExecutor::new(
            Box::new(TestInput),
            Arc::new(TestUia),
            Arc::new(TestClipboard),
            Arc::new(TestSystem),
            MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            false,
        ))
    }

    enum TestBuildScript {
        Ok,
        Err(String),
        Hang,
    }

    struct MockProviderChannels {
        command_rx: tokio_mpsc::Receiver<RealtimeCommand>,
        event_tx: tokio_mpsc::Sender<RealtimeEvent>,
    }

    #[derive(Clone)]
    struct FactoryHandles {
        builds: Arc<Mutex<Vec<SessionBuildRequest>>>,
        modes: Arc<Mutex<Vec<ExecutionMode>>>,
        finish_calls: Arc<AtomicUsize>,
        capture_stops: Arc<AtomicUsize>,
        confirm_senders: Arc<Mutex<Vec<tokio_mpsc::Sender<PendingConfirmation>>>>,
    }

    impl FactoryHandles {
        fn build_count(&self) -> usize {
            self.builds.lock().map(|builds| builds.len()).unwrap_or(0)
        }

        fn recorded_builds(&self) -> Vec<SessionBuildRequest> {
            self.builds
                .lock()
                .map(|builds| builds.clone())
                .unwrap_or_default()
        }

        fn recorded_modes(&self) -> Vec<ExecutionMode> {
            self.modes
                .lock()
                .map(|modes| modes.clone())
                .unwrap_or_default()
        }

        fn latest_confirm_sender(&self) -> Option<tokio_mpsc::Sender<PendingConfirmation>> {
            self.confirm_senders
                .lock()
                .ok()
                .and_then(|senders| senders.last().cloned())
        }
    }

    struct TestFactory {
        metrics: Arc<MetricsRegistry>,
        redactor: Arc<LogRedactor>,
        script: VecDeque<TestBuildScript>,
        channels_tx: SyncSender<MockProviderChannels>,
        handles: FactoryHandles,
    }

    fn test_factory_script(
        script: Vec<TestBuildScript>,
    ) -> (TestFactory, FactoryHandles, Receiver<MockProviderChannels>) {
        let (channels_tx, channels_rx) = sync_channel(8);
        let handles = FactoryHandles {
            builds: Arc::new(Mutex::new(Vec::new())),
            modes: Arc::new(Mutex::new(Vec::new())),
            finish_calls: Arc::new(AtomicUsize::new(0)),
            capture_stops: Arc::new(AtomicUsize::new(0)),
            confirm_senders: Arc::new(Mutex::new(Vec::new())),
        };
        let factory = TestFactory {
            metrics: Arc::new(MetricsRegistry::new()),
            redactor: Arc::new(LogRedactor::new(vec!["registered-secret".to_owned()])),
            script: script.into_iter().collect(),
            channels_tx,
            handles: handles.clone(),
        };
        (factory, handles, channels_rx)
    }

    fn test_factory(
        script: Vec<Result<(), String>>,
    ) -> (TestFactory, FactoryHandles, Receiver<MockProviderChannels>) {
        let converted = script
            .into_iter()
            .map(|item| match item {
                Ok(()) => TestBuildScript::Ok,
                Err(error) => TestBuildScript::Err(error),
            })
            .collect();
        test_factory_script(converted)
    }

    fn mock_mcp_statuses() -> Vec<McpServerStatus> {
        vec![McpServerStatus {
            name: "mock-mcp".to_owned(),
            transport: "stdio".to_owned(),
            pinned: true,
            connected: true,
            tool_count: 2,
            error: None,
        }]
    }

    impl RuntimeSessionFactory for TestFactory {
        fn build<'a>(
            &'a mut self,
            request: SessionBuildRequest,
        ) -> BoxFuture<'a, Result<RuntimeSession, String>> {
            Box::pin(async move {
                if let Ok(mut builds) = self.handles.builds.lock() {
                    builds.push(request.clone());
                }
                let outcome = self.script.pop_front().unwrap_or(TestBuildScript::Ok);
                match outcome {
                    TestBuildScript::Ok => {}
                    TestBuildScript::Err(error) => return Err(error),
                    TestBuildScript::Hang => {
                        std::future::pending::<()>().await;
                        return Err("hanging build unexpectedly resumed".to_owned());
                    }
                }
                let (command_tx, command_rx) = tokio_mpsc::channel(32);
                let (event_tx, event_rx) = tokio_mpsc::channel(32);
                let provider = TestProvider {
                    connection: Mutex::new(Some(RealtimeConnection::from_channels(
                        command_tx, event_rx,
                    ))),
                };
                let (confirm_tx, confirm_rx) = tokio_mpsc::channel(4);
                if let Ok(mut senders) = self.handles.confirm_senders.lock() {
                    senders.push(confirm_tx.clone());
                }
                let confirmation: Arc<dyn ConfirmationHandler> =
                    Arc::new(ChannelConfirmationHandler::new(confirm_tx));
                let dependencies = EngineDependencies {
                    executor: test_executor(),
                    confirmation,
                    kill_switch_factory: Arc::new(TestKillSwitchFactory),
                    frames: None,
                    force_encode: None,
                    metrics: Some(Arc::clone(&self.metrics)),
                    telemetry: None,
                    redactor: Some(Arc::clone(&self.redactor)),
                    grounding: None,
                    high_res_frame: None,
                    ocr: None,
                    grounding_max_width: 1920,
                    jpeg_quality: 70,
                    privacy_filter: None,
                    capture_signals: None,
                    stream_max_width: 1280,
                    mcp_router: None,
                    overlay: None,
                    realtime_provider: None,
                };
                let session = RealtimeSessionConfig {
                    modalities: vec![RealtimeModality::Text],
                    instructions: Some("runtime host test".to_owned()),
                    voice: None,
                    input_audio_format: Some("pcm".to_owned()),
                    vad_mode: VadMode::SemanticVad,
                    tools: core_tool_definitions(),
                };
                let options = EngineOptions {
                    mode: request.mode,
                    confirm_high_risk: true,
                    idle_fps: 0.5,
                    include_sensitive_content: false,
                    verify_delay_ms: 0,
                    max_tool_rounds: 15,
                    cursor_glide_delay_ms: 0,
                };
                let engine = SessionEngine::start(&provider, session, dependencies, options)
                    .await
                    .map_err(|error| format!("mock engine start failed: {error}"))?;
                let _ = self.channels_tx.try_send(MockProviderChannels {
                    command_rx,
                    event_tx,
                });
                let active_realtime = request
                    .realtime_override
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "mock-realtime".to_owned());
                let active_grounding = request
                    .grounding_override
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "mock-grounding".to_owned());
                Ok(RuntimeSession {
                    engine,
                    confirm_rx,
                    metrics: Arc::clone(&self.metrics),
                    mcp_statuses: mock_mcp_statuses(),
                    active_realtime,
                    active_grounding,
                    redactor: Arc::clone(&self.redactor),
                    capture_guard: Some(Box::new(TestCaptureStopper {
                        stops: Arc::clone(&self.handles.capture_stops),
                    })),
                    overlay_capture_excluded: true,
                })
            })
        }

        fn metrics(&self) -> Arc<MetricsRegistry> {
            Arc::clone(&self.metrics)
        }

        fn redactor(&self) -> Arc<LogRedactor> {
            Arc::clone(&self.redactor)
        }

        fn on_mode_changed(&mut self, mode: ExecutionMode) {
            if let Ok(mut modes) = self.handles.modes.lock() {
                modes.push(mode);
            }
        }

        fn finish(&mut self) {
            self.handles.finish_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Harness {
        cmd_tx: tokio_mpsc::Sender<UiCommand>,
        update_rx: Receiver<UiUpdate>,
        handles: FactoryHandles,
        connections: Receiver<MockProviderChannels>,
        task: tokio::task::JoinHandle<()>,
    }

    fn spawn_harness_script(script: Vec<TestBuildScript>) -> Harness {
        let (factory, handles, connections) = test_factory_script(script);
        let (cmd_tx, cmd_rx) = tokio_mpsc::channel(32);
        let (update_tx, update_rx) = sync_channel(128);
        let launch = preview_launch_config();
        let task = tokio::spawn(async move {
            let mut factory = factory;
            run_host_loop(&mut factory, &update_tx, cmd_rx, &launch).await;
        });
        Harness {
            cmd_tx,
            update_rx,
            handles,
            connections,
            task,
        }
    }

    fn spawn_harness(script: Vec<Result<(), String>>) -> Harness {
        let converted = script
            .into_iter()
            .map(|item| match item {
                Ok(()) => TestBuildScript::Ok,
                Err(error) => TestBuildScript::Err(error),
            })
            .collect();
        spawn_harness_script(converted)
    }

    impl Harness {
        async fn send(&self, command: UiCommand) {
            tokio::time::timeout(Duration::from_secs(2), self.cmd_tx.send(command))
                .await
                .expect("timed out sending UI command")
                .expect("host command channel closed");
        }

        async fn next_connection(&self) -> MockProviderChannels {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match self.connections.try_recv() {
                    Ok(channels) => return channels,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("connection channel disconnected")
                    }
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for runtime session connection");
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        async fn shutdown_and_join(mut self) -> FactoryHandles {
            self.send(UiCommand::Shutdown).await;
            tokio::time::timeout(Duration::from_secs(4), &mut self.task)
                .await
                .expect("host loop shutdown timed out")
                .expect("host loop panicked");
            self.handles
        }
    }

    async fn wait_for_updates(
        rx: &Receiver<UiUpdate>,
        collected: &mut Vec<UiUpdate>,
        mut done: impl FnMut(&[UiUpdate]) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            while let Ok(update) = rx.try_recv() {
                collected.push(update);
            }
            if done(collected) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for UI updates; collected count={}",
                    collected.len()
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn recv_command(rx: &mut tokio_mpsc::Receiver<RealtimeCommand>) -> RealtimeCommand {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for provider command")
            .expect("provider command channel closed")
    }

    async fn send_event(tx: &tokio_mpsc::Sender<RealtimeEvent>, event: RealtimeEvent) {
        tokio::time::timeout(Duration::from_secs(3), tx.send(event))
            .await
            .expect("timed out sending provider event")
            .expect("provider event channel closed");
    }

    fn function_call(
        call_id: &str,
        name: &str,
        arguments_json: &str,
        response_id: Option<&str>,
    ) -> RealtimeEvent {
        RealtimeEvent::FunctionCallDone(FunctionCallRequest {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            arguments_json: arguments_json.to_owned(),
            item_id: Some(format!("item_{call_id}")),
            response_id: response_id.map(str::to_owned),
        })
    }

    fn response_done(id: &str) -> RealtimeEvent {
        RealtimeEvent::ResponseDone {
            response_id: Some(id.to_owned()),
            status: Some("completed".to_owned()),
            usage: None,
        }
    }

    fn initial_ready_updates(updates: &[UiUpdate]) -> bool {
        updates.iter().any(|update| {
            matches!(update, UiUpdate::StateChanged(SessionState::Listening))
        }) && updates
            .iter()
            .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
            && updates.iter().any(|update| {
                matches!(update, UiUpdate::McpStatuses(statuses) if statuses.iter().any(|status| status.name == "mock-mcp"))
            })
    }

    #[tokio::test]
    async fn submit_text_end_to_end_streams_state_delta_done_and_stats() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness.send(UiCommand::SubmitText("你好".to_owned())).await;
        match recv_command(&mut connection.command_rx).await {
            RealtimeCommand::SendText {
                text,
                trigger_response,
            } => {
                assert_eq!(text, "你好");
                assert!(trigger_response);
            }
            other => panic!("expected SendText, got {other:?}"),
        }
        updates.clear();
        send_event(
            &connection.event_tx,
            RealtimeEvent::TextDelta {
                delta: "你".to_owned(),
                response_id: Some("resp_1".to_owned()),
            },
        )
        .await;
        send_event(
            &connection.event_tx,
            RealtimeEvent::TextDelta {
                delta: "好".to_owned(),
                response_id: Some("resp_1".to_owned()),
            },
        )
        .await;
        send_event(
            &connection.event_tx,
            RealtimeEvent::TextDone {
                text: "你好".to_owned(),
                response_id: Some("resp_1".to_owned()),
            },
        )
        .await;
        send_event(&connection.event_tx, response_done("resp_1")).await;

        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Thinking)))
                && seen
                    .iter()
                    .filter_map(|update| match update {
                        UiUpdate::AssistantDelta(delta) => Some(delta.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
                    == "你好"
                && seen
                    .iter()
                    .any(|update| matches!(update, UiUpdate::AssistantDone(text) if text == "你好"))
                && seen
                    .iter()
                    .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
                && seen
                    .iter()
                    .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Listening)))
        })
        .await;

        let handles = harness.shutdown_and_join().await;
        assert_eq!(handles.finish_calls.load(Ordering::SeqCst), 1);
        assert_eq!(handles.capture_stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn confirmation_approval_ignores_stale_id_and_allows_action() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness
            .send(UiCommand::SubmitText("清理临时目录".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        send_event(
            &connection.event_tx,
            function_call(
                "call_shell_allow",
                "system_shell",
                r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&connection.event_tx, response_done("resp_1")).await;

        updates.clear();
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(
                    update,
                    UiUpdate::ConfirmationRequested { tool_name, .. }
                        if tool_name == "system_shell"
                )
            })
        })
        .await;
        let confirm_id = updates
            .iter()
            .find_map(|update| match update {
                UiUpdate::ConfirmationRequested { action_id, .. } => Some(*action_id),
                _ => None,
            })
            .expect("confirmation id");

        // Stale action_id must be ignored and leave the engine waiting.
        harness
            .send(UiCommand::ResolveConfirmation {
                action_id: confirm_id + 999,
                approved: true,
            })
            .await;
        harness.send(UiCommand::RefreshStats).await;
        updates.clear();
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
        })
        .await;
        assert!(
            connection.command_rx.try_recv().is_err(),
            "stale confirmation id must not release the pending action"
        );

        harness
            .send(UiCommand::ResolveConfirmation {
                action_id: confirm_id,
                approved: true,
            })
            .await;
        match recv_command(&mut connection.command_rx).await {
            RealtimeCommand::SendFunctionCallOutput {
                output,
                trigger_response,
            } => {
                assert_eq!(output.call_id, "call_shell_allow");
                assert!(trigger_response);
                let parsed: serde_json::Value =
                    serde_json::from_str(&output.output).expect("tool output json");
                assert_eq!(parsed["ok"], true);
                assert_eq!(parsed["exit_code"], 0);
            }
            other => panic!("expected function output, got {other:?}"),
        }
        send_event(&connection.event_tx, response_done("resp_2")).await;
        updates.clear();
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Listening)))
        })
        .await;
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn confirmation_rejection_returns_user_rejected_and_ends_turn() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness
            .send(UiCommand::SubmitText("清理临时目录".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        send_event(
            &connection.event_tx,
            function_call(
                "call_shell_reject",
                "system_shell",
                r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(
                    update,
                    UiUpdate::ConfirmationRequested { tool_name, .. }
                        if tool_name == "system_shell"
                )
            })
        })
        .await;
        let confirm_id = updates
            .iter()
            .find_map(|update| match update {
                UiUpdate::ConfirmationRequested { action_id, .. } => Some(*action_id),
                _ => None,
            })
            .expect("confirmation id");
        harness
            .send(UiCommand::ResolveConfirmation {
                action_id: confirm_id,
                approved: false,
            })
            .await;
        match recv_command(&mut connection.command_rx).await {
            RealtimeCommand::SendFunctionCallOutput {
                output,
                trigger_response,
            } => {
                assert_eq!(output.call_id, "call_shell_reject");
                assert!(!trigger_response);
                let parsed: serde_json::Value =
                    serde_json::from_str(&output.output).expect("tool output json");
                assert_eq!(parsed["ok"], false);
                assert_eq!(parsed["code"], "user_rejected");
            }
            other => panic!("expected function output, got {other:?}"),
        }
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn abort_during_turn_cancels_and_keeps_host_responsive() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness
            .send(UiCommand::SubmitText("开始长任务".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Thinking)))
        })
        .await;

        updates.clear();
        harness.send(UiCommand::Abort).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(
                |update| matches!(update, UiUpdate::AssistantDone(text) if text.contains("已急停")),
            ) && seen
                .iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Aborted)))
        })
        .await;

        let mut saw_cancel = false;
        loop {
            match recv_command(&mut connection.command_rx).await {
                RealtimeCommand::CancelResponse => {
                    saw_cancel = true;
                    break;
                }
                RealtimeCommand::SendText { .. } => continue,
                _ => break,
            }
        }
        assert!(
            saw_cancel,
            "abort should cancel the active provider response"
        );

        // Host loop must remain responsive after abort.
        harness.send(UiCommand::RefreshStats).await;
        updates.clear();
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
        })
        .await;
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn abort_during_confirmation_rejects_pending_and_avoids_deadlock() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness
            .send(UiCommand::SubmitText("清理临时目录".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        send_event(
            &connection.event_tx,
            function_call(
                "call_abort_confirm",
                "system_shell",
                r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&connection.event_tx, response_done("resp_1")).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::ConfirmationRequested { .. }))
        })
        .await;

        updates.clear();
        harness.send(UiCommand::Abort).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(
                |update| matches!(update, UiUpdate::AssistantDone(text) if text.contains("已急停")),
            )
        })
        .await;
        harness.send(UiCommand::RefreshStats).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
        })
        .await;
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn set_mode_idle_and_deferred_during_turn_plus_refresh_stats() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness.send(UiCommand::SetMode(ExecutionMode::Ask)).await;
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.handles.recorded_modes() != vec![ExecutionMode::Ask] {
            assert!(Instant::now() < deadline, "idle SetMode was not applied");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        harness
            .send(UiCommand::SubmitText("第一轮".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Thinking)))
        })
        .await;

        updates.clear();
        harness.send(UiCommand::SetMode(ExecutionMode::Guide)).await;
        harness.send(UiCommand::RefreshStats).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
        })
        .await;
        assert_eq!(
            harness.handles.recorded_modes(),
            vec![ExecutionMode::Ask],
            "SetMode during a turn must be deferred until the turn ends"
        );

        send_event(
            &connection.event_tx,
            RealtimeEvent::ResponseDone {
                response_id: Some("resp_1".to_owned()),
                status: Some("completed".to_owned()),
                usage: None,
            },
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(3);
        while harness.handles.recorded_modes() != vec![ExecutionMode::Ask, ExecutionMode::Guide] {
            assert!(
                Instant::now() < deadline,
                "deferred SetMode was not applied after the turn"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
            wait_for_updates(&harness.update_rx, &mut updates, |seen| {
                seen.iter()
                    .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
            })
            .await;
        }
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn switch_provider_while_busy_is_rejected() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness
            .send(UiCommand::SubmitText("执行中".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Thinking)))
        })
        .await;
        updates.clear();
        harness
            .send(UiCommand::SwitchProvider {
                realtime: Some("deepseek_official".to_owned()),
                grounding: Some("deepseek_gui".to_owned()),
            })
            .await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(update, UiUpdate::ErrorBanner(message) if message.contains("当前有任务执行中"))
            })
        })
        .await;
        assert_eq!(harness.handles.build_count(), 1);
        send_event(&connection.event_tx, response_done("resp_1")).await;
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn switch_provider_failure_is_redacted_and_host_recovers_on_retry() {
        let harness = spawn_harness(vec![
            Ok(()),
            Err("模拟密钥缺失 sk-switch-secret-should-redact".to_owned()),
            Ok(()),
        ]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let _first = harness.next_connection().await;

        updates.clear();
        harness
            .send(UiCommand::SwitchProvider {
                realtime: Some("deepseek_official".to_owned()),
                grounding: Some("deepseek_gui".to_owned()),
            })
            .await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(update, UiUpdate::ErrorBanner(message) if message.contains("[REDACTED]"))
            }) && seen
                .iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Idle)))
        })
        .await;
        assert!(updates.iter().all(|update| match update {
            UiUpdate::ErrorBanner(message) => !message.contains("sk-switch-secret-should-redact"),
            _ => true,
        }));
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.handles.capture_stops.load(Ordering::SeqCst) != 1 {
            assert!(Instant::now() < deadline, "old capture guard not stopped");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        updates.clear();
        harness
            .send(UiCommand::SwitchProvider {
                realtime: Some("deepseek_official".to_owned()),
                grounding: Some("deepseek_gui".to_owned()),
            })
            .await;
        let _second = harness.next_connection().await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(
                |update| matches!(update, UiUpdate::ErrorBanner(message) if message.is_empty()),
            ) && seen.iter().any(|update| {
                matches!(
                    update,
                    UiUpdate::ProviderSwitched { realtime, grounding }
                        if realtime == "deepseek_official" && grounding == "deepseek_gui"
                )
            }) && seen
                .iter()
                .any(|update| matches!(update, UiUpdate::StatsSnapshot(_)))
                && seen.iter().any(|update| {
                    matches!(update, UiUpdate::McpStatuses(statuses) if !statuses.is_empty())
                })
                && seen.iter().any(
                    |update| matches!(update, UiUpdate::StateChanged(SessionState::Listening)),
                )
                && seen.iter().any(|update| {
                    matches!(update, UiUpdate::AssistantDone(text) if text.contains("已切换模型并重连"))
                })
        })
        .await;
        let builds = harness.handles.recorded_builds();
        assert_eq!(builds.len(), 3);
        assert_eq!(
            builds[1].realtime_override.as_deref(),
            Some("deepseek_official")
        );
        assert_eq!(
            builds[1].grounding_override.as_deref(),
            Some("deepseek_gui")
        );
        assert_eq!(builds[2].mode, ExecutionMode::Drive);
        let handles = harness.shutdown_and_join().await;
        assert_eq!(handles.finish_calls.load(Ordering::SeqCst), 1);
        assert_eq!(handles.capture_stops.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn initial_build_failure_degrades_gracefully_and_recovers_after_dpapi_save() {
        let harness = spawn_harness(vec![
            Err("缺少 API Key sk-startup-secret-should-redact".to_owned()),
            Ok(()),
        ]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(update, UiUpdate::ErrorBanner(message) if message.contains("[REDACTED]"))
            }) && seen
                .iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Idle)))
        })
        .await;
        assert!(updates.iter().all(|update| match update {
            UiUpdate::ErrorBanner(message) => !message.contains("sk-startup-secret-should-redact"),
            _ => true,
        }));
        assert!(harness.connections.try_recv().is_err());

        updates.clear();
        harness.send(UiCommand::SubmitText("你好".to_owned())).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(update, UiUpdate::ErrorBanner(message) if message.contains("尚未连接模型"))
            })
        })
        .await;

        updates.clear();
        harness
            .send(UiCommand::SwitchProvider {
                realtime: Some("opencode_go".to_owned()),
                grounding: Some("opencode_gui".to_owned()),
            })
            .await;
        let _connection = harness.next_connection().await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(
                    update,
                    UiUpdate::ProviderSwitched { realtime, .. } if realtime == "opencode_go"
                )
            }) && seen
                .iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Listening)))
        })
        .await;
        let handles = harness.shutdown_and_join().await;
        assert_eq!(handles.build_count(), 2);
    }

    #[tokio::test]
    async fn shutdown_during_confirmation_rejects_pending_and_exits_cleanly() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;

        harness
            .send(UiCommand::SubmitText("清理临时目录".to_owned()))
            .await;
        let _ = recv_command(&mut connection.command_rx).await;
        send_event(
            &connection.event_tx,
            function_call(
                "call_shutdown_confirm",
                "system_shell",
                r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::ConfirmationRequested { .. }))
        })
        .await;
        let handles = harness.shutdown_and_join().await;
        assert_eq!(handles.finish_calls.load(Ordering::SeqCst), 1);
        assert_eq!(handles.capture_stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_confirm_request_is_drained_before_next_turn() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;
        let confirm_tx = harness
            .handles
            .latest_confirm_sender()
            .expect("confirm sender captured");
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tokio::time::timeout(
            Duration::from_secs(1),
            confirm_tx.send(PendingConfirmation {
                tool_name: "system_shell".to_owned(),
                summary: "stale confirmation from previous turn".to_owned(),
                reply: reply_tx,
            }),
        )
        .await
        .expect("send stale confirm")
        .expect("confirm channel alive");

        updates.clear();
        harness
            .send(UiCommand::SubmitText("下一回合".to_owned()))
            .await;
        let rejected = tokio::time::timeout(Duration::from_secs(2), reply_rx)
            .await
            .expect("stale confirm reply timed out")
            .expect("stale confirm reply channel closed");
        assert!(!rejected, "stale confirm must be rejected with false");
        let _ = recv_command(&mut connection.command_rx).await;
        send_event(&connection.event_tx, response_done("resp_1")).await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Listening)))
        })
        .await;
        assert!(
            updates
                .iter()
                .all(|update| !matches!(update, UiUpdate::ConfirmationRequested { .. })),
            "stale confirm must not produce a ghost confirmation popup"
        );
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn switch_provider_failure_preserves_effective_providers() {
        let harness = spawn_harness(vec![
            Ok(()),
            Err("bad provider sk-secret".to_owned()),
            Ok(()),
        ]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let _first = harness.next_connection().await;

        updates.clear();
        harness
            .send(UiCommand::SwitchProvider {
                realtime: Some("bad_realtime".to_owned()),
                grounding: Some("bad_grounding".to_owned()),
            })
            .await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(update, UiUpdate::ErrorBanner(message) if message.contains("[REDACTED]"))
            }) && seen
                .iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Idle)))
        })
        .await;
        assert!(updates
            .iter()
            .all(|update| !matches!(update, UiUpdate::ProviderSwitched { .. })));

        updates.clear();
        harness
            .send(UiCommand::SwitchProvider {
                realtime: None,
                grounding: Some("good_grounding".to_owned()),
            })
            .await;
        let _second = harness.next_connection().await;
        wait_for_updates(&harness.update_rx, &mut updates, |seen| {
            seen.iter().any(|update| {
                matches!(
                    update,
                    UiUpdate::ProviderSwitched { realtime, grounding }
                        if realtime == "opencode_go" && grounding == "good_grounding"
                )
            })
        })
        .await;
        let builds = harness.handles.recorded_builds();
        assert_eq!(builds.len(), 3);
        assert_eq!(
            builds[2].realtime_override.as_deref(),
            Some("opencode_go"),
            "failed switch must not overwrite the effective realtime provider"
        );
        assert_eq!(
            builds[2].grounding_override.as_deref(),
            Some("good_grounding")
        );
        harness.shutdown_and_join().await;
    }

    #[tokio::test]
    async fn shutdown_during_hanging_build_exits_promptly() {
        let mut harness = spawn_harness_script(vec![TestBuildScript::Hang]);
        let deadline = Instant::now() + Duration::from_secs(1);
        while harness.handles.build_count() == 0 {
            assert!(Instant::now() < deadline, "hanging build was never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let started = Instant::now();
        harness.send(UiCommand::Shutdown).await;
        tokio::time::timeout(Duration::from_secs(2), &mut harness.task)
            .await
            .expect("host loop did not exit while build was hanging")
            .expect("host loop panicked");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "shutdown during hanging build took {:?}",
            started.elapsed()
        );
        assert_eq!(harness.handles.finish_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn critical_updates_retry_when_queue_is_temporarily_full() {
        let (event_tx, event_rx) = broadcast::channel::<RuntimeEvent>(8);
        let (update_tx, update_rx) = sync_channel(1);
        let task = spawn_event_task(
            event_rx,
            update_tx.clone(),
            Arc::new(LogRedactor::default()),
        );
        // Fill the single slot so the critical update must retry.
        update_tx
            .try_send(UiUpdate::StateChanged(SessionState::Listening))
            .expect("prefill queue");
        event_tx
            .send(RuntimeEvent::AssistantTextDone {
                text: "done".to_owned(),
            })
            .expect("send done event");
        // Drain space shortly after the event task starts retrying.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let first = update_rx.try_recv().expect("prefilled update");
        assert_eq!(first, UiUpdate::StateChanged(SessionState::Listening));
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut got_done = false;
        while Instant::now() < deadline {
            if let Ok(update) = update_rx.try_recv() {
                if update == UiUpdate::AssistantDone("done".to_owned()) {
                    got_done = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            got_done,
            "critical AssistantDone must survive a transient full queue"
        );
        task.stop().await;
        drop(event_tx);
    }

    #[tokio::test]
    async fn delta_buffering_flushes_merged_batch_before_done() {
        let (event_tx, event_rx) = broadcast::channel::<RuntimeEvent>(8);
        let (update_tx, update_rx) = sync_channel(16);
        let task = spawn_event_task(event_rx, update_tx, Arc::new(LogRedactor::default()));
        event_tx
            .send(RuntimeEvent::AssistantTextDelta {
                text: "你".to_owned(),
            })
            .expect("send delta 1");
        event_tx
            .send(RuntimeEvent::AssistantTextDelta {
                text: "好".to_owned(),
            })
            .expect("send delta 2");
        event_tx
            .send(RuntimeEvent::AssistantTextDone {
                text: "你好".to_owned(),
            })
            .expect("send done");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut updates = Vec::new();
        while Instant::now() < deadline {
            while let Ok(update) = update_rx.try_recv() {
                updates.push(update);
            }
            if updates
                .iter()
                .any(|update| matches!(update, UiUpdate::AssistantDone(text) if text == "你好"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let delta_index = updates
            .iter()
            .position(|update| matches!(update, UiUpdate::AssistantDelta(_)))
            .expect("merged delta batch");
        let done_index = updates
            .iter()
            .position(|update| matches!(update, UiUpdate::AssistantDone(_)))
            .expect("done event");
        assert!(delta_index < done_index, "delta must flush before done");
        match &updates[delta_index] {
            UiUpdate::AssistantDelta(text) => assert_eq!(text, "你好"),
            _ => unreachable!(),
        }
        task.stop().await;
        drop(event_tx);
    }

    #[tokio::test]
    async fn mock_metrics_snapshot_can_be_serialized_for_stats_channel() {
        let (factory, _handles, _connections) = test_factory(vec![]);
        let snapshot: MetricsSnapshot = factory.metrics().snapshot();
        assert_eq!(snapshot.provider.requests_total, 0);
        assert!(snapshot.capture.resize_us.avg.abs() < f64::EPSILON);
    }
    #[tokio::test]
    async fn event_task_forwards_task_plan_and_budget_as_critical_updates() {
        let (event_tx, event_rx) = broadcast::channel::<RuntimeEvent>(16);
        let (update_tx, update_rx) = sync_channel::<UiUpdate>(16);
        let task = spawn_event_task(event_rx, update_tx, Arc::new(LogRedactor::default()));
        event_tx
            .send(RuntimeEvent::TaskPlanUpdated {
                summary: Some("进度 2/4 · 排版".to_owned()),
            })
            .expect("send plan event");
        event_tx
            .send(RuntimeEvent::TurnBudgetReached {
                completed_rounds: 25,
                max_rounds: 25,
            })
            .expect("send budget event");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut updates = Vec::new();
        while std::time::Instant::now() < deadline && updates.len() < 2 {
            while let Ok(update) = update_rx.try_recv() {
                updates.push(update);
            }
            if updates.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(updates.contains(&UiUpdate::TaskPlanUpdated(Some(
            "进度 2/4 · 排版".to_owned()
        ))));
        assert!(updates.contains(&UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25
        }));
        task.stop().await;
    }

    #[tokio::test]
    async fn continue_task_command_starts_continuation_turn_with_thinking_option() {
        let harness = spawn_harness(vec![Ok(())]);
        let mut updates = Vec::new();
        wait_for_updates(&harness.update_rx, &mut updates, initial_ready_updates).await;
        let mut connection = harness.next_connection().await;
        updates.clear();
        harness.send(UiCommand::ContinueTask).await;
        let mut saw_thinking_option = false;
        loop {
            match recv_command(&mut connection.command_rx).await {
                RealtimeCommand::SetNextRequestOptions(options) => {
                    assert_eq!(options.thinking.as_deref(), Some("enabled"));
                    saw_thinking_option = true;
                }
                RealtimeCommand::SendText {
                    text,
                    trigger_response,
                } => {
                    assert!(text.contains("继续"));
                    assert!(trigger_response);
                    break;
                }
                other => panic!("unexpected command for ContinueTask: {other:?}"),
            }
        }
        assert!(saw_thinking_option);
        send_event(&connection.event_tx, response_done("resp_continue")).await;
        wait_for_updates(&harness.update_rx, &mut updates, |updates| {
            updates
                .iter()
                .any(|update| matches!(update, UiUpdate::StateChanged(SessionState::Listening)))
        })
        .await;
        harness.shutdown_and_join().await;
    }
}
