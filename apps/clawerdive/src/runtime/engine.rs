//! Platform-independent session orchestration engine.
//!
//! `SessionEngine` wires the realtime provider contract, bounded event bus,
//! session state machine, safety gating, confirmation flow, tool executor and
//! optional latest-frame push task together. All Windows-specific behavior is
//! injected through traits, so the complete loop is testable with mocks.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dive_capture::zoom::{crop_and_annotate_region, SomMark, ZoomEncodeOptions};
use dive_capture::{
    CaptureError, EncodeOptions, EncodedFrame, FrameFormat, LatestFrameReceiver, MonitorBounds,
    RawFrame,
};
use dive_core::config::{ExecutionMode, DEFAULT_MAX_TOOL_ROUNDS};
use dive_core::events::{ActionIdGenerator, EventBus, RuntimeEvent};
use dive_core::metrics::{LocalizationSource, MetricsRegistry, MetricsSnapshot};
use dive_core::secret::{format_sensitive_text, LogRedactor};
use dive_core::state::{SessionState, SessionStateMachine};
use dive_core::telemetry::{now_epoch_ms, SessionId, TelemetryWriter, TurnId, TurnIdGenerator};
use dive_mcp::McpError;
use dive_providers::grounding::{GroundingProvider, GroundingRequest};
use dive_providers::realtime::{
    ExtraImage, FunctionCallOutput, FunctionCallRequest, NextRequestOptions, RealtimeEvent,
    RealtimeEventStream, RealtimeProvider, RealtimeSender, RealtimeSessionConfig,
};
use dive_safety::{
    classify_tool_action_with_context, evaluate, ActionContext, GateDecision, PrivacyFilter,
    RiskLevel,
};
use dive_windows::coords::normalized_to_physical;
use dive_windows::{
    clamp_point_to_monitor, current_cursor_position, filter_ocr_lines, is_ppt_unavailable_error,
    match_ocr_target, MonitorRect, NormalizedPoint as WindowsNormalizedPoint, OcrImageRef,
    OcrPageResult, OcrProvider, OverlayCommand, OverlayController, PhysicalPoint, PptEditRequest,
    UiaInspectResult, UiaQueryOptions, WindowInfo, WindowsError, DEFAULT_OCR_CONFIDENCE_THRESHOLD,
};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::executor::{
    image_xy_to_normalized, ConfirmationHandler, DesktopToolExecutor, LocalizationAttempt,
    ResolvedTarget, ToolExecutionOutcome, UiaLocalizationTrace,
};
use super::locator_subagent::{
    build_subagent_session_config, is_subagent_tool_allowed, wait_for_subagent_event,
    SubagentEventWait,
};
use super::playbook::match_app_playbook;
use super::tools::{
    core_tool_definitions, mcp_descriptors_to_tool_definitions, parse_tool_call, DesktopBatchStep,
    DesktopToolCall, TaskPlanStatus, TaskPlanStep, WindowFocusAction,
};

/// Structured physical abort metadata from a kill switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillSwitchAbortInfo {
    pub source: String,
    pub triggered_at_ms: Option<u64>,
}

/// Abstraction over a physical-input kill switch for one cancellation token.
pub trait KillSwitch: Send + Sync {
    /// Token cancelled when the kill switch triggers.
    fn token(&self) -> CancellationToken;
    /// Enable physical abort detection for an active turn.
    fn arm(&self);
    /// Disable physical abort detection between turns.
    fn disarm(&self);
    /// Stop background hook resources (idempotent).
    fn stop(&self);
    /// Structured abort metadata if a physical abort has triggered.
    fn abort_info(&self) -> Option<KillSwitchAbortInfo> {
        None
    }
}

/// Factory that produces a fresh kill switch + cancellation token on demand.
pub trait KillSwitchFactory: Send + Sync {
    /// Create a new armed-capable kill switch.
    fn create(&self) -> Result<Box<dyn KillSwitch>, String>;
}

type LatestStreamFallback = Arc<Mutex<Option<(Vec<u8>, u32, u32)>>>;

/// Shared lock-free flags between the engine and capture callback.
#[derive(Debug, Clone, Default)]
pub struct CaptureSignals {
    pub action_epoch_ms: Arc<AtomicU64>,
    pub action_seq: Arc<AtomicU64>,
    pub last_effect_action_seq: Arc<AtomicU64>,
    pub last_effect_ms: Arc<AtomicU64>,
    pub first_effect_ms: Arc<AtomicU64>,
    pub session_active: Arc<AtomicBool>,
    pub force_high_res: Arc<AtomicBool>,
    pub privacy_paused: Arc<AtomicBool>,
}

/// On-demand high-resolution JPEG source used by L2 visual grounding.
pub trait HighResFrameSource: Send + Sync {
    fn encode_latest(&self, options: EncodeOptions) -> Result<Option<EncodedFrame>, CaptureError>;
    fn clear(&self) {}
    /// Latest full-resolution raw BGRA frame (privacy-cleared caches return None).
    fn latest_raw_frame(&self) -> Option<Arc<RawFrame>> {
        None
    }
}

/// Dependencies injected into [`SessionEngine::start`].
pub struct EngineDependencies {
    pub executor: Arc<DesktopToolExecutor>,
    pub confirmation: Arc<dyn ConfirmationHandler>,
    pub kill_switch_factory: Arc<dyn KillSwitchFactory>,
    pub frames: Option<LatestFrameReceiver>,
    /// Shared flag with the capture encoder to force one immediate encode when
    /// entering the Verifying state.
    pub force_encode: Option<Arc<AtomicBool>>,
    /// Shared metrics registry (defaults to a fresh registry when omitted).
    pub metrics: Option<Arc<MetricsRegistry>>,
    /// Optional JSONL telemetry writer.
    pub telemetry: Option<Arc<TelemetryWriter>>,
    /// Centralized redactor used for text log previews.
    pub redactor: Option<Arc<LogRedactor>>,
    /// Optional L2 visual grounding provider.
    pub grounding: Option<Arc<dyn GroundingProvider>>,
    /// Optional high-resolution raw-frame source for L2 grounding.
    pub high_res_frame: Option<Arc<dyn HighResFrameSource>>,
    /// Optional Windows local OCR provider for L1.5 localization and screen reading.
    pub ocr: Option<Arc<dyn OcrProvider>>,
    /// Maximum image width for on-demand grounding JPEG encoding.
    pub grounding_max_width: u32,
    /// JPEG quality for on-demand grounding image encoding.
    pub jpeg_quality: u8,
    /// Privacy window blacklist; when matched frames/L2 uploads are blocked.
    pub privacy_filter: Option<Arc<PrivacyFilter>>,
    /// Shared Smart FPS / action-epoch capture signals.
    pub capture_signals: Option<CaptureSignals>,
    /// Maximum width used when settling/encoding a fresh verification frame.
    pub stream_max_width: u32,
    /// Optional MCP tool router for external tool discovery and calls.
    pub mcp_router: Option<Arc<tokio::sync::Mutex<dive_mcp::McpToolRouter>>>,
    /// Optional Direct2D overlay controller for visual feedback.
    pub overlay: Option<Arc<dyn OverlayController>>,
    /// Shared realtime provider factory used to open isolated locator subconnections.
    pub realtime_provider: Option<Arc<dyn RealtimeProvider>>,
}

/// Tunable engine options.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineOptions {
    pub mode: ExecutionMode,
    pub confirm_high_risk: bool,
    pub idle_fps: f64,
    pub include_sensitive_content: bool,
    pub verify_delay_ms: u64,
    pub max_tool_rounds: usize,
    /// Delay between starting a virtual cursor glide and clicking (ms).
    pub cursor_glide_delay_ms: u64,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::Drive,
            confirm_high_risk: true,
            idle_fps: 0.5,
            include_sensitive_content: false,
            verify_delay_ms: 250,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            cursor_glide_delay_ms: 360,
        }
    }
}

/// Errors returned by the orchestration engine.
#[derive(Debug)]
pub enum EngineError {
    Provider(String),
    State(String),
    KillSwitch(String),
    InvalidState(String),
    ConnectionClosed,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(message) => write!(f, "provider error: {message}"),
            Self::State(message) => write!(f, "state machine error: {message}"),
            Self::KillSwitch(message) => write!(f, "kill switch error: {message}"),
            Self::InvalidState(message) => write!(f, "invalid engine state: {message}"),
            Self::ConnectionClosed => write!(f, "realtime connection closed"),
        }
    }
}

impl std::error::Error for EngineError {}

enum TurnSignal {
    Abort(&'static str),
    Event(Option<RealtimeEvent>),
}

enum ToolOutcome {
    Continue,
    Aborted,
    TurnEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameRefreshReply {
    Fresh,
    TimedOut,
    NeedsFallback,
}

struct FrameRefreshRequest {
    min_action_seq: u64,
    action_finished_ms: u64,
    timeout: Duration,
    settle: Duration,
    max_settle: Duration,
    reply: tokio::sync::oneshot::Sender<FrameRefreshReply>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshOutcome {
    Fresh,
    TimedOut,
    NeedsFallback,
    Aborted,
}

#[derive(Debug, Clone, Copy, Default)]
struct DeliveredFrameState {
    action_seq: u64,
    at_ms: u64,
}

enum LocalizationPlan {
    Proceed(Option<ResolvedTarget>),
    Failed {
        code: String,
        message: String,
        uia_trace: Option<UiaLocalizationTrace>,
    },
    Aborted,
}

enum OcrRunOutcome {
    Page(OcrPageResult),
    ProviderError(String),
    TaskError(String),
    Aborted(&'static str),
}

#[derive(Debug, Clone)]
struct LocalizationFailure {
    code: String,
    message: String,
    uia_trace: Option<UiaLocalizationTrace>,
}

/// Maximum distance between a provided `image_xy` hint and an L1.5 OCR
/// match before the OCR override is rejected to prevent cross-screen clicks.
const OCR_L15_MAX_HINT_DISTANCE_PX: f64 = 220.0;

#[derive(Debug, Clone, Default)]
struct CallLocalization {
    resolved: Option<ResolvedTarget>,
    failure: Option<LocalizationFailure>,
}

enum CallLocalizationOutcome {
    Proceed(CallLocalization),
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentLoopStatus {
    Completed,
    Rejected,
    Aborted,
}

struct SubagentLoopReport {
    status: SubagentLoopStatus,
    summary: String,
    steps_used: usize,
    max_steps: usize,
    executed_actions: Vec<String>,
    stopped_reason: Option<String>,
    focused_control: Option<serde_json::Value>,
    write_actions: usize,
    last_action_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentConfirmOutcome {
    Approved,
    Rejected,
    Aborted,
}

#[derive(Debug, Clone)]
struct TaskPlanState {
    goal: String,
    steps: Vec<TaskPlanStep>,
    note: Option<String>,
}

/// End-to-end realtime orchestration engine.
pub struct SessionEngine {
    sender: RealtimeSender,
    events: RealtimeEventStream,
    state: SessionStateMachine,
    event_bus: EventBus,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    kill_switch_factory: Arc<dyn KillSwitchFactory>,
    kill_switch: Option<Box<dyn KillSwitch>>,
    mode: ExecutionMode,
    confirm_high_risk: bool,
    action_ids: ActionIdGenerator,
    abort_signal: CancellationToken,
    shutdown_token: CancellationToken,
    frame_refresh: Option<tokio::sync::mpsc::Sender<FrameRefreshRequest>>,
    frame_paused: Option<Arc<AtomicBool>>,
    frame_task: Option<JoinHandle<()>>,
    force_encode: Option<Arc<AtomicBool>>,
    verify_delay_ms: u64,
    max_tool_rounds: usize,
    cursor_glide_delay_ms: u64,
    next_action_seq: u64,
    stream_max_width: u32,
    last_sent_image_dims: Arc<AtomicU64>,
    turn_error: Option<String>,
    recent_click_points: Vec<(i32, i32)>,
    grounding: Option<Arc<dyn GroundingProvider>>,
    high_res_frame: Option<Arc<dyn HighResFrameSource>>,
    ocr: Option<Arc<dyn OcrProvider>>,
    grounding_max_width: u32,
    jpeg_quality: u8,
    privacy_filter: Option<Arc<PrivacyFilter>>,
    capture_signals: Option<CaptureSignals>,
    latest_stream_fallback: Option<LatestStreamFallback>,
    ignored_response_ids: HashSet<String>,
    metrics: Arc<MetricsRegistry>,
    telemetry: Option<Arc<TelemetryWriter>>,
    session_id: SessionId,
    model_name: String,
    realtime_model_name: String,
    session_started: Instant,
    turn_ids: TurnIdGenerator,
    state_entered_at: Instant,
    current_turn_id: Option<TurnId>,
    current_turn_started: Option<Instant>,
    turn_tool_rounds: u64,
    turn_last_request_ms: u64,
    turn_last_ttft_ms: Option<u64>,
    turn_last_total_tokens: Option<u64>,
    turn_total_tokens: u64,
    llm_request_started: Option<Instant>,
    llm_first_token_at: Option<Instant>,
    current_request_ttft_ms: Option<u64>,
    current_request_elapsed_ms: Option<u64>,
    response_tool_counts: BTreeMap<String, u64>,
    include_sensitive_content: bool,
    redactor: Arc<LogRedactor>,
    mcp_router: Option<Arc<tokio::sync::Mutex<dive_mcp::McpToolRouter>>>,
    overlay: Option<Arc<dyn OverlayController>>,
    session_config: RealtimeSessionConfig,
    active_plan: Option<TaskPlanState>,
    next_turn_needs_thinking: bool,
    counted_tool_response_ids: HashSet<String>,
    consecutive_tool_failures: u32,
    turn_budget_exhausted: bool,
    turn_budget_reached_published: bool,
    provider_has_pending_request_options: bool,
    pending_request_thinking: bool,
    pending_request_disable_tools: bool,
    realtime_provider: Option<Arc<dyn RealtimeProvider>>,
    pending_extra_images: Vec<ExtraImage>,
    active_foreground_process: Option<String>,
}

impl SessionEngine {
    /// Connect the provider, start optional frame pushing and enter Listening.
    pub async fn start(
        provider: &dyn RealtimeProvider,
        mut session: RealtimeSessionConfig,
        deps: EngineDependencies,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        if let Some(router) = &deps.mcp_router {
            let active = router.lock().await.active_tools();
            if !active.is_empty() {
                session
                    .tools
                    .extend(mcp_descriptors_to_tool_definitions(&active));
            }
        }
        let session_config = session.clone();
        let connection = provider
            .connect(session)
            .await
            .map_err(|error| EngineError::Provider(error.to_string()))?;
        let (sender, events) = connection.split();
        let kill_switch = deps
            .kill_switch_factory
            .create()
            .map_err(EngineError::KillSwitch)?;

        let shutdown_token = CancellationToken::new();
        let metrics = deps
            .metrics
            .unwrap_or_else(|| Arc::new(MetricsRegistry::new()));
        let session_id = SessionId::generate();
        let model_name = provider.model_name().to_owned();
        let realtime_model_name = provider.model_name().to_owned();
        let telemetry = deps.telemetry;
        let redactor = deps
            .redactor
            .unwrap_or_else(|| Arc::new(LogRedactor::default()));
        if let Some(writer) = &telemetry {
            writer.set_session_id(session_id.clone());
            writer.write_session_start(
                &session_id,
                provider.provider_name(),
                provider.model_name(),
                options.mode.as_str(),
            );
        }
        let mut engine = Self {
            sender,
            events,
            state: SessionStateMachine::new(),
            event_bus: EventBus::default(),
            executor: deps.executor,
            confirmation: deps.confirmation,
            kill_switch_factory: deps.kill_switch_factory,
            kill_switch: Some(kill_switch),
            mode: options.mode,
            confirm_high_risk: options.confirm_high_risk,
            action_ids: ActionIdGenerator::new(),
            abort_signal: CancellationToken::new(),
            shutdown_token,
            frame_refresh: None,
            frame_paused: None,
            frame_task: None,
            force_encode: deps.force_encode,
            verify_delay_ms: options.verify_delay_ms,
            max_tool_rounds: options.max_tool_rounds,
            cursor_glide_delay_ms: options.cursor_glide_delay_ms,
            next_action_seq: 0,
            stream_max_width: deps.stream_max_width,
            last_sent_image_dims: Arc::new(AtomicU64::new(0)),
            turn_error: None,
            recent_click_points: Vec::new(),
            grounding: deps.grounding,
            high_res_frame: deps.high_res_frame,
            ocr: deps.ocr,
            grounding_max_width: deps.grounding_max_width,
            jpeg_quality: deps.jpeg_quality,
            privacy_filter: deps.privacy_filter,
            capture_signals: deps.capture_signals,
            latest_stream_fallback: None,
            ignored_response_ids: HashSet::new(),
            metrics,
            telemetry,
            session_id,
            model_name,
            realtime_model_name,
            session_started: Instant::now(),
            turn_ids: TurnIdGenerator::new(),
            state_entered_at: Instant::now(),
            current_turn_id: None,
            current_turn_started: None,
            turn_tool_rounds: 0,
            turn_last_request_ms: 0,
            turn_last_ttft_ms: None,
            turn_last_total_tokens: None,
            turn_total_tokens: 0,
            llm_request_started: None,
            llm_first_token_at: None,
            current_request_ttft_ms: None,
            current_request_elapsed_ms: None,
            response_tool_counts: BTreeMap::new(),
            include_sensitive_content: options.include_sensitive_content,
            redactor,
            mcp_router: deps.mcp_router,
            overlay: deps.overlay,
            session_config,
            active_plan: None,
            next_turn_needs_thinking: false,
            counted_tool_response_ids: HashSet::new(),
            consecutive_tool_failures: 0,
            turn_budget_exhausted: false,
            turn_budget_reached_published: false,
            provider_has_pending_request_options: false,
            pending_request_thinking: false,
            pending_request_disable_tools: false,
            realtime_provider: deps.realtime_provider,
            pending_extra_images: Vec::new(),
            active_foreground_process: None,
        };

        if let Some(frames) = deps.frames {
            engine.spawn_frame_task(frames, options.idle_fps);
        }
        engine.transition_to(SessionState::Listening)?;
        Ok(engine)
    }

    fn spawn_frame_task(&mut self, frames: LatestFrameReceiver, _idle_fps: f64) {
        let (refresh_tx, refresh_rx) = tokio::sync::mpsc::channel::<FrameRefreshRequest>(4);
        let paused = Arc::new(AtomicBool::new(false));
        let sender = self.sender.clone();
        let shutdown = self.shutdown_token.clone();
        let paused_task = Arc::clone(&paused);
        let metrics = Arc::clone(&self.metrics);
        let executor = Arc::clone(&self.executor);
        let privacy_filter = self.privacy_filter.clone();
        let event_bus = self.event_bus.clone();
        let capture_signals = self.capture_signals.clone();
        let high_res_frame = self.high_res_frame.clone();
        let last_sent_image_dims = Arc::clone(&self.last_sent_image_dims);
        let stream_max_width = self.stream_max_width;
        let jpeg_quality = self.jpeg_quality;
        let latest_fallback = Arc::new(Mutex::new(None));
        self.latest_stream_fallback = Some(Arc::clone(&latest_fallback));
        let handle = tokio::spawn(async move {
            run_frame_push_task(
                frames,
                sender,
                shutdown,
                refresh_rx,
                paused_task,
                metrics,
                executor,
                privacy_filter,
                event_bus,
                latest_fallback,
                capture_signals,
                high_res_frame,
                last_sent_image_dims,
                stream_max_width,
                jpeg_quality,
            )
            .await;
        });
        self.frame_refresh = Some(refresh_tx);
        self.frame_paused = Some(paused);
        self.frame_task = Some(handle);
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_frame_refresh(
        &mut self,
        force_capture: bool,
        timeout_ms: u64,
        min_action_seq: u64,
        action_finished_ms: u64,
        settle_ms: u64,
        max_settle_ms: u64,
        kill_token: &CancellationToken,
    ) -> Result<RefreshOutcome, EngineError> {
        let Some(refresh_tx) = self.frame_refresh.clone() else {
            return Ok(RefreshOutcome::TimedOut);
        };
        if force_capture {
            if let Some(force) = &self.force_encode {
                force.store(true, Ordering::Release);
            }
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if refresh_tx
            .send(FrameRefreshRequest {
                min_action_seq,
                action_finished_ms,
                timeout: Duration::from_millis(timeout_ms),
                settle: Duration::from_millis(settle_ms),
                max_settle: Duration::from_millis(max_settle_ms),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Ok(RefreshOutcome::TimedOut);
        }
        let kill = kill_token.clone();
        let user_abort = self.abort_signal.clone();
        tokio::select! {
            biased;
            _ = kill.cancelled() => {
                self.handle_abort("kill_switch_during_frame_refresh").await?;
                Ok(RefreshOutcome::Aborted)
            }
            _ = user_abort.cancelled() => {
                self.handle_abort("user_abort_during_frame_refresh").await?;
                Ok(RefreshOutcome::Aborted)
            }
            result = reply_rx => match result {
                Ok(FrameRefreshReply::Fresh) => Ok(RefreshOutcome::Fresh),
                Ok(FrameRefreshReply::NeedsFallback) => Ok(RefreshOutcome::NeedsFallback),
                Ok(FrameRefreshReply::TimedOut) | Err(_) => Ok(RefreshOutcome::TimedOut),
            },
        }
    }

    /// Current execution mode.
    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    /// Update execution mode between turns.
    pub fn set_mode(&mut self, mode: ExecutionMode) {
        self.mode = mode;
    }

    /// Shared metrics registry used by this engine (for desktop UI reuse).
    pub fn metrics(&self) -> Arc<MetricsRegistry> {
        Arc::clone(&self.metrics)
    }

    /// Whether the injected overlay is excluded from screen capture. With no
    /// overlay nothing is overlaid, so capture remains clean.
    pub fn overlay_capture_excluded(&self) -> bool {
        self.overlay
            .as_ref()
            .map(|overlay| overlay.is_capture_excluded())
            .unwrap_or(true)
    }

    fn send_overlay(&self, command: OverlayCommand) {
        if let Some(overlay) = &self.overlay {
            if let Err(error) = overlay.send(command) {
                tracing::debug!(%error, "overlay command failed");
            }
        }
    }

    /// Current session state.
    pub fn state(&self) -> SessionState {
        self.state.state()
    }

    /// Monotonic identifier generated for this session.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Current immutable metrics snapshot.
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.metrics
            .record_clipboard_retry_count(dive_windows::clipboard_retry_count());
        self.metrics.snapshot()
    }

    /// Subscribe to bounded runtime observation events.
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<RuntimeEvent> {
        self.event_bus.subscribe()
    }

    /// A cancellation token that can abort the currently active turn (`/abort`).
    pub fn abort_handle(&self) -> CancellationToken {
        self.abort_signal.clone()
    }

    fn transition_to(&mut self, next: SessionState) -> Result<(), EngineError> {
        let from = self.state.state();
        if let Err(error) = self.state.transition_to(next) {
            self.metrics.record_invalid_transition();
            return Err(EngineError::State(error.to_string()));
        }
        let elapsed_ms =
            u64::try_from(self.state_entered_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.metrics.record_state_duration(from, elapsed_ms);
        self.state_entered_at = Instant::now();
        if let Some(signals) = &self.capture_signals {
            let active = matches!(
                next,
                SessionState::Thinking
                    | SessionState::ToolRouting
                    | SessionState::Grounding
                    | SessionState::Confirming
                    | SessionState::Acting
                    | SessionState::Verifying
            );
            signals.session_active.store(active, Ordering::Release);
        }
        self.event_bus
            .publish(RuntimeEvent::StateChanged { from, to: next });
        Ok(())
    }

    fn begin_llm_request(&mut self) {
        self.llm_request_started = Some(Instant::now());
        self.llm_first_token_at = None;
        self.current_request_ttft_ms = None;
        self.current_request_elapsed_ms = None;
        self.metrics.record_llm_request();
    }

    fn note_first_token(&mut self) {
        if self.llm_first_token_at.is_none() {
            if let Some(started) = self.llm_request_started {
                let ttft = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.llm_first_token_at = Some(Instant::now());
                self.turn_last_ttft_ms = Some(ttft);
                self.current_request_ttft_ms = Some(ttft);
                self.metrics.record_llm_ttft(ttft);
            }
        }
    }

    fn freeze_request_elapsed(&mut self) {
        if self.current_request_elapsed_ms.is_none() {
            if let Some(started) = self.llm_request_started {
                self.current_request_elapsed_ms = Some(elapsed_ms(started));
            }
        }
    }

    fn task_plan_observation_note(&self) -> Option<String> {
        let plan = self.active_plan.as_ref()?;
        let mut text = format!("[当前任务进度] 目标：{}", plan.goal);
        for (index, step) in plan.steps.iter().enumerate() {
            text.push_str(&format!(
                " | {}.{} {}",
                index + 1,
                step.status.marker(),
                step.title
            ));
        }
        if let Some(note) = plan
            .note
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            text.push_str(&format!(" | 备注：{note}"));
        }
        Some(text)
    }

    fn build_next_request_options(&mut self) -> NextRequestOptions {
        let extra_images = self.pending_extra_images.clone();
        let max_rounds = self.max_tool_rounds;
        let max_rounds_u64 = u64::try_from(max_rounds).unwrap_or(u64::MAX);
        let budget_now = max_rounds > 0 && self.turn_tool_rounds >= max_rounds_u64;
        if budget_now || self.turn_budget_exhausted {
            self.turn_budget_exhausted = true;
            self.pending_request_disable_tools = true;
            let mut note = format!(
                "[收尾提示] 已达本轮最大决策轮次（{max_rounds} 轮），工具已暂停，请勿再调用工具，直接用简明中文汇报：① 已完成的具体操作；② 当前屏幕/窗口状态；③ 剩余待办，并提示用户可点击「继续执行」继续。"
            );
            if let Some(plan_note) = self.task_plan_observation_note() {
                note.push('\n');
                note.push_str(&plan_note);
            }
            return NextRequestOptions {
                thinking: None,
                disable_tools: true,
                observation_note: Some(note),
                extra_images,
            };
        }
        if self.next_turn_needs_thinking {
            self.pending_request_thinking = true;
            self.next_turn_needs_thinking = false;
        }
        let mut note_parts = Vec::new();
        if let Some(plan_note) = self.task_plan_observation_note() {
            note_parts.push(plan_note);
        }
        if let Some(playbook) = self
            .active_foreground_process
            .as_deref()
            .and_then(match_app_playbook)
        {
            note_parts.push(format!(
                "[应用操作提示: {}] {}",
                playbook.app_id, playbook.guidance
            ));
        }
        if max_rounds > 0 {
            let remaining = max_rounds
                .saturating_sub(usize::try_from(self.turn_tool_rounds).unwrap_or(usize::MAX));
            if (1..=3).contains(&remaining) {
                note_parts.push(format!(
                    "[步数提醒] 本轮剩余 {remaining} 轮决策预算，请优先用 desktop_batch 合并剩余可视化操作并尽快完成收尾。"
                ));
            }
        }
        let thinking = if self.pending_request_thinking && !self.pending_request_disable_tools {
            Some("enabled".to_owned())
        } else {
            None
        };
        NextRequestOptions {
            thinking,
            disable_tools: false,
            observation_note: if note_parts.is_empty() {
                None
            } else {
                Some(note_parts.join("\n"))
            },
            extra_images,
        }
    }

    async fn apply_next_request_options_before_trigger(&mut self) -> Result<(), EngineError> {
        let options = self.build_next_request_options();
        if !options.is_empty() {
            self.sender
                .set_next_request_options(options)
                .await
                .map_err(|error| EngineError::Provider(error.to_string()))?;
            self.provider_has_pending_request_options = true;
            return Ok(());
        }
        if self.provider_has_pending_request_options {
            self.sender
                .set_next_request_options(NextRequestOptions::default())
                .await
                .map_err(|error| EngineError::Provider(error.to_string()))?;
            self.provider_has_pending_request_options = false;
        }
        Ok(())
    }

    async fn clear_pending_request_options(&mut self) {
        if self.provider_has_pending_request_options {
            let _ = self
                .sender
                .set_next_request_options(NextRequestOptions::default())
                .await;
            self.provider_has_pending_request_options = false;
        }
    }

    async fn finish_turn_ended_cleanup(&mut self) {
        self.clear_pending_request_options().await;
        self.pending_request_thinking = false;
        self.pending_request_disable_tools = false;
        self.turn_budget_exhausted = false;
        self.next_turn_needs_thinking = false;
        self.pending_extra_images.clear();
    }

    fn publish_turn_budget_reached(&mut self) {
        if self.turn_budget_reached_published {
            return;
        }
        self.turn_budget_reached_published = true;
        if self.turn_error.is_none() {
            self.turn_error = Some("max_tool_rounds_reached".to_owned());
        }
        self.event_bus.publish(RuntimeEvent::TurnBudgetReached {
            completed_rounds: usize::try_from(self.turn_tool_rounds).unwrap_or(usize::MAX),
            max_rounds: self.max_tool_rounds,
        });
    }

    async fn send_function_output(
        &mut self,
        call_id: &str,
        output: String,
        trigger_response: bool,
    ) -> Result<(), EngineError> {
        if trigger_response {
            self.apply_next_request_options_before_trigger().await?;
        }
        self.sender
            .send_function_call_output(
                FunctionCallOutput {
                    call_id: call_id.to_owned(),
                    output,
                },
                trigger_response,
            )
            .await
            .map_err(|error| EngineError::Provider(error.to_string()))
    }

    fn note_tool_outcome_for_thinking(&mut self, success: bool) {
        if success {
            self.consecutive_tool_failures = 0;
            return;
        }
        self.consecutive_tool_failures = self.consecutive_tool_failures.saturating_add(1);
        if self.consecutive_tool_failures >= 2 {
            self.next_turn_needs_thinking = true;
            self.consecutive_tool_failures = 0;
        }
    }

    /// Update recent click history (window length 2) and return true when the
    /// second click lands within 24px, attaching the actionable hint to output.
    fn record_click_stagnation(&mut self, output_value: &mut serde_json::Value) -> bool {
        let x = output_value.get("x").and_then(serde_json::Value::as_i64);
        let y = output_value.get("y").and_then(serde_json::Value::as_i64);
        let (Some(x), Some(y)) = (x, y) else {
            self.recent_click_points.clear();
            return false;
        };
        let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) else {
            self.recent_click_points.clear();
            return false;
        };
        self.recent_click_points.push((x, y));
        if self.recent_click_points.len() > 2 {
            let overflow = self.recent_click_points.len() - 2;
            self.recent_click_points.drain(..overflow);
        }
        if self.recent_click_points.len() >= 2 {
            let sample = &self.recent_click_points[self.recent_click_points.len() - 2..];
            let (x1, y1) = sample[0];
            let (x2, y2) = sample[1];
            if x1.abs_diff(x2) <= 24 && y1.abs_diff(y2) <= 24 {
                if let Some(object) = output_value.as_object_mut() {
                    object.insert(
                        "hint".to_owned(),
                        json!("你已连续 2 次点击几乎相同位置，请勿继续重复单击：聊天/搜索列表条目请改用双击（button: \"double_left\"）或按 Enter；若误入搜索弹窗请按 Esc 返回；或改用更精确的 image_xy/目标，仍无响应请向用户说明情况。"),
                    );
                }
                return true;
            }
        }
        false
    }

    fn risk_label(risk: RiskLevel) -> u8 {
        match risk {
            RiskLevel::L0ReadOnly => 0,
            RiskLevel::L1StandardWrite => 1,
            RiskLevel::L2HighRisk => 2,
        }
    }

    fn rebuild_kill_switch(&mut self) -> Result<(), EngineError> {
        if let Some(old) = self.kill_switch.take() {
            old.stop();
        }
        let fresh = self
            .kill_switch_factory
            .create()
            .map_err(EngineError::KillSwitch)?;
        self.kill_switch = Some(fresh);
        Ok(())
    }

    fn arm_round(&mut self) -> Result<CancellationToken, EngineError> {
        let needs_rebuild = match self.kill_switch.as_ref() {
            Some(switch) => switch.token().is_cancelled(),
            None => true,
        };
        if needs_rebuild {
            self.rebuild_kill_switch()?;
        }
        let switch = self
            .kill_switch
            .as_ref()
            .ok_or_else(|| EngineError::KillSwitch("kill switch unavailable".to_owned()))?;
        switch.arm();
        if let Some(paused) = &self.frame_paused {
            paused.store(false, Ordering::Release);
        }
        Ok(switch.token())
    }

    fn end_round(&mut self) {
        if let Some(switch) = self.kill_switch.as_ref() {
            switch.disarm();
        }
    }

    fn remember_ignored_response_id(&mut self, response_id: Option<&str>) {
        const MAX_IGNORED_RESPONSE_IDS: usize = 64;
        let Some(id) = response_id.map(str::trim).filter(|value| !value.is_empty()) else {
            return;
        };
        if self.ignored_response_ids.len() >= MAX_IGNORED_RESPONSE_IDS {
            self.ignored_response_ids.clear();
        }
        self.ignored_response_ids.insert(id.to_owned());
    }

    fn remember_ignored_response_ids(&mut self, ids: &mut HashSet<String>) {
        for id in ids.drain() {
            self.remember_ignored_response_id(Some(&id));
        }
    }

    /// Send user text to the model and drive the complete turn (including any
    /// tool calls, confirmations and follow-up responses) until Listening.
    pub async fn handle_user_text(&mut self, text: &str) -> Result<(), EngineError> {
        if self.state.state() != SessionState::Listening {
            return Err(EngineError::InvalidState(format!(
                "cannot accept user text while in {}",
                self.state.state()
            )));
        }
        if text.trim().is_empty() {
            return Ok(());
        }

        let turn_id = self.turn_ids.next_id();
        let span = tracing::info_span!(
            "turn",
            session_id = %self.session_id,
            turn_id = turn_id.0
        );
        self.handle_user_text_with_turn(text, turn_id)
            .instrument(span)
            .await
    }

    /// Continue the current task after a graceful round-budget wrap-up or a
    /// user pause, preserving the active task plan and enabling one-shot
    /// thinking on the first continuation request.
    pub async fn continue_current_task(&mut self) -> Result<(), EngineError> {
        if self.state.state() != SessionState::Listening {
            return Err(EngineError::InvalidState(format!(
                "cannot continue task while in {}",
                self.state.state()
            )));
        }
        let turn_id = self.turn_ids.next_id();
        let span = tracing::info_span!(
            "turn",
            session_id = %self.session_id,
            turn_id = turn_id.0
        );
        self.drive_turn(CONTINUE_TASK_PROMPT, turn_id, false, true)
            .instrument(span)
            .await
    }

    async fn handle_user_text_with_turn(
        &mut self,
        text: &str,
        turn_id: TurnId,
    ) -> Result<(), EngineError> {
        self.drive_turn(text, turn_id, true, false).await
    }

    async fn drive_turn(
        &mut self,
        text: &str,
        turn_id: TurnId,
        clear_plan: bool,
        continue_first: bool,
    ) -> Result<(), EngineError> {
        let input_preview =
            format_sensitive_text(text, self.include_sensitive_content, 160, &self.redactor);
        tracing::info!(
            input = %input_preview,
            chars = text.chars().count(),
            clear_plan,
            continue_first,
            "user input received"
        );
        let mut kill_token = self.arm_round()?;
        self.current_turn_id = Some(turn_id);
        self.current_turn_started = Some(Instant::now());
        self.turn_tool_rounds = 0;
        self.turn_last_request_ms = 0;
        self.turn_last_ttft_ms = None;
        self.turn_last_total_tokens = None;
        self.turn_total_tokens = 0;
        self.turn_error = None;
        self.recent_click_points.clear();
        self.response_tool_counts.clear();
        self.counted_tool_response_ids.clear();
        self.consecutive_tool_failures = 0;
        self.turn_budget_exhausted = false;
        self.turn_budget_reached_published = false;
        self.pending_request_thinking = false;
        self.pending_request_disable_tools = false;
        self.pending_extra_images.clear();
        match self.executor.foreground_window_info().await {
            Some(window) if window.pid == std::process::id() => {
                // Own capsule/overlay/confirmation window: keep the last
                // external application process so its Playbook is not lost.
            }
            Some(window) => {
                self.active_foreground_process = if window.process_name.trim().is_empty() {
                    None
                } else {
                    Some(window.process_name)
                };
            }
            None => {
                self.active_foreground_process = None;
            }
        }
        if clear_plan {
            self.active_plan = None;
            self.event_bus
                .publish(RuntimeEvent::TaskPlanUpdated { summary: None });
        }
        self.next_turn_needs_thinking = if continue_first {
            true
        } else if clear_plan {
            should_enable_initial_thinking(text)
        } else {
            false
        };
        if self.frame_refresh.is_some() {
            let refresh = self
                .request_frame_refresh(true, 150, 0, 0, 0, 0, &kill_token)
                .await?;
            if refresh == RefreshOutcome::Aborted {
                self.end_round();
                let elapsed_ms = self.current_turn_started.map(elapsed_ms).unwrap_or(0);
                self.finalize_turn(turn_id, elapsed_ms, Some("aborted_before_send"));
                self.abort_signal = CancellationToken::new();
                return Ok(());
            }
        }
        self.transition_to(SessionState::Thinking)?;
        if let Err(error) = self.apply_next_request_options_before_trigger().await {
            self.event_bus.publish(RuntimeEvent::ProviderError {
                message: error.to_string(),
            });
            self.handle_abort("send_failed").await?;
            self.end_round();
            let elapsed_ms = self.current_turn_started.map(elapsed_ms).unwrap_or(0);
            self.finalize_turn(turn_id, elapsed_ms, Some(&error.to_string()));
            self.abort_signal = CancellationToken::new();
            return Err(error);
        }
        if let Err(error) = self.sender.send_text(text.to_owned(), true).await {
            self.event_bus.publish(RuntimeEvent::ProviderError {
                message: error.to_string(),
            });
            self.handle_abort("send_failed").await?;
            self.end_round();
            let elapsed_ms = self.current_turn_started.map(elapsed_ms).unwrap_or(0);
            self.finalize_turn(turn_id, elapsed_ms, Some(&error.to_string()));
            self.abort_signal = CancellationToken::new();
            return Err(EngineError::Provider(error.to_string()));
        }
        self.begin_llm_request();

        let result = self.process_turn(&mut kill_token).await;
        self.end_round();
        if result.is_err() && self.state.state().is_active() {
            let _ = self.transition_to(SessionState::Aborted);
            let _ = self.transition_to(SessionState::Listening);
        }
        let elapsed_ms = self.current_turn_started.map(elapsed_ms).unwrap_or(0);
        let error_text = result.as_ref().err().map(ToString::to_string);
        self.finalize_turn(turn_id, elapsed_ms, error_text.as_deref());
        self.abort_signal = CancellationToken::new();
        result
    }

    fn finalize_turn(&mut self, turn_id: TurnId, elapsed_ms: u64, error: Option<&str>) {
        self.metrics.record_turn(elapsed_ms);
        self.metrics.update_max_tool_rounds(self.turn_tool_rounds);
        let summary_error = error.or(self.turn_error.as_deref());
        if let Some(writer) = &self.telemetry {
            writer.write_turn_summary(
                &self.session_id,
                turn_id,
                elapsed_ms,
                self.turn_tool_rounds,
                self.turn_last_ttft_ms,
                self.turn_last_request_ms,
                if self.turn_total_tokens > 0 {
                    Some(self.turn_total_tokens)
                } else {
                    self.turn_last_total_tokens
                },
                summary_error,
            );
        }
        self.current_turn_id = None;
        self.current_turn_started = None;
        self.llm_request_started = None;
        self.llm_first_token_at = None;
        self.current_request_ttft_ms = None;
        self.current_request_elapsed_ms = None;
        self.response_tool_counts.clear();
    }

    async fn process_turn(
        &mut self,
        kill_token: &mut CancellationToken,
    ) -> Result<(), EngineError> {
        let mut tool_response_ids: HashSet<String> = HashSet::new();
        let mut tool_without_response_id: usize = 0;

        loop {
            let signal = {
                let kill = kill_token.clone();
                let user_abort = self.abort_signal.clone();
                tokio::select! {
                    biased;
                    _ = kill.cancelled() => TurnSignal::Abort("kill_switch"),
                    _ = user_abort.cancelled() => TurnSignal::Abort("user_abort"),
                    event = self.events.recv() => TurnSignal::Event(event),
                }
            };

            match signal {
                TurnSignal::Abort(reason) => {
                    if self.turn_budget_exhausted {
                        self.publish_turn_budget_reached();
                    }
                    self.remember_ignored_response_ids(&mut tool_response_ids);
                    self.handle_abort(reason).await?;
                    return Ok(());
                }
                TurnSignal::Event(None) => {
                    if self.turn_budget_exhausted {
                        self.publish_turn_budget_reached();
                    }
                    self.event_bus.publish(RuntimeEvent::ProviderError {
                        message: "realtime connection closed".to_owned(),
                    });
                    self.remember_ignored_response_ids(&mut tool_response_ids);
                    self.handle_abort("connection_closed").await?;
                    return Err(EngineError::ConnectionClosed);
                }
                TurnSignal::Event(Some(event)) => match event {
                    RealtimeEvent::SessionCreated { .. }
                    | RealtimeEvent::SessionUpdated { .. }
                    | RealtimeEvent::SpeechStarted
                    | RealtimeEvent::SpeechStopped
                    | RealtimeEvent::AudioDelta { .. }
                    | RealtimeEvent::FunctionCallArgumentsDelta { .. }
                    | RealtimeEvent::Unknown { .. } => {}
                    RealtimeEvent::AudioTranscriptDelta { delta, .. } => {
                        if !delta.is_empty() {
                            self.note_first_token();
                            self.event_bus
                                .publish(RuntimeEvent::AssistantTextDelta { text: delta });
                        }
                    }
                    RealtimeEvent::TextDelta { delta, .. } => {
                        if !delta.is_empty() {
                            self.note_first_token();
                            self.event_bus
                                .publish(RuntimeEvent::AssistantTextDelta { text: delta });
                        }
                    }
                    RealtimeEvent::TextDone { text, .. } => {
                        self.freeze_request_elapsed();
                        let preview = format_sensitive_text(
                            &text,
                            self.include_sensitive_content,
                            160,
                            &self.redactor,
                        );
                        tracing::info!(
                            text = %preview,
                            chars = text.chars().count(),
                            "assistant text done"
                        );
                        self.event_bus
                            .publish(RuntimeEvent::AssistantTextDone { text });
                    }
                    RealtimeEvent::Error { code, message } => {
                        let error_code =
                            code.clone().unwrap_or_else(|| "provider_error".to_owned());
                        self.metrics.record_llm_error(&error_code);
                        let request_ms =
                            self.current_request_elapsed_ms.take().unwrap_or_else(|| {
                                self.llm_request_started.map(elapsed_ms).unwrap_or(0)
                            });
                        let request_ttft = self.current_request_ttft_ms.take();
                        self.turn_last_request_ms = request_ms;
                        self.metrics
                            .record_llm_complete(request_ms, None, None, None, None, None, 0, 0);
                        if let Some(writer) = &self.telemetry {
                            if let Some(turn_id) = self.current_turn_id {
                                writer.write_llm_call(
                                    &self.session_id,
                                    turn_id,
                                    None,
                                    &self.model_name,
                                    request_ms,
                                    request_ttft,
                                    None,
                                    None,
                                    None,
                                    None,
                                    Some(&error_code),
                                );
                            }
                        }
                        self.llm_request_started = None;
                        self.current_request_ttft_ms = None;
                        self.current_request_elapsed_ms = None;
                        let message = match code {
                            Some(code) => format!("{code}: {message}"),
                            None => message,
                        };
                        if self.turn_budget_exhausted {
                            self.publish_turn_budget_reached();
                        }
                        self.provider_has_pending_request_options = false;
                        self.pending_request_thinking = false;
                        self.pending_request_disable_tools = false;
                        self.pending_extra_images.clear();
                        self.event_bus.publish(RuntimeEvent::ProviderError {
                            message: message.clone(),
                        });
                        self.remember_ignored_response_ids(&mut tool_response_ids);
                        if self.state.state() == SessionState::Thinking {
                            self.transition_to(SessionState::Listening)?;
                        } else if self.state.state().is_active() {
                            let _ = self.transition_to(SessionState::Aborted);
                            let _ = self.transition_to(SessionState::Listening);
                        }
                        return Err(EngineError::Provider(message));
                    }
                    RealtimeEvent::FunctionCallDone(request) => {
                        if request
                            .response_id
                            .as_deref()
                            .is_some_and(|id| self.ignored_response_ids.contains(id))
                        {
                            tracing::debug!(
                                call_id = %request.call_id,
                                response_id = ?request.response_id,
                                "dropping late function call from ignored response"
                            );
                            continue;
                        }
                        let response_already_counted = request
                            .response_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                            .is_some_and(|id| self.counted_tool_response_ids.contains(id));
                        if self.max_tool_rounds > 0
                            && self.turn_tool_rounds
                                >= u64::try_from(self.max_tool_rounds).unwrap_or(u64::MAX)
                            && !response_already_counted
                        {
                            let limit_text = format!(
                                "已达到单轮最大操作步数上限（{} 步），已自动停止以防止死循环；请查看当前界面状态后再继续下达指令。",
                                self.max_tool_rounds
                            );
                            let refusal = json!({
                                "ok": false,
                                "code": "max_tool_rounds_reached",
                                "message": limit_text,
                            });
                            let _ = self
                                .sender
                                .send_function_call_output(
                                    FunctionCallOutput {
                                        call_id: request.call_id.clone(),
                                        output: refusal.to_string(),
                                    },
                                    false,
                                )
                                .await;
                            if let Some(id) = request.response_id.as_deref() {
                                tool_response_ids.insert(id.to_owned());
                                self.remember_ignored_response_id(Some(id));
                            }
                            self.remember_ignored_response_ids(&mut tool_response_ids);
                            self.turn_budget_exhausted = true;
                            self.publish_turn_budget_reached();
                            self.event_bus
                                .publish(RuntimeEvent::AssistantTextDone { text: limit_text });
                            if self.state.state() == SessionState::Thinking {
                                self.transition_to(SessionState::Listening)?;
                            } else if self.state.state().is_active() {
                                let _ = self.transition_to(SessionState::Aborted);
                                let _ = self.transition_to(SessionState::Listening);
                            }
                            return Ok(());
                        }
                        self.note_first_token();
                        self.freeze_request_elapsed();
                        let count_key = request
                            .response_id
                            .clone()
                            .unwrap_or_else(|| "__none__".to_owned());
                        *self.response_tool_counts.entry(count_key).or_insert(0) += 1;
                        let count_decision_round = match request
                            .response_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                        {
                            Some(id) => self.counted_tool_response_ids.insert(id.to_owned()),
                            None => true,
                        };
                        if count_decision_round {
                            self.turn_tool_rounds = self.turn_tool_rounds.saturating_add(1);
                            self.metrics.record_tool_round();
                        }
                        match &request.response_id {
                            Some(id) => {
                                tool_response_ids.insert(id.clone());
                            }
                            None => {
                                tool_without_response_id =
                                    tool_without_response_id.saturating_add(1);
                            }
                        }
                        match self.handle_function_call(&request, kill_token).await? {
                            ToolOutcome::Continue => {}
                            ToolOutcome::Aborted => {
                                self.remember_ignored_response_ids(&mut tool_response_ids);
                                return Ok(());
                            }
                            ToolOutcome::TurnEnded => {
                                self.finish_turn_ended_cleanup().await;
                                self.remember_ignored_response_ids(&mut tool_response_ids);
                                return Ok(());
                            }
                        }
                    }
                    RealtimeEvent::ResponseDone {
                        response_id, usage, ..
                    } => {
                        if let Some(id) = response_id.as_deref() {
                            if self.ignored_response_ids.remove(id) {
                                self.metrics.record_ignored_response_hit();
                                continue;
                            }
                        }
                        self.provider_has_pending_request_options = false;
                        self.pending_request_thinking = false;
                        self.pending_request_disable_tools = false;
                        self.pending_extra_images.clear();
                        let request_ms =
                            self.current_request_elapsed_ms.take().unwrap_or_else(|| {
                                self.llm_request_started.map(elapsed_ms).unwrap_or(0)
                            });
                        let request_ttft = self.current_request_ttft_ms.take();
                        let count_key =
                            response_id.clone().unwrap_or_else(|| "__none__".to_owned());
                        let response_tool_calls =
                            self.response_tool_counts.remove(&count_key).unwrap_or(0);
                        let (prompt_tokens, completion_tokens, total_tokens, cached_tokens) =
                            match &usage {
                                Some(usage) => (
                                    usage.prompt_tokens,
                                    usage.completion_tokens,
                                    usage.total_tokens,
                                    usage.cached_tokens,
                                ),
                                None => (None, None, None, None),
                            };
                        self.turn_last_request_ms = request_ms;
                        self.llm_request_started = None;
                        self.metrics.record_llm_complete(
                            request_ms,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            total_tokens,
                            cached_tokens,
                            response_tool_calls,
                            response_tool_calls,
                        );
                        if let Some(total) = total_tokens {
                            self.turn_total_tokens = self.turn_total_tokens.saturating_add(total);
                            self.turn_last_total_tokens = Some(total);
                        } else if prompt_tokens.is_some() || completion_tokens.is_some() {
                            let total = prompt_tokens
                                .unwrap_or(0)
                                .saturating_add(completion_tokens.unwrap_or(0));
                            self.turn_total_tokens = self.turn_total_tokens.saturating_add(total);
                            self.turn_last_total_tokens = Some(total);
                        }
                        if let Some(writer) = &self.telemetry {
                            if let Some(turn_id) = self.current_turn_id {
                                writer.write_llm_call(
                                    &self.session_id,
                                    turn_id,
                                    response_id.as_deref(),
                                    &self.model_name,
                                    request_ms,
                                    request_ttft,
                                    prompt_tokens,
                                    completion_tokens,
                                    total_tokens,
                                    cached_tokens,
                                    None,
                                );
                            }
                        }
                        let is_tool_response = match &response_id {
                            Some(id) => {
                                if tool_response_ids.remove(id) {
                                    true
                                } else if tool_without_response_id > 0 {
                                    tool_without_response_id -= 1;
                                    true
                                } else {
                                    false
                                }
                            }
                            None => {
                                if tool_without_response_id > 0 {
                                    tool_without_response_id -= 1;
                                    true
                                } else {
                                    false
                                }
                            }
                        };
                        if !is_tool_response {
                            if self.turn_budget_exhausted {
                                self.publish_turn_budget_reached();
                            }
                            if self.state.state() == SessionState::Thinking {
                                self.transition_to(SessionState::Listening)?;
                            } else {
                                return Err(EngineError::InvalidState(format!(
                                    "response completed in unexpected state {}",
                                    self.state.state()
                                )));
                            }
                            return Ok(());
                        }
                        self.begin_llm_request();
                    }
                },
            }
        }
    }

    async fn handle_function_call(
        &mut self,
        request: &FunctionCallRequest,
        kill_token: &mut CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        match self.state.state() {
            SessionState::Thinking | SessionState::Listening => {
                if self.state.state() == SessionState::Listening {
                    self.transition_to(SessionState::Thinking)?;
                }
                self.transition_to(SessionState::ToolRouting)?;
            }
            SessionState::Verifying => {
                self.transition_to(SessionState::Thinking)?;
                self.transition_to(SessionState::ToolRouting)?;
            }
            other => {
                return Err(EngineError::InvalidState(format!(
                    "cannot route tool call in state {other}"
                )));
            }
        }

        let action_id = self.action_ids.next_id();

        // External MCP tools (`mcp__<server>__<tool>`) bypass the built-in
        // parser and are routed through the shared MCP tool router.
        let is_registered_mcp_tool = if request.name.starts_with("mcp__") {
            true
        } else if let Some(router) = &self.mcp_router {
            router.lock().await.is_mcp_tool(&request.name)
        } else {
            false
        };
        if is_registered_mcp_tool {
            return self
                .handle_mcp_tool_call(action_id, request, kill_token)
                .await;
        }

        let parsed = match parse_tool_call(request) {
            Ok(call) => call,
            Err(message) => {
                return self
                    .report_invalid_tool_arguments(action_id, request, &message)
                    .await;
            }
        };

        if parsed.tool_name() != "desktop_click" {
            self.recent_click_points.clear();
        }

        // `discover_mcp_tools` only reads the in-memory MCP catalog, so it is
        // handled as a read-only L0 action without touching dive-safety.
        if matches!(parsed, DesktopToolCall::DiscoverMcpTools { .. }) {
            return self
                .handle_discover_mcp_tools(action_id, request, &parsed)
                .await;
        }
        if matches!(parsed, DesktopToolCall::DesktopReadScreenText { .. }) {
            return self
                .handle_read_screen_text(action_id, request, &parsed, kill_token)
                .await;
        }
        if matches!(parsed, DesktopToolCall::DesktopInspectUi { .. }) {
            return self
                .handle_inspect_ui_with_options(action_id, request, &parsed)
                .await;
        }
        if matches!(parsed, DesktopToolCall::DesktopZoomRegion { .. }) {
            return self
                .handle_zoom_region(action_id, request, &parsed, kill_token)
                .await;
        }
        if let DesktopToolCall::DesktopFindAndAct {
            goal,
            region_hint_image_xy,
            max_steps,
        } = &parsed
        {
            return self
                .handle_find_and_act(
                    action_id,
                    request,
                    goal,
                    *region_hint_image_xy,
                    *max_steps,
                    kill_token,
                )
                .await;
        }
        if matches!(parsed, DesktopToolCall::PptInspectSlide { .. }) {
            return self
                .handle_ppt_inspect_slide(action_id, request, &parsed, kill_token)
                .await;
        }
        if matches!(parsed, DesktopToolCall::PptEditSlide(_)) {
            return self
                .handle_ppt_edit_slide(action_id, request, &parsed, kill_token)
                .await;
        }
        if let DesktopToolCall::TaskUpdatePlan { goal, steps, note } = &parsed {
            return self
                .handle_task_update_plan(action_id, request, goal, steps, note.as_deref())
                .await;
        }
        if let DesktopToolCall::DesktopBatch {
            goal,
            stop_on_window_change,
            steps,
        } = &parsed
        {
            return self
                .handle_desktop_batch(
                    action_id,
                    request,
                    goal.as_deref(),
                    *stop_on_window_change,
                    steps,
                    kill_token,
                )
                .await;
        }

        let foreground = self.executor.foreground_window_context().await;
        self.note_foreground_process(foreground.as_ref());
        let action_context = ActionContext {
            window_title: foreground.as_ref().map(|(title, _)| title.as_str()),
            process_name: foreground.as_ref().map(|(_, process)| process.as_str()),
            press_enter: parsed.press_enter(),
        };
        let risk_subject = parsed
            .hotkey_combo()
            .or_else(|| parsed.classification_target().map(str::to_owned));
        let risk = classify_tool_action_with_context(
            parsed.tool_name(),
            risk_subject.as_deref(),
            &action_context,
        );
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        let risk_level = Self::risk_label(risk);
        let should_localize = decision != GateDecision::GuideOnly
            && !(self.executor.is_dry_run() && super::executor::is_write_like(&parsed));
        self.metrics.record_safety_risk(risk_level);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                let decision_label = match decision {
                    GateDecision::Allow => "allow",
                    GateDecision::RequireConfirmation => "require_confirmation",
                    GateDecision::GuideOnly => "guide_only",
                };
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    parsed.tool_name(),
                    &format!("L{risk_level}"),
                    decision_label,
                );
            }
        }
        match decision {
            GateDecision::Allow => {
                let localization = if should_localize {
                    match self
                        .localize_call(&parsed, &*kill_token, foreground.as_ref())
                        .await?
                    {
                        CallLocalizationOutcome::Proceed(localization) => localization,
                        CallLocalizationOutcome::Aborted => return Ok(ToolOutcome::Aborted),
                    }
                } else {
                    CallLocalization::default()
                };
                self.transition_to(SessionState::Acting)?;
                match self
                    .execute_and_report(
                        action_id,
                        request,
                        &parsed,
                        &*kill_token,
                        localization.resolved,
                        localization.failure,
                    )
                    .await?
                {
                    Some(_outcome) => Ok(ToolOutcome::Continue),
                    None => Ok(ToolOutcome::Aborted),
                }
            }
            GateDecision::RequireConfirmation => {
                self.transition_to(SessionState::Confirming)?;
                if let Some(switch) = self.kill_switch.as_ref() {
                    switch.disarm();
                }
                if let Some(bounds) =
                    self.confirmation_highlight_bounds(&parsed, foreground.as_ref())
                {
                    self.emit_confirmation_highlight(bounds);
                }
                let summary = parsed.summary();
                self.event_bus.publish(RuntimeEvent::ConfirmationRequested {
                    action_id,
                    tool_name: parsed.tool_name().to_owned(),
                    summary: summary.clone(),
                });
                let summary_preview = format_sensitive_text(
                    &summary,
                    self.include_sensitive_content,
                    160,
                    &self.redactor,
                );
                tracing::info!(
                    tool = parsed.tool_name(),
                    summary = %summary_preview,
                    "high-risk confirmation requested"
                );
                let confirmation = Arc::clone(&self.confirmation);
                let tool_name = parsed.tool_name().to_owned();
                let confirm_future = confirmation.confirm(&tool_name, &summary);
                tokio::pin!(confirm_future);
                let decision = {
                    let user_abort = self.abort_signal.clone();
                    tokio::select! {
                        biased;
                        _ = user_abort.cancelled() => None,
                        approved = &mut confirm_future => Some(approved),
                    }
                };
                let Some(approved) = decision else {
                    self.handle_abort("user_abort_during_confirmation").await?;
                    return Ok(ToolOutcome::Aborted);
                };
                if !approved {
                    self.send_overlay(OverlayCommand::Clear);
                    self.metrics.record_confirmation(false);
                    if let Some(writer) = &self.telemetry {
                        if let Some(turn_id) = self.current_turn_id {
                            writer.write_safety_decision(
                                &self.session_id,
                                turn_id,
                                parsed.tool_name(),
                                &format!("L{risk_level}"),
                                "rejected",
                            );
                        }
                    }
                    let refusal = json!({
                        "ok": false,
                        "code": "user_rejected",
                        "message": "User rejected this high-risk operation.",
                    });
                    self.finish_turn_ended_cleanup().await;
                    self.sender
                        .send_function_call_output(
                            FunctionCallOutput {
                                call_id: request.call_id.clone(),
                                output: refusal.to_string(),
                            },
                            false,
                        )
                        .await
                        .map_err(|error| EngineError::Provider(error.to_string()))?;
                    self.transition_to(SessionState::Listening)?;
                    return Ok(ToolOutcome::TurnEnded);
                }
                self.metrics.record_confirmation(true);
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_safety_decision(
                            &self.session_id,
                            turn_id,
                            parsed.tool_name(),
                            &format!("L{risk_level}"),
                            "approved",
                        );
                    }
                }
                *kill_token = self.arm_round()?;
                let localization = if should_localize {
                    let fresh_foreground = self.executor.foreground_window_context().await;
                    match self
                        .localize_call(&parsed, &*kill_token, fresh_foreground.as_ref())
                        .await?
                    {
                        CallLocalizationOutcome::Proceed(localization) => localization,
                        CallLocalizationOutcome::Aborted => return Ok(ToolOutcome::Aborted),
                    }
                } else {
                    CallLocalization::default()
                };
                self.transition_to(SessionState::Acting)?;
                match self
                    .execute_and_report(
                        action_id,
                        request,
                        &parsed,
                        &*kill_token,
                        localization.resolved,
                        localization.failure,
                    )
                    .await?
                {
                    Some(_outcome) => Ok(ToolOutcome::Continue),
                    None => Ok(ToolOutcome::Aborted),
                }
            }
            GateDecision::GuideOnly => {
                let guide = json!({
                    "ok": false,
                    "guide_only": true,
                    "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
                });
                self.transition_to(SessionState::Acting)?;
                self.send_function_output(&request.call_id, guide.to_string(), true)
                    .await?;
                self.transition_to(SessionState::Verifying)?;
                self.transition_to(SessionState::Thinking)?;
                Ok(ToolOutcome::Continue)
            }
        }
    }

    fn current_image_dims(&self) -> (u32, u32) {
        let packed = self.last_sent_image_dims.load(Ordering::Acquire);
        (
            ((packed >> 32) & 0xFFFF_FFFF) as u32,
            (packed & 0xFFFF_FFFF) as u32,
        )
    }

    fn effective_image_dims(&self) -> (u32, u32) {
        let (width, height) = self.current_image_dims();
        if width == 0 || height == 0 {
            let monitor = self.executor.monitor();
            (monitor.width, monitor.height)
        } else {
            (width, height)
        }
    }

    fn note_foreground_process(&mut self, foreground: Option<&(String, String)>) {
        if let Some((_, process)) = foreground {
            if !process.trim().is_empty() {
                self.active_foreground_process = Some(process.clone());
            }
        }
    }

    /// Refresh the active application process while ignoring ClawerDive's own
    /// windows (capsule/overlay/confirmation focus can otherwise pollute the
    /// tracked foreground app and drop the active Playbook).
    fn note_foreground_window(&mut self, window: Option<&WindowInfo>) {
        let Some(window) = window else {
            return;
        };
        if window.pid == std::process::id() {
            return;
        }
        if !window.process_name.trim().is_empty() {
            self.active_foreground_process = Some(window.process_name.clone());
        }
    }

    async fn refresh_active_foreground_process(&mut self) {
        let window = self.executor.foreground_window_info().await;
        self.note_foreground_window(window.as_ref());
    }

    /// Record a tool-argument parse failure for a built-in or MCP tool.
    async fn report_invalid_tool_arguments(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        message: &str,
    ) -> Result<ToolOutcome, EngineError> {
        self.metrics
            .record_tool_exec(&request.name, false, 0, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    &request.name,
                    &request.call_id,
                    false,
                    0,
                    Some("invalid_arguments"),
                    None,
                );
            }
        }
        self.note_tool_outcome_for_thinking(false);
        let output = json!({
            "ok": false,
            "code": "invalid_arguments",
            "message": message,
        });
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    /// Compute the high-risk confirmation highlight rectangle for a built-in
    /// tool call: point-derived boxes when coordinates exist, otherwise the
    /// monitor when a target or foreground context is available.
    fn confirmation_highlight_bounds(
        &self,
        call: &DesktopToolCall,
        foreground: Option<&(String, String)>,
    ) -> Option<MonitorRect> {
        let monitor = self.executor.monitor();
        let point = match call {
            DesktopToolCall::DesktopClick {
                image_xy: Some(point),
                ..
            } => {
                let dims = self.current_image_dims();
                self.executor.resolve_image_point(*point, dims).ok()
            }
            DesktopToolCall::DesktopClick {
                approx_xy: Some(point),
                ..
            } => self.executor.resolve_approx_point(*point).ok(),
            DesktopToolCall::DesktopScroll {
                image_xy: Some(point),
                ..
            } => {
                let dims = self.current_image_dims();
                self.executor.resolve_image_point(*point, dims).ok()
            }
            _ => None,
        };
        if let Some(point) = point {
            let width = 140u32.min(monitor.width.max(1));
            let height = 64u32.min(monitor.height.max(1));
            let half_w = (width / 2) as i32;
            let half_h = (height / 2) as i32;
            return Some(MonitorRect {
                origin_x: point.x.saturating_sub(half_w),
                origin_y: point.y.saturating_sub(half_h),
                width,
                height,
            });
        }
        if foreground.is_some() || call.classification_target().is_some() {
            return Some(monitor);
        }
        None
    }

    fn emit_confirmation_highlight(&self, bounds: MonitorRect) {
        self.send_overlay(OverlayCommand::ShowTargetHighlight {
            bounds,
            is_high_risk: true,
            duration_ms: CONFIRM_HIGHLIGHT_DURATION_MS,
        });
    }

    /// Handle the read-only `discover_mcp_tools` tool: search and activate
    /// MCP tools, refresh the realtime session tool list and report matches.
    async fn handle_discover_mcp_tools(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        parsed: &DesktopToolCall,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let (query, limit) = match parsed {
            DesktopToolCall::DiscoverMcpTools { query, limit } => (query.as_str(), *limit),
            _ => ("", 8),
        };
        // Discovery never touches the desktop; treat it as read-only L0
        // without modifying dive-safety's unknown-tool default.
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    parsed.tool_name(),
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            let guide = json!({
                "ok": false,
                "guide_only": true,
                "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
            });
            self.transition_to(SessionState::Acting)?;
            self.send_function_output(&request.call_id, guide.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            return Ok(ToolOutcome::Continue);
        }
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: parsed.tool_name().to_owned(),
        });

        let empty_output = || {
            json!({
                "ok": true,
                "tools": [],
                "active_count": 0,
                "message": "No external MCP servers configured.",
            })
        };
        let mut session_update: Option<RealtimeSessionConfig> = None;
        let output = match self.mcp_router.clone() {
            None => empty_output(),
            Some(router) => {
                let mut guard = router.lock().await;
                if guard.catalog_tools().is_empty() {
                    empty_output()
                } else {
                    let discovered = guard.discover_tools(query, limit);
                    let active = guard.active_tools();
                    drop(guard);
                    let tools_json: Vec<serde_json::Value> = discovered
                        .iter()
                        .map(|descriptor| {
                            json!({
                                "wire_name": descriptor.wire_name,
                                "server_name": descriptor.server_name,
                                "tool_name": descriptor.tool_name,
                                "description": descriptor.description,
                            })
                        })
                        .collect();
                    let active_count = active.len();
                    let mut updated = self.session_config.clone();
                    updated.tools = core_tool_definitions();
                    updated
                        .tools
                        .extend(mcp_descriptors_to_tool_definitions(&active));
                    if updated.tools != self.session_config.tools {
                        session_update = Some(updated);
                    }
                    let message = if discovered.is_empty() {
                        format!("No MCP tools matched `{query}`.")
                    } else {
                        format!(
                            "Activated {} MCP tool(s) for query `{query}`; call them by wire_name.",
                            discovered.len()
                        )
                    };
                    json!({
                        "ok": true,
                        "tools": tools_json,
                        "active_count": active_count,
                        "message": message,
                    })
                }
            }
        };
        if let Some(updated) = session_update {
            match self.sender.update_session(updated.clone()).await {
                Ok(()) => self.session_config = updated,
                Err(error) => {
                    tracing::warn!(%error, "failed to update realtime session tools after MCP discovery");
                }
            }
        }
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(parsed.tool_name(), true, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    parsed.tool_name(),
                    &request.call_id,
                    true,
                    elapsed,
                    None,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: parsed.tool_name().to_owned(),
            success: true,
            elapsed_ms: elapsed,
        });
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    /// Handle the local read-only `desktop_read_screen_text` tool (Windows
    /// local OCR). Never uploads screen text when a privacy window matches.
    async fn handle_read_screen_text(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        parsed: &DesktopToolCall,
        kill_token: &CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let (query, max_lines) = match parsed {
            DesktopToolCall::DesktopReadScreenText { query, max_lines } => {
                (query.clone(), *max_lines)
            }
            _ => (None, 60),
        };
        let tool_name = parsed.tool_name();
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    tool_name,
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            let guide = json!({
                "ok": false,
                "guide_only": true,
                "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
            });
            self.transition_to(SessionState::Acting)?;
            self.send_function_output(&request.call_id, guide.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            return Ok(ToolOutcome::Continue);
        }
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
        });
        let Some((success, output, error_code)) = self
            .collect_read_screen_text_output(query.as_deref(), max_lines, kill_token)
            .await?
        else {
            return Ok(ToolOutcome::Aborted);
        };
        self.note_tool_outcome_for_thinking(success);
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, success, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    success,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success,
            elapsed_ms: elapsed,
        });
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    async fn collect_read_screen_text_output(
        &mut self,
        query: Option<&str>,
        max_lines: usize,
        kill_token: &CancellationToken,
    ) -> Result<Option<(bool, serde_json::Value, Option<&'static str>)>, EngineError> {
        let foreground = self.executor.foreground_window_context().await;
        self.note_foreground_process(foreground.as_ref());
        let privacy_hit = match (&self.privacy_filter, foreground.as_ref()) {
            (Some(filter), Some((title, process))) => filter.check(title, process).is_some(),
            _ => false,
        };
        let privacy_flag = self
            .capture_signals
            .as_ref()
            .is_some_and(|signals| signals.privacy_paused.load(Ordering::Acquire));
        if privacy_hit || privacy_flag {
            return Ok(Some(privacy_paused_read_output()));
        }
        let Some(ocr) = self.ocr.clone() else {
            return Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "ocr_unavailable",
                    "message": "Windows local OCR is not available.",
                }),
                Some("ocr_unavailable"),
            )));
        };
        let Some(raw) = self
            .high_res_frame
            .as_ref()
            .and_then(|source| source.latest_raw_frame())
        else {
            return Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "no_frame",
                    "message": "No high-resolution screen frame is available for local OCR.",
                }),
                Some("no_frame"),
            )));
        };
        // Re-check privacy after fetching the raw frame to close the
        // normal-window -> privacy-window transition race.
        if self.privacy_blocked_now().await {
            return Ok(Some(privacy_paused_read_output()));
        }
        if !is_tight_bgra_frame(&raw) {
            return Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "no_frame",
                    "message": "No tightly-packed BGRA high-resolution screen frame is available.",
                }),
                Some("no_frame"),
            )));
        }
        let started = Instant::now();
        let outcome = self.recognize_bgra_frame(&ocr, &raw, kill_token).await;
        match outcome {
            OcrRunOutcome::Aborted(reason) => {
                self.handle_abort(reason).await?;
                Ok(None)
            }
            OcrRunOutcome::ProviderError(error) => {
                self.metrics.record_ocr_call(elapsed_ms(started));
                tracing::warn!(%error, "local OCR failed for desktop_read_screen_text");
                Ok(Some((
                    false,
                    json!({
                        "ok": false,
                        "code": "ocr_failed",
                        "message": "Local Windows OCR failed.",
                    }),
                    Some("ocr_failed"),
                )))
            }
            OcrRunOutcome::TaskError(error) => {
                self.metrics.record_ocr_call(elapsed_ms(started));
                tracing::warn!(%error, "local OCR task failed for desktop_read_screen_text");
                Ok(Some((
                    false,
                    json!({
                        "ok": false,
                        "code": "ocr_failed",
                        "message": "Local Windows OCR failed.",
                    }),
                    Some("ocr_failed"),
                )))
            }
            OcrRunOutcome::Page(page) => {
                let elapsed = elapsed_ms(started);
                self.metrics.record_ocr_call(elapsed);
                let primary = filter_ocr_lines(&page, query, max_lines);
                let query_matched = primary.len();
                let (filtered, fallback_all_lines) =
                    if query.is_some() && query_matched < 3 && !page.lines.is_empty() {
                        (filter_ocr_lines(&page, None, max_lines), true)
                    } else {
                        (primary, false)
                    };
                let (mut image_width, mut image_height) = self.current_image_dims();
                if image_width == 0 || image_height == 0 {
                    image_width = raw.width;
                    image_height = raw.height;
                }
                let monitor = self.executor.monitor();
                let lines: Vec<serde_json::Value> = filtered
                    .iter()
                    .map(|line| {
                        let xy = physical_rect_center_to_image_xy(
                            line.bounds,
                            monitor,
                            (image_width, image_height),
                        );
                        json!({
                            "text": line.text,
                            "image_xy": [xy[0], xy[1]],
                        })
                    })
                    .collect();
                let mut output = json!({
                    "ok": true,
                    "language": page.language,
                    "elapsed_ms": ocr_elapsed_ms(&page, elapsed),
                    "image_dims": [image_width, image_height],
                    "total_lines": page.lines.len(),
                    "returned_lines": filtered.len(),
                    "query_matched": query_matched,
                    "fallback_all_lines": fallback_all_lines,
                    "lines": lines,
                });
                if fallback_all_lines {
                    output["hint"] = json!(
                        "字面关键词未直接命中，已自动返回当前屏幕全部清晰文字行与坐标，请结合语义（角色名/简称/相关词）直接识别目标并调用 desktop_click。"
                    );
                }
                Ok(Some((true, output, None)))
            }
        }
    }

    async fn recognize_bgra_frame(
        &self,
        ocr: &Arc<dyn OcrProvider>,
        raw: &Arc<RawFrame>,
        kill_token: &CancellationToken,
    ) -> OcrRunOutcome {
        let monitor = self.executor.monitor();
        let raw_frame = Arc::clone(raw);
        let ocr_provider = Arc::clone(ocr);
        let task = tokio::task::spawn_blocking(move || {
            let image = OcrImageRef {
                width: raw_frame.width,
                height: raw_frame.height,
                origin_x: monitor.origin_x,
                origin_y: monitor.origin_y,
                bgra: &raw_frame.data,
            };
            ocr_provider.recognize_bgra(image)
        });
        let kill = kill_token.clone();
        let user_abort = self.abort_signal.clone();
        tokio::pin!(task);
        tokio::select! {
            biased;
            _ = kill.cancelled() => OcrRunOutcome::Aborted("kill_switch_during_ocr"),
            _ = user_abort.cancelled() => OcrRunOutcome::Aborted("user_abort_during_ocr"),
            joined = &mut task => match joined {
                Ok(Ok(page)) => OcrRunOutcome::Page(page),
                Ok(Err(error)) => OcrRunOutcome::ProviderError(error.to_string()),
                Err(error) => OcrRunOutcome::TaskError(error.to_string()),
            },
        }
    }

    async fn try_local_ocr_l15(
        &mut self,
        target: &str,
        approx_xy: Option<WindowsNormalizedPoint>,
        image_point: Option<PhysicalPoint>,
        trace: &UiaLocalizationTrace,
        kill_token: &CancellationToken,
    ) -> Result<Option<LocalizationPlan>, EngineError> {
        if self.is_privacy_paused() {
            return Ok(None);
        }
        let Some(ocr) = self.ocr.clone() else {
            return Ok(None);
        };
        let Some(raw) = self
            .high_res_frame
            .as_ref()
            .and_then(|source| source.latest_raw_frame())
        else {
            return Ok(None);
        };
        if self.privacy_blocked_now().await {
            tracing::warn!(
                target = %target,
                "skipping L1.5 OCR: privacy window changed after frame fetch"
            );
            return Ok(None);
        }
        if !is_tight_bgra_frame(&raw) {
            return Ok(None);
        }
        let started = Instant::now();
        let outcome = self.recognize_bgra_frame(&ocr, &raw, kill_token).await;
        let elapsed = elapsed_ms(started);
        match outcome {
            OcrRunOutcome::Aborted(reason) => {
                self.handle_abort(reason).await?;
                Ok(Some(LocalizationPlan::Aborted))
            }
            OcrRunOutcome::ProviderError(error) => {
                self.metrics.record_ocr_call(elapsed);
                tracing::warn!(%error, "local OCR failed; falling back to L2 grounding");
                Ok(None)
            }
            OcrRunOutcome::TaskError(error) => {
                self.metrics.record_ocr_call(elapsed);
                tracing::warn!(%error, "local OCR task failed; falling back to L2 grounding");
                Ok(None)
            }
            OcrRunOutcome::Page(page) => {
                self.metrics.record_ocr_call(elapsed);
                let monitor = self.executor.monitor();
                let approx_hint = image_point.or_else(|| {
                    approx_xy.and_then(|point| self.executor.resolve_approx_point(point).ok())
                });
                if let Some(matched) = match_ocr_target(&page, target, approx_hint) {
                    if matched.confidence >= DEFAULT_OCR_CONFIDENCE_THRESHOLD {
                        if let Some(hint) = image_point {
                            let dx = f64::from(matched.point.x) - f64::from(hint.x);
                            let dy = f64::from(matched.point.y) - f64::from(hint.y);
                            let distance = (dx * dx + dy * dy).sqrt();
                            if distance > OCR_L15_MAX_HINT_DISTANCE_PX {
                                tracing::debug!(
                                    target = %target,
                                    distance_px = distance,
                                    "rejecting distant L1.5 OCR match; keeping image_xy hint"
                                );
                                return Ok(None);
                            }
                        }
                        if let Ok(point) = clamp_point_to_monitor(matched.point, monitor) {
                            return Ok(Some(LocalizationPlan::Proceed(Some(ResolvedTarget {
                                point,
                                source: LocalizationSource::OcrL15,
                                uia_trace: Some(trace.clone()),
                            }))));
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    /// Handle an external MCP tool call routed through the shared router with
    /// the standard safety gate, confirmation flow, abort handling, metrics
    /// and JSONL telemetry.
    async fn handle_mcp_tool_call(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        kill_token: &mut CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let arguments = match parse_mcp_arguments(&request.arguments_json) {
            Ok(arguments) => arguments,
            Err(message) => {
                return self
                    .report_invalid_tool_arguments(action_id, request, &message)
                    .await;
            }
        };
        let foreground = self.executor.foreground_window_context().await;
        let action_context = ActionContext {
            window_title: foreground.as_ref().map(|(title, _)| title.as_str()),
            process_name: foreground.as_ref().map(|(_, process)| process.as_str()),
            press_enter: false,
        };
        let risk = classify_tool_action_with_context(
            &request.name,
            Some(request.arguments_json.as_str()),
            &action_context,
        );
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        let risk_level = Self::risk_label(risk);
        self.metrics.record_safety_risk(risk_level);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    &request.name,
                    &format!("L{risk_level}"),
                    decision_label(decision),
                );
            }
        }
        match decision {
            GateDecision::GuideOnly => {
                let guide = json!({
                    "ok": false,
                    "guide_only": true,
                    "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
                });
                self.transition_to(SessionState::Acting)?;
                self.send_function_output(&request.call_id, guide.to_string(), true)
                    .await?;
                self.transition_to(SessionState::Verifying)?;
                self.transition_to(SessionState::Thinking)?;
                return Ok(ToolOutcome::Continue);
            }
            GateDecision::RequireConfirmation => {
                self.transition_to(SessionState::Confirming)?;
                if let Some(switch) = self.kill_switch.as_ref() {
                    switch.disarm();
                }
                let arguments_preview: String = request.arguments_json.chars().take(200).collect();
                let summary = format!("mcp tool `{}` arguments={arguments_preview}", request.name);
                self.event_bus.publish(RuntimeEvent::ConfirmationRequested {
                    action_id,
                    tool_name: request.name.clone(),
                    summary: summary.clone(),
                });
                let summary_preview = format_sensitive_text(
                    &summary,
                    self.include_sensitive_content,
                    160,
                    &self.redactor,
                );
                tracing::info!(
                    tool = %request.name,
                    summary = %summary_preview,
                    "high-risk confirmation requested"
                );
                if foreground.is_some() {
                    self.emit_confirmation_highlight(self.executor.monitor());
                }
                let confirmation = Arc::clone(&self.confirmation);
                let tool_name = request.name.clone();
                let confirm_future = confirmation.confirm(&tool_name, &summary);
                tokio::pin!(confirm_future);
                let confirmed = {
                    let user_abort = self.abort_signal.clone();
                    tokio::select! {
                        biased;
                        _ = user_abort.cancelled() => None,
                        approved = &mut confirm_future => Some(approved),
                    }
                };
                let Some(approved) = confirmed else {
                    self.handle_abort("user_abort_during_confirmation").await?;
                    return Ok(ToolOutcome::Aborted);
                };
                if !approved {
                    self.send_overlay(OverlayCommand::Clear);
                    self.metrics.record_confirmation(false);
                    if let Some(writer) = &self.telemetry {
                        if let Some(turn_id) = self.current_turn_id {
                            writer.write_safety_decision(
                                &self.session_id,
                                turn_id,
                                &request.name,
                                &format!("L{risk_level}"),
                                "rejected",
                            );
                        }
                    }
                    let refusal = json!({
                        "ok": false,
                        "code": "user_rejected",
                        "message": "User rejected this high-risk operation.",
                    });
                    self.finish_turn_ended_cleanup().await;
                    self.sender
                        .send_function_call_output(
                            FunctionCallOutput {
                                call_id: request.call_id.clone(),
                                output: refusal.to_string(),
                            },
                            false,
                        )
                        .await
                        .map_err(|error| EngineError::Provider(error.to_string()))?;
                    self.transition_to(SessionState::Listening)?;
                    return Ok(ToolOutcome::TurnEnded);
                }
                self.metrics.record_confirmation(true);
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_safety_decision(
                            &self.session_id,
                            turn_id,
                            &request.name,
                            &format!("L{risk_level}"),
                            "approved",
                        );
                    }
                }
                *kill_token = self.arm_round()?;
            }
            GateDecision::Allow => {}
        }

        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: request.name.clone(),
        });
        self.transition_to(SessionState::Acting)?;
        let started = Instant::now();
        let router = self.mcp_router.clone();
        let tool_name = request.name.clone();
        let kill = kill_token.clone();
        let user_abort = self.abort_signal.clone();
        let execution = async move {
            let Some(router) = router else {
                return Err(McpError::ServerNotFound(
                    "no MCP router is configured".to_owned(),
                ));
            };
            let guard = router.lock().await;
            guard.call_tool(&tool_name, arguments).await
        };
        tokio::pin!(execution);
        let result = tokio::select! {
            biased;
            _ = kill.cancelled() => None,
            _ = user_abort.cancelled() => None,
            result = &mut execution => Some(result),
        };
        let elapsed = elapsed_ms(started);
        let Some(result) = result else {
            self.handle_abort("kill_switch_during_mcp_tool").await?;
            return Ok(ToolOutcome::Aborted);
        };
        let (output, success, error_code) = match result {
            Ok(call_result) => {
                let ok = !call_result.is_error;
                let summary = call_result.text_summary();
                let output = json!({
                    "ok": ok,
                    "tool": request.name,
                    "is_error": call_result.is_error,
                    "summary": summary,
                    "content": call_result.content,
                    "structured_content": call_result.structured_content,
                });
                let error_code = if call_result.is_error {
                    Some("mcp_tool_error")
                } else {
                    None
                };
                (output, ok, error_code)
            }
            Err(error) => {
                let code = mcp_error_code(&error);
                let output = json!({
                    "ok": false,
                    "tool": request.name,
                    "code": code,
                    "message": error.to_string(),
                });
                (output, false, Some(code))
            }
        };
        self.note_tool_outcome_for_thinking(success);
        self.metrics
            .record_tool_exec(&request.name, success, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    &request.name,
                    &request.call_id,
                    success,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: request.name.clone(),
            success,
            elapsed_ms: elapsed,
        });
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    async fn localize_call(
        &mut self,
        call: &DesktopToolCall,
        kill_token: &CancellationToken,
        foreground: Option<&(String, String)>,
    ) -> Result<CallLocalizationOutcome, EngineError> {
        let (target, approx_xy, image_xy) = match call {
            DesktopToolCall::DesktopClick {
                target,
                approx_xy,
                image_xy,
                ..
            } => (target.as_deref(), *approx_xy, *image_xy),
            DesktopToolCall::DesktopType {
                target: Some(target),
                ..
            } => (Some(target.as_str()), None, None),
            DesktopToolCall::DesktopScroll {
                target, image_xy, ..
            } => (target.as_deref(), None, *image_xy),
            _ => (None, None, None),
        };
        let image_dims = self.current_image_dims();
        let image_point =
            image_xy.and_then(|point| self.executor.resolve_image_point(point, image_dims).ok());
        let Some(target) = target.map(str::trim).filter(|value| !value.is_empty()) else {
            if let Some(point) = image_point {
                return Ok(CallLocalizationOutcome::Proceed(CallLocalization {
                    resolved: Some(ResolvedTarget {
                        point,
                        source: LocalizationSource::ApproxXyFallback,
                        uia_trace: None,
                    }),
                    failure: None,
                }));
            }
            return Ok(CallLocalizationOutcome::Proceed(CallLocalization::default()));
        };
        let target = target.to_owned();
        let spatial_hint = image_xy
            .map(|point| image_xy_to_normalized(point, image_dims))
            .or(approx_xy);
        match self.executor.localize_with_uia(&target, spatial_hint).await {
            LocalizationAttempt::Resolved(resolved) => {
                Ok(CallLocalizationOutcome::Proceed(CallLocalization {
                    resolved: Some(resolved),
                    failure: None,
                }))
            }
            LocalizationAttempt::NeedsGrounding(trace) => {
                match self
                    .resolve_after_uia_needs_grounding(
                        &target,
                        approx_xy,
                        image_point,
                        &trace,
                        kill_token,
                        foreground,
                    )
                    .await?
                {
                    LocalizationPlan::Proceed(found) => {
                        Ok(CallLocalizationOutcome::Proceed(CallLocalization {
                            resolved: found,
                            failure: None,
                        }))
                    }
                    LocalizationPlan::Failed {
                        code,
                        message,
                        uia_trace,
                    } => Ok(CallLocalizationOutcome::Proceed(CallLocalization {
                        resolved: None,
                        failure: Some(LocalizationFailure {
                            code,
                            message,
                            uia_trace,
                        }),
                    })),
                    LocalizationPlan::Aborted => Ok(CallLocalizationOutcome::Aborted),
                }
            }
            LocalizationAttempt::Failed {
                code,
                message,
                uia_trace,
            } => Ok(CallLocalizationOutcome::Proceed(CallLocalization {
                resolved: None,
                failure: Some(LocalizationFailure {
                    code,
                    message,
                    uia_trace,
                }),
            })),
        }
    }

    fn approx_resolved(
        &self,
        approx_xy: WindowsNormalizedPoint,
        trace: &UiaLocalizationTrace,
    ) -> Option<ResolvedTarget> {
        self.executor
            .resolve_approx_point(approx_xy)
            .ok()
            .map(|point| ResolvedTarget {
                point,
                source: LocalizationSource::ApproxXyFallback,
                uia_trace: Some(trace.clone()),
            })
    }

    fn fallback_after_grounding(
        &self,
        target: &str,
        approx_xy: Option<WindowsNormalizedPoint>,
        image_point: Option<PhysicalPoint>,
        trace: &UiaLocalizationTrace,
    ) -> LocalizationPlan {
        if let Some(point) = image_point {
            return LocalizationPlan::Proceed(Some(ResolvedTarget {
                point,
                source: LocalizationSource::ApproxXyFallback,
                uia_trace: Some(trace.clone()),
            }));
        }
        if let Some(approx) = approx_xy {
            if let Some(resolved) = self.approx_resolved(approx, trace) {
                return LocalizationPlan::Proceed(Some(resolved));
            }
        }
        LocalizationPlan::Failed {
            code: "target_not_found".to_owned(),
            message: format!("target `{target}` was not found by UIA or visual grounding"),
            uia_trace: Some(trace.clone()),
        }
    }

    async fn encode_grounding_image(&self) -> Option<(Vec<u8>, u32, u32)> {
        if let Some(source) = self.high_res_frame.clone() {
            let options = EncodeOptions {
                max_width: self.grounding_max_width.max(1),
                jpeg_quality: self.jpeg_quality.clamp(1, 100),
            };
            let joined = tokio::task::spawn_blocking(move || source.encode_latest(options)).await;
            match joined {
                Ok(Ok(Some(encoded))) => {
                    return Some((
                        encoded.frame.data,
                        encoded.target_width,
                        encoded.target_height,
                    ));
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "high-res grounding encode failed; falling back to stream frame");
                }
                Err(error) => {
                    tracing::warn!(%error, "high-res grounding encode task failed; falling back to stream frame");
                }
            }
        }
        if let Some(cache) = &self.latest_stream_fallback {
            if let Ok(guard) = cache.lock() {
                if let Some((data, width, height)) = guard.as_ref() {
                    return Some((data.clone(), *width, *height));
                }
            }
        }
        None
    }

    async fn resolve_after_uia_needs_grounding(
        &mut self,
        target: &str,
        approx_xy: Option<WindowsNormalizedPoint>,
        image_point: Option<PhysicalPoint>,
        trace: &UiaLocalizationTrace,
        kill_token: &CancellationToken,
        foreground: Option<&(String, String)>,
    ) -> Result<LocalizationPlan, EngineError> {
        if let (Some(filter), Some((title, process))) = (&self.privacy_filter, foreground) {
            if let Some(matched) = filter.check(title, process) {
                tracing::warn!(
                    target = %target,
                    pattern = %matched.pattern,
                    "skipping L1.5 OCR and L2 grounding: foreground window matches privacy filter"
                );
                return Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace));
            }
        }
        if self
            .capture_signals
            .as_ref()
            .is_some_and(|signals| signals.privacy_paused.load(Ordering::Acquire))
        {
            tracing::warn!(
                target = %target,
                "skipping L1.5 OCR and L2 grounding: privacy pause flag is set"
            );
            return Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace));
        }
        if let Some(plan) = self
            .try_local_ocr_l15(target, approx_xy, image_point, trace, kill_token)
            .await?
        {
            return Ok(plan);
        }
        let Some(grounding) = self.grounding.clone() else {
            tracing::debug!(target = %target, "no grounding provider configured; using fallback");
            return Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace));
        };
        if image_point.is_some()
            && !self.realtime_model_name.trim().is_empty()
            && grounding
                .model_name()
                .trim()
                .eq_ignore_ascii_case(self.realtime_model_name.trim())
        {
            tracing::debug!(
                target = %target,
                model = %grounding.model_name(),
                "skipping redundant same-model L2 grounding because image_xy was already provided"
            );
            return Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace));
        }
        if self.state.state() != SessionState::Acting {
            self.transition_to(SessionState::Grounding)?;
        }
        if let Some(signals) = &self.capture_signals {
            signals.force_high_res.store(true, Ordering::Release);
        }
        let Some((image_jpeg, image_width, image_height)) = self.encode_grounding_image().await
        else {
            tracing::warn!(target = %target, "L2 grounding skipped: no screenshot available");
            return Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace));
        };
        let window_context = foreground.map(|(title, process)| format!("{title} ({process})"));
        let request = GroundingRequest {
            image_jpeg,
            image_width,
            image_height,
            target_description: target.to_owned(),
            window_context,
        };
        self.metrics.record_llm_request();
        let started = Instant::now();
        let result = {
            let grounding_future = grounding.ground(&request);
            tokio::pin!(grounding_future);
            let kill = kill_token.clone();
            let user_abort = self.abort_signal.clone();
            tokio::select! {
                biased;
                _ = kill.cancelled() => {
                    self.handle_abort("kill_switch_during_grounding").await?;
                    return Ok(LocalizationPlan::Aborted);
                }
                _ = user_abort.cancelled() => {
                    self.handle_abort("user_abort_during_grounding").await?;
                    return Ok(LocalizationPlan::Aborted);
                }
                result = &mut grounding_future => result,
            }
        };
        let elapsed = elapsed_ms(started);
        match result {
            Ok(grounded) => {
                let (prompt_tokens, completion_tokens, total_tokens, cached_tokens) =
                    match &grounded.usage {
                        Some(usage) => (
                            usage.prompt_tokens,
                            usage.completion_tokens,
                            usage.total_tokens,
                            usage.cached_tokens,
                        ),
                        None => (None, None, None, None),
                    };
                self.metrics.record_llm_complete(
                    elapsed,
                    None,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    cached_tokens,
                    0,
                    0,
                );
                if let Some(total) = total_tokens {
                    self.turn_total_tokens = self.turn_total_tokens.saturating_add(total);
                    self.turn_last_total_tokens = Some(total);
                }
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_llm_call(
                            &self.session_id,
                            turn_id,
                            None,
                            grounding.model_name(),
                            elapsed,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            total_tokens,
                            cached_tokens,
                            None,
                        );
                    }
                }
                let normalized = WindowsNormalizedPoint {
                    x: grounded.point.x,
                    y: grounded.point.y,
                };
                let monitor = self.executor.monitor();
                if let Ok(physical) =
                    normalized_to_physical(normalized, monitor, grounded.coord_scale)
                {
                    if let Ok(point) = clamp_point_to_monitor(physical, monitor) {
                        return Ok(LocalizationPlan::Proceed(Some(ResolvedTarget {
                            point,
                            source: LocalizationSource::GroundingL2,
                            uia_trace: Some(trace.clone()),
                        })));
                    }
                }
                tracing::warn!(
                    target = %target,
                    "L2 grounding returned invalid coordinates; falling back"
                );
                Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace))
            }
            Err(error) => {
                self.metrics.record_llm_error("grounding_error");
                self.metrics
                    .record_llm_complete(elapsed, None, None, None, None, None, 0, 0);
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_llm_call(
                            &self.session_id,
                            turn_id,
                            None,
                            grounding.model_name(),
                            elapsed,
                            None,
                            None,
                            None,
                            None,
                            None,
                            Some("grounding_error"),
                        );
                    }
                }
                tracing::warn!(
                    target = %target,
                    error = %error,
                    "L2 grounding failed; falling back to approx_xy"
                );
                Ok(self.fallback_after_grounding(target, approx_xy, image_point, trace))
            }
        }
    }

    fn stamp_action_seq(&mut self) -> u64 {
        if let Some(signals) = &self.capture_signals {
            self.next_action_seq = self.next_action_seq.saturating_add(1).max(1);
            let seq = self.next_action_seq;
            signals
                .action_epoch_ms
                .store(now_epoch_ms(), Ordering::Release);
            signals.action_seq.store(seq, Ordering::Release);
            seq
        } else {
            0
        }
    }

    async fn finish_batch_frame_verification(
        &mut self,
        action_seq: u64,
        kill_token: &CancellationToken,
    ) -> Result<bool, EngineError> {
        let action_finished_ms = now_epoch_ms();
        self.transition_to(SessionState::Verifying)?;
        if self.frame_refresh.is_some() {
            if self.capture_signals.is_some() {
                let timeout = if self.verify_delay_ms > 0 {
                    self.verify_delay_ms.max(250).saturating_add(120)
                } else {
                    0
                };
                let first = self
                    .request_frame_refresh(
                        false,
                        timeout,
                        action_seq,
                        action_finished_ms,
                        80,
                        220,
                        kill_token,
                    )
                    .await?;
                if first == RefreshOutcome::Aborted {
                    return Ok(false);
                }
                if first == RefreshOutcome::NeedsFallback {
                    let fallback = self
                        .request_frame_refresh(
                            true,
                            200,
                            action_seq,
                            action_finished_ms,
                            0,
                            0,
                            kill_token,
                        )
                        .await?;
                    if fallback == RefreshOutcome::Aborted {
                        return Ok(false);
                    }
                }
            } else {
                let first_timeout = if self.verify_delay_ms > 0 {
                    self.verify_delay_ms.saturating_add(120)
                } else {
                    0
                };
                let first = self
                    .request_frame_refresh(false, first_timeout, 0, 0, 0, 0, kill_token)
                    .await?;
                if first == RefreshOutcome::Aborted {
                    return Ok(false);
                }
                if matches!(
                    first,
                    RefreshOutcome::TimedOut | RefreshOutcome::NeedsFallback
                ) {
                    let fallback = self
                        .request_frame_refresh(true, 200, 0, 0, 0, 0, kill_token)
                        .await?;
                    if fallback == RefreshOutcome::Aborted {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn ensure_batch_state(&mut self, target: SessionState) -> Result<(), EngineError> {
        let current = self.state.state();
        if current == target {
            return Ok(());
        }
        if current == SessionState::Acting
            && matches!(target, SessionState::Confirming | SessionState::Grounding)
        {
            // Acting cannot legally jump directly to Confirming/Grounding;
            // cycle through a no-capture routing path without touching frames.
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            self.transition_to(SessionState::ToolRouting)?;
        }
        self.transition_to(target)?;
        Ok(())
    }

    fn batch_foreground_brief(window: Option<&WindowInfo>) -> serde_json::Value {
        match window {
            Some(window) => json!({
                "hwnd": window.hwnd,
                "title": window.title,
                "process_name": window.process_name,
            }),
            None => serde_json::Value::Null,
        }
    }

    fn inspect_control_to_json(
        &self,
        control: &dive_windows::UiaControlSnapshot,
        image_dims: (u32, u32),
    ) -> serde_json::Value {
        let monitor = self.executor.monitor();
        let xy = physical_rect_center_to_image_xy(control.bounds, monitor, image_dims);
        json!({
            "name": control.name,
            "control_type": control.control_type,
            "automation_id": control.automation_id,
            "enabled": control.is_enabled,
            "image_xy": [xy[0], xy[1]],
            "bounds": {
                "origin_x": control.bounds.origin_x,
                "origin_y": control.bounds.origin_y,
                "width": control.bounds.width,
                "height": control.bounds.height,
            },
        })
    }

    fn focused_control_to_json(
        &self,
        control: Option<&dive_windows::UiaControlSnapshot>,
        image_dims: (u32, u32),
    ) -> serde_json::Value {
        match control {
            Some(control) => {
                let monitor = self.executor.monitor();
                let xy = physical_rect_center_to_image_xy(control.bounds, monitor, image_dims);
                json!({
                    "name": control.name,
                    "control_type": control.control_type,
                    "automation_id": control.automation_id,
                    "enabled": control.is_enabled,
                    "image_xy": [xy[0], xy[1]],
                })
            }
            None => serde_json::Value::Null,
        }
    }

    async fn collect_inspect_ui_output(
        &mut self,
        parsed: &DesktopToolCall,
    ) -> Result<Option<(bool, serde_json::Value, Option<&'static str>)>, EngineError> {
        let (limit, query, region_image_xy, include_popups, include_focused) = match parsed {
            DesktopToolCall::DesktopInspectUi {
                limit,
                query,
                region_image_xy,
                include_popups,
                include_focused,
            } => (
                *limit,
                query.clone(),
                *region_image_xy,
                *include_popups,
                *include_focused,
            ),
            _ => {
                return Ok(Some((
                    false,
                    json!({
                        "ok": false,
                        "code": "invalid_arguments",
                        "message": "expected desktop_inspect_ui call",
                    }),
                    Some("invalid_arguments"),
                )));
            }
        };
        if self.privacy_blocked_now().await {
            return Ok(Some(privacy_paused_tool_output()));
        }
        let monitor = self.executor.monitor();
        let image_dims = self.effective_image_dims();
        let region = match region_image_xy {
            Some(region) => match image_region_to_physical_rect(region, image_dims, monitor) {
                Some(rect) => Some(rect),
                None => {
                    return Ok(Some((
                        false,
                        json!({
                            "ok": false,
                            "code": "invalid_coordinates",
                            "message": "`region_image_xy` could not be mapped to a non-empty physical region",
                        }),
                        Some("invalid_coordinates"),
                    )));
                }
            },
            None => None,
        };
        let options = UiaQueryOptions {
            limit,
            region,
            query,
            include_same_process_popups: include_popups,
            include_focused,
        };
        let result = self.executor.inspect_ui_with_options(options).await;
        // Re-check privacy after the query so a normal -> privacy switch never
        // leaks control text.
        if self.privacy_blocked_now().await {
            return Ok(Some(privacy_paused_tool_output()));
        }
        let foreground = self.executor.foreground_window_context().await;
        self.note_foreground_process(foreground.as_ref());
        match result {
            Ok(UiaInspectResult {
                tree,
                focused,
                popup_window_count,
            }) => {
                let foreground_json = match foreground {
                    Some((title, process)) => json!({
                        "title": title,
                        "process_name": process,
                    }),
                    None => json!({"title": "", "process_name": ""}),
                };
                let controls: Vec<serde_json::Value> = tree
                    .controls
                    .iter()
                    .map(|control| self.inspect_control_to_json(control, image_dims))
                    .collect();
                let output = json!({
                    "ok": true,
                    "controls": controls,
                    "focused": self.focused_control_to_json(focused.as_ref(), image_dims),
                    "popup_window_count": popup_window_count,
                    "foreground_window": foreground_json,
                    "truncated": tree.truncated,
                    "timed_out": tree.timed_out,
                    "elapsed_ms": tree.elapsed_ms,
                });
                Ok(Some((true, output, None)))
            }
            Err(WindowsError::ElevationRequired) => Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "elevation_required",
                    "message": "target window runs at a higher integrity level (UIPI); cannot inspect it",
                }),
                Some("elevation_required"),
            ))),
            Err(error) => Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "uia_failed",
                    "message": error.to_string(),
                }),
                Some("uia_failed"),
            ))),
        }
    }

    async fn handle_inspect_ui_with_options(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        parsed: &DesktopToolCall,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let tool_name = parsed.tool_name();
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    tool_name,
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            let guide = json!({
                "ok": false,
                "guide_only": true,
                "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
            });
            self.transition_to(SessionState::Acting)?;
            self.send_function_output(&request.call_id, guide.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            return Ok(ToolOutcome::Continue);
        }
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
        });
        let Some((success, output, error_code)) = self.collect_inspect_ui_output(parsed).await?
        else {
            return Ok(ToolOutcome::Aborted);
        };
        self.note_tool_outcome_for_thinking(success);
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, success, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    success,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success,
            elapsed_ms: elapsed,
        });
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    async fn collect_zoom_region_output(
        &mut self,
        parsed: &DesktopToolCall,
        kill_token: &CancellationToken,
    ) -> Result<
        Option<(
            bool,
            serde_json::Value,
            Option<&'static str>,
            Option<ExtraImage>,
        )>,
        EngineError,
    > {
        let (region_image_xy, annotate_som, query, max_marks) = match parsed {
            DesktopToolCall::DesktopZoomRegion {
                region_image_xy,
                annotate_som,
                query,
                max_marks,
            } => (*region_image_xy, *annotate_som, query.clone(), *max_marks),
            _ => {
                return Ok(Some((
                    false,
                    json!({
                        "ok": false,
                        "code": "invalid_arguments",
                        "message": "expected desktop_zoom_region call",
                    }),
                    Some("invalid_arguments"),
                    None,
                )));
            }
        };
        if self.privacy_blocked_now().await {
            let (_, output, code) = privacy_paused_tool_output();
            return Ok(Some((false, output, code, None)));
        }
        let monitor = self.executor.monitor();
        let image_dims = self.effective_image_dims();
        let Some(physical_region) =
            image_region_to_physical_rect(region_image_xy, image_dims, monitor)
        else {
            return Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "invalid_coordinates",
                    "message": "`region_image_xy` could not be mapped to a non-empty physical region",
                }),
                Some("invalid_coordinates"),
                None,
            )));
        };
        let Some(raw) = self
            .high_res_frame
            .as_ref()
            .and_then(|source| source.latest_raw_frame())
        else {
            return Ok(Some((
                false,
                json!({
                    "ok": false,
                    "code": "no_frame",
                    "message": "No high-resolution screen frame is available for region zoom.",
                }),
                Some("no_frame"),
                None,
            )));
        };
        if self.privacy_blocked_now().await {
            let (_, output, code) = privacy_paused_tool_output();
            return Ok(Some((false, output, code, None)));
        }
        let mut som_marks: Vec<SomMark> = Vec::new();
        let mut mark_table: Vec<serde_json::Value> = Vec::new();
        let mut focused_json = serde_json::Value::Null;
        if annotate_som {
            let options = UiaQueryOptions {
                limit: max_marks,
                region: Some(physical_region),
                query: query.clone(),
                include_same_process_popups: true,
                include_focused: true,
            };
            if let Ok(result) = self.executor.inspect_ui_with_options(options).await {
                if self.privacy_blocked_now().await {
                    let (_, output, code) = privacy_paused_tool_output();
                    return Ok(Some((false, output, code, None)));
                }
                for (index, control) in result.tree.controls.iter().take(max_marks).enumerate() {
                    let id = index + 1;
                    let bounds = MonitorBounds {
                        origin_x: control.bounds.origin_x,
                        origin_y: control.bounds.origin_y,
                        width: control.bounds.width,
                        height: control.bounds.height,
                    };
                    som_marks.push(SomMark { id, bounds });
                    let xy = physical_rect_center_to_image_xy(control.bounds, monitor, image_dims);
                    mark_table.push(json!({
                        "id": id,
                        "name": control.name,
                        "control_type": control.control_type,
                        "image_xy": [xy[0], xy[1]],
                    }));
                }
                focused_json = self.focused_control_to_json(result.focused.as_ref(), image_dims);
            }
        }
        let monitor_bounds = MonitorBounds {
            origin_x: monitor.origin_x,
            origin_y: monitor.origin_y,
            width: monitor.width,
            height: monitor.height,
        };
        let requested_bounds = MonitorBounds {
            origin_x: physical_region.origin_x,
            origin_y: physical_region.origin_y,
            width: physical_region.width,
            height: physical_region.height,
        };
        let raw_for_task = Arc::clone(&raw);
        let marks_for_task = som_marks.clone();
        let task = tokio::task::spawn_blocking(move || {
            crop_and_annotate_region(
                &raw_for_task,
                monitor_bounds,
                requested_bounds,
                &marks_for_task,
                ZoomEncodeOptions::default(),
            )
        });
        tokio::pin!(task);
        let joined = tokio::select! {
            biased;
            _ = kill_token.cancelled() => {
                self.handle_abort("kill_switch_during_zoom").await?;
                return Ok(None);
            }
            _ = self.abort_signal.cancelled() => {
                self.handle_abort("user_abort_during_zoom").await?;
                return Ok(None);
            }
            result = &mut task => result,
        };
        let zoomed = match joined {
            Ok(Ok(zoomed)) => zoomed,
            Ok(Err(error)) => {
                return Ok(Some((
                    false,
                    json!({
                        "ok": false,
                        "code": "zoom_failed",
                        "message": error.to_string(),
                    }),
                    Some("zoom_failed"),
                    None,
                )));
            }
            Err(error) => {
                return Ok(Some((
                    false,
                    json!({
                        "ok": false,
                        "code": "zoom_failed",
                        "message": format!("zoom encode task failed: {error}"),
                    }),
                    Some("zoom_failed"),
                    None,
                )));
            }
        };
        if self.privacy_blocked_now().await {
            let (_, output, code) = privacy_paused_tool_output();
            return Ok(Some((false, output, code, None)));
        }
        let x1 = region_image_xy[0].round() as i64;
        let y1 = region_image_xy[1].round() as i64;
        let x2 = region_image_xy[2].round() as i64;
        let y2 = region_image_xy[3].round() as i64;
        let extra_image = ExtraImage {
            caption: format!(
                "局部高清放大图（区域 [{x1},{y1},{x2},{y2}]，含 {} 个编号标框）",
                zoomed.rendered_marks
            ),
            jpeg_bytes: zoomed.jpeg_bytes.clone(),
        };
        let output = json!({
            "ok": true,
            "crop_image_xy": [x1, y1, x2, y2],
            "output_dims": [zoomed.output_width, zoomed.output_height],
            "rendered_marks": zoomed.rendered_marks,
            "focused": focused_json,
            "marks": mark_table,
            "hint": "可参考 [1][2]... 编号标框，使用 marks 中每个编号对应的全屏截图 image_xy 直接调用 desktop_click 精确点击。",
        });
        Ok(Some((true, output, None, Some(extra_image))))
    }

    async fn handle_zoom_region(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        parsed: &DesktopToolCall,
        kill_token: &CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let tool_name = parsed.tool_name();
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    tool_name,
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            let guide = json!({
                "ok": false,
                "guide_only": true,
                "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
            });
            self.transition_to(SessionState::Acting)?;
            self.send_function_output(&request.call_id, guide.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            return Ok(ToolOutcome::Continue);
        }
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
        });
        let Some((success, output, error_code, extra_image)) =
            self.collect_zoom_region_output(parsed, kill_token).await?
        else {
            return Ok(ToolOutcome::Aborted);
        };
        if let Some(extra_image) = extra_image {
            self.pending_extra_images.push(extra_image);
        }
        self.note_tool_outcome_for_thinking(success);
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, success, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    success,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success,
            elapsed_ms: elapsed,
        });
        let foreground = self.executor.foreground_window_context().await;
        self.note_foreground_process(foreground.as_ref());
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    async fn encode_screen_jpeg_for_subagent(&self) -> Option<Vec<u8>> {
        if self.privacy_blocked_now().await {
            return None;
        }
        let mut frame = None;
        if let Some(source) = self.high_res_frame.clone() {
            let options = EncodeOptions {
                max_width: self.stream_max_width.max(1),
                jpeg_quality: self.jpeg_quality.clamp(1, 100),
            };
            let joined = tokio::task::spawn_blocking(move || source.encode_latest(options)).await;
            if let Ok(Ok(Some(encoded))) = joined {
                if !encoded.frame.data.is_empty() {
                    frame = Some(encoded.frame.data);
                }
            }
        }
        if frame.is_none() {
            if let Some(cache) = &self.latest_stream_fallback {
                if let Ok(guard) = cache.lock() {
                    if let Some((data, _, _)) = guard.as_ref() {
                        if !data.is_empty() {
                            frame = Some(data.clone());
                        }
                    }
                }
            }
        }
        if self.privacy_blocked_now().await {
            // Privacy window may have become foreground while encoding; drop
            // the encoded frame and never send/return it.
            return None;
        }
        frame
    }

    async fn refresh_subagent_screen_jpeg(
        &mut self,
        action_seq: u64,
        kill_token: &CancellationToken,
    ) -> Option<Vec<u8>> {
        if kill_token.is_cancelled() || self.abort_signal.is_cancelled() {
            return None;
        }
        if let Some(signals) = &self.capture_signals {
            if action_seq > 0 {
                let deadline = Instant::now() + Duration::from_millis(300);
                while Instant::now() < deadline {
                    let effect_seq = signals.last_effect_action_seq.load(Ordering::Acquire);
                    if effect_seq >= action_seq {
                        let last_ms = signals.last_effect_ms.load(Ordering::Acquire);
                        if last_ms == 0 || now_epoch_ms() >= last_ms.saturating_add(60) {
                            break;
                        }
                    }
                    tokio::select! {
                        biased;
                        _ = kill_token.cancelled() => return None,
                        _ = self.abort_signal.cancelled() => return None,
                        _ = tokio::time::sleep(Duration::from_millis(15)) => {}
                    }
                }
            }
        }
        self.encode_screen_jpeg_for_subagent().await
    }

    async fn confirm_subagent_tool(
        &mut self,
        action_id: dive_core::ActionId,
        parsed: &DesktopToolCall,
        foreground: Option<&(String, String)>,
        risk_level: u8,
        kill_token: &mut CancellationToken,
    ) -> Result<SubagentConfirmOutcome, EngineError> {
        self.ensure_batch_state(SessionState::Confirming)?;
        if let Some(switch) = self.kill_switch.as_ref() {
            switch.disarm();
        }
        if let Some(bounds) = self.confirmation_highlight_bounds(parsed, foreground) {
            self.emit_confirmation_highlight(bounds);
        }
        let summary = parsed.summary();
        self.event_bus.publish(RuntimeEvent::ConfirmationRequested {
            action_id,
            tool_name: parsed.tool_name().to_owned(),
            summary: summary.clone(),
        });
        let summary_preview = format_sensitive_text(
            &summary,
            self.include_sensitive_content,
            160,
            &self.redactor,
        );
        tracing::info!(
            tool = parsed.tool_name(),
            summary = %summary_preview,
            "subagent high-risk confirmation requested"
        );
        let confirmation = Arc::clone(&self.confirmation);
        let tool_name = parsed.tool_name().to_owned();
        let confirm_future = confirmation.confirm(&tool_name, &summary);
        tokio::pin!(confirm_future);
        let approved = {
            let user_abort = self.abort_signal.clone();
            tokio::select! {
                biased;
                _ = user_abort.cancelled() => None,
                approved = &mut confirm_future => Some(approved),
            }
        };
        let Some(approved) = approved else {
            self.handle_abort("user_abort_during_confirmation").await?;
            return Ok(SubagentConfirmOutcome::Aborted);
        };
        if !approved {
            self.send_overlay(OverlayCommand::Clear);
            self.metrics.record_confirmation(false);
            if let Some(writer) = &self.telemetry {
                if let Some(turn_id) = self.current_turn_id {
                    writer.write_safety_decision(
                        &self.session_id,
                        turn_id,
                        parsed.tool_name(),
                        &format!("L{risk_level}"),
                        "rejected",
                    );
                }
            }
            return Ok(SubagentConfirmOutcome::Rejected);
        }
        self.metrics.record_confirmation(true);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    parsed.tool_name(),
                    &format!("L{risk_level}"),
                    "approved",
                );
            }
        }
        *kill_token = self.arm_round()?;
        Ok(SubagentConfirmOutcome::Approved)
    }

    fn subagent_executed_label(parsed: &DesktopToolCall) -> String {
        match parsed {
            DesktopToolCall::DesktopClick { target, .. } => match target.as_deref() {
                Some(target) => format!("desktop_click({target})"),
                None => "desktop_click(...)".to_owned(),
            },
            DesktopToolCall::DesktopType { target, .. } => match target.as_deref() {
                Some(target) => format!("desktop_type({target})"),
                None => "desktop_type".to_owned(),
            },
            other => other.tool_name().to_owned(),
        }
    }

    fn focused_control_from_value(value: &serde_json::Value) -> Option<serde_json::Value> {
        let focused = value.get("focused")?;
        if focused.is_null() {
            return None;
        }
        let name = focused.get("name")?.as_str().unwrap_or("");
        let control_type = focused
            .get("control_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if name.trim().is_empty() && control_type.trim().is_empty() {
            return None;
        }
        Some(json!({
            "name": name,
            "control_type": control_type,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_subagent_loop(
        &mut self,
        action_id: dive_core::ActionId,
        goal: &str,
        region_hint_image_xy: Option<[f64; 4]>,
        max_steps: usize,
        initial_screen_jpeg: Option<Vec<u8>>,
        mut initial_extra_images: Vec<ExtraImage>,
        sub_sender: RealtimeSender,
        mut sub_events: RealtimeEventStream,
        kill_token: &mut CancellationToken,
    ) -> Result<SubagentLoopReport, EngineError> {
        let mut report = SubagentLoopReport {
            status: SubagentLoopStatus::Completed,
            summary: String::new(),
            steps_used: 0,
            max_steps,
            executed_actions: Vec::new(),
            stopped_reason: None,
            focused_control: None,
            write_actions: 0,
            last_action_seq: 0,
        };
        let mut sub_pending_extra_images: Vec<ExtraImage> = Vec::new();
        let _ = region_hint_image_xy;
        if self.privacy_blocked_now().await {
            report.stopped_reason = Some("privacy_paused".to_owned());
            return Ok(report);
        }
        if let Some(jpeg) = initial_screen_jpeg {
            if sub_sender.send_image_jpeg(jpeg).await.is_err() {
                report.stopped_reason = Some("subagent_disconnected".to_owned());
                return Ok(report);
            }
        }
        if !initial_extra_images.is_empty() {
            let options = NextRequestOptions {
                extra_images: std::mem::take(&mut initial_extra_images),
                ..NextRequestOptions::default()
            };
            if sub_sender.set_next_request_options(options).await.is_err() {
                report.stopped_reason = Some("subagent_disconnected".to_owned());
                return Ok(report);
            }
        }
        if sub_sender
            .send_text(format!("请开始完成目标：{goal}"), true)
            .await
            .is_err()
        {
            report.stopped_reason = Some("subagent_disconnected".to_owned());
            return Ok(report);
        }

        let mut tool_response_ids: HashSet<String> = HashSet::new();
        let mut tool_without_response_id = 0usize;
        let mut text_buffer = String::new();
        loop {
            let signal =
                wait_for_subagent_event(&mut sub_events, kill_token, &self.abort_signal).await;
            match signal {
                SubagentEventWait::Aborted => {
                    let reason = if kill_token.is_cancelled() {
                        "kill_switch_during_subagent"
                    } else {
                        "user_abort_during_subagent"
                    };
                    self.handle_abort(reason).await?;
                    report.status = SubagentLoopStatus::Aborted;
                    return Ok(report);
                }
                SubagentEventWait::Event(None) => {
                    report.stopped_reason = Some("subagent_disconnected".to_owned());
                    break;
                }
                SubagentEventWait::Event(Some(event)) => match event {
                    RealtimeEvent::SessionCreated { .. }
                    | RealtimeEvent::SessionUpdated { .. }
                    | RealtimeEvent::SpeechStarted
                    | RealtimeEvent::SpeechStopped
                    | RealtimeEvent::AudioDelta { .. }
                    | RealtimeEvent::AudioTranscriptDelta { .. }
                    | RealtimeEvent::FunctionCallArgumentsDelta { .. }
                    | RealtimeEvent::Unknown { .. } => {}
                    RealtimeEvent::TextDelta { delta, .. } => {
                        text_buffer.push_str(&delta);
                    }
                    RealtimeEvent::TextDone { text, .. } => {
                        if !text.trim().is_empty() {
                            report.summary = text.trim().to_owned();
                        }
                    }
                    RealtimeEvent::Error { code, message } => {
                        report.stopped_reason = Some("subagent_provider_error".to_owned());
                        if report.summary.is_empty() {
                            report.summary = match code {
                                Some(code) => format!("{code}: {message}"),
                                None => message,
                            };
                        }
                        break;
                    }
                    RealtimeEvent::FunctionCallDone(request) => {
                        if let Some(id) = request.response_id.as_ref() {
                            tool_response_ids.insert(id.clone());
                        } else {
                            tool_without_response_id = tool_without_response_id.saturating_add(1);
                        }
                        if report.steps_used >= max_steps {
                            report.stopped_reason = Some("subagent_max_steps_reached".to_owned());
                            break;
                        }
                        if !is_subagent_tool_allowed(&request.name) {
                            let refusal = json!({
                                "ok": false,
                                "code": "tool_not_allowed",
                                "message": format!("工具 `{}` 不在单点定位子流程白名单内", request.name),
                            });
                            if sub_sender
                                .send_function_call_output(
                                    FunctionCallOutput {
                                        call_id: request.call_id.clone(),
                                        output: refusal.to_string(),
                                    },
                                    true,
                                )
                                .await
                                .is_err()
                            {
                                report.stopped_reason = Some("subagent_disconnected".to_owned());
                                break;
                            }
                            report.steps_used += 1;
                            report
                                .executed_actions
                                .push(format!("{} (refused)", request.name));
                            continue;
                        }
                        if self.privacy_blocked_now().await {
                            report.stopped_reason = Some("privacy_paused".to_owned());
                            break;
                        }
                        let parsed = match parse_tool_call(&request) {
                            Ok(parsed) => parsed,
                            Err(message) => {
                                let refusal = json!({
                                    "ok": false,
                                    "code": "invalid_arguments",
                                    "message": message,
                                });
                                if sub_sender
                                    .send_function_call_output(
                                        FunctionCallOutput {
                                            call_id: request.call_id.clone(),
                                            output: refusal.to_string(),
                                        },
                                        true,
                                    )
                                    .await
                                    .is_err()
                                {
                                    report.stopped_reason =
                                        Some("subagent_disconnected".to_owned());
                                    break;
                                }
                                report.steps_used += 1;
                                report.executed_actions.push(request.name.clone());
                                continue;
                            }
                        };
                        self.ensure_batch_state(SessionState::Acting)?;
                        tracing::debug!(
                            goal = %goal,
                            step = report.steps_used.saturating_add(1),
                            tool = parsed.tool_name(),
                            "locator subagent step starting"
                        );
                        let is_write_tool = matches!(
                            parsed,
                            DesktopToolCall::DesktopClick { .. }
                                | DesktopToolCall::DesktopType { .. }
                                | DesktopToolCall::DesktopHotkey { .. }
                                | DesktopToolCall::DesktopScroll { .. }
                        );
                        let mut foreground_for_localize =
                            self.executor.foreground_window_context().await;
                        self.note_foreground_process(foreground_for_localize.as_ref());
                        let (risk, risk_level, decision) = if is_write_tool {
                            let foreground = foreground_for_localize.clone();
                            let action_context = ActionContext {
                                window_title: foreground.as_ref().map(|(title, _)| title.as_str()),
                                process_name: foreground
                                    .as_ref()
                                    .map(|(_, process)| process.as_str()),
                                press_enter: parsed.press_enter(),
                            };
                            let risk_subject = parsed
                                .hotkey_combo()
                                .or_else(|| parsed.classification_target().map(str::to_owned));
                            let risk = classify_tool_action_with_context(
                                parsed.tool_name(),
                                risk_subject.as_deref(),
                                &action_context,
                            );
                            let decision = evaluate(self.mode, risk, self.confirm_high_risk);
                            (risk, Self::risk_label(risk), decision)
                        } else {
                            let risk = RiskLevel::L0ReadOnly;
                            let decision = evaluate(self.mode, risk, self.confirm_high_risk);
                            (risk, Self::risk_label(risk), decision)
                        };
                        let _ = risk;
                        self.metrics.record_safety_risk(risk_level);
                        if let Some(writer) = &self.telemetry {
                            if let Some(turn_id) = self.current_turn_id {
                                writer.write_safety_decision(
                                    &self.session_id,
                                    turn_id,
                                    parsed.tool_name(),
                                    &format!("L{risk_level}"),
                                    decision_label(decision),
                                );
                            }
                        }
                        if decision == GateDecision::GuideOnly {
                            report.stopped_reason = Some("guide_only".to_owned());
                            break;
                        }
                        if decision == GateDecision::RequireConfirmation {
                            match self
                                .confirm_subagent_tool(
                                    action_id,
                                    &parsed,
                                    foreground_for_localize.as_ref(),
                                    risk_level,
                                    kill_token,
                                )
                                .await?
                            {
                                SubagentConfirmOutcome::Approved => {
                                    if self.privacy_blocked_now().await {
                                        report.stopped_reason = Some("privacy_paused".to_owned());
                                        break;
                                    }
                                    foreground_for_localize =
                                        self.executor.foreground_window_context().await;
                                    self.note_foreground_process(foreground_for_localize.as_ref());
                                    self.ensure_batch_state(SessionState::Acting)?;
                                }
                                SubagentConfirmOutcome::Rejected => {
                                    report.status = SubagentLoopStatus::Rejected;
                                    report.stopped_reason = Some("user_rejected".to_owned());
                                    return Ok(report);
                                }
                                SubagentConfirmOutcome::Aborted => {
                                    report.status = SubagentLoopStatus::Aborted;
                                    return Ok(report);
                                }
                            }
                        }
                        if self.privacy_blocked_now().await {
                            report.stopped_reason = Some("privacy_paused".to_owned());
                            break;
                        }
                        let output_value: serde_json::Value;
                        let step_started = Instant::now();
                        match &parsed {
                            DesktopToolCall::DesktopInspectUi { .. } => {
                                let Some((_ok, output, code)) =
                                    self.collect_inspect_ui_output(&parsed).await?
                                else {
                                    report.status = SubagentLoopStatus::Aborted;
                                    return Ok(report);
                                };
                                let synthetic = ToolExecutionOutcome {
                                    success: _ok,
                                    output: output.clone(),
                                    elapsed_ms: output
                                        .get("elapsed_ms")
                                        .and_then(serde_json::Value::as_u64)
                                        .unwrap_or_else(|| elapsed_ms(step_started)),
                                    localization_source: None,
                                    uia_elapsed_ms: output
                                        .get("elapsed_ms")
                                        .and_then(serde_json::Value::as_f64)
                                        .map(|value| value.max(0.0).round() as u64),
                                    uia_visited_nodes: None,
                                    uia_truncated: output
                                        .get("truncated")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                    uia_timed_out: output
                                        .get("timed_out")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                    error_code: code.map(str::to_owned),
                                };
                                self.record_batch_step_observation(
                                    &parsed,
                                    &synthetic,
                                    action_id,
                                    &request.call_id,
                                    true,
                                );
                                if code == Some("privacy_paused") {
                                    report.stopped_reason = Some("privacy_paused".to_owned());
                                    break;
                                }
                                output_value = output;
                            }
                            DesktopToolCall::DesktopZoomRegion { .. } => {
                                let Some((_ok, output, code, extra_image)) = self
                                    .collect_zoom_region_output(&parsed, &*kill_token)
                                    .await?
                                else {
                                    report.status = SubagentLoopStatus::Aborted;
                                    return Ok(report);
                                };
                                let synthetic = ToolExecutionOutcome {
                                    success: _ok,
                                    output: output.clone(),
                                    elapsed_ms: elapsed_ms(step_started),
                                    localization_source: None,
                                    uia_elapsed_ms: None,
                                    uia_visited_nodes: None,
                                    uia_truncated: false,
                                    uia_timed_out: false,
                                    error_code: code.map(str::to_owned),
                                };
                                self.record_batch_step_observation(
                                    &parsed,
                                    &synthetic,
                                    action_id,
                                    &request.call_id,
                                    true,
                                );
                                if code == Some("privacy_paused") {
                                    report.stopped_reason = Some("privacy_paused".to_owned());
                                    break;
                                }
                                if let Some(extra_image) = extra_image {
                                    sub_pending_extra_images.push(extra_image);
                                    let options = NextRequestOptions {
                                        extra_images: sub_pending_extra_images.clone(),
                                        ..NextRequestOptions::default()
                                    };
                                    if sub_sender.set_next_request_options(options).await.is_err() {
                                        report.stopped_reason =
                                            Some("subagent_disconnected".to_owned());
                                        break;
                                    }
                                }
                                output_value = output;
                            }
                            DesktopToolCall::DesktopReadScreenText { .. } => {
                                let (query, max_lines) = match &parsed {
                                    DesktopToolCall::DesktopReadScreenText { query, max_lines } => {
                                        (query.as_deref(), *max_lines)
                                    }
                                    _ => (None, 60),
                                };
                                let Some((_ok, output, code)) = self
                                    .collect_read_screen_text_output(query, max_lines, &*kill_token)
                                    .await?
                                else {
                                    report.status = SubagentLoopStatus::Aborted;
                                    return Ok(report);
                                };
                                let synthetic = ToolExecutionOutcome {
                                    success: _ok,
                                    output: output.clone(),
                                    elapsed_ms: output
                                        .get("elapsed_ms")
                                        .and_then(serde_json::Value::as_u64)
                                        .unwrap_or_else(|| elapsed_ms(step_started)),
                                    localization_source: None,
                                    uia_elapsed_ms: None,
                                    uia_visited_nodes: None,
                                    uia_truncated: false,
                                    uia_timed_out: false,
                                    error_code: code.map(str::to_owned),
                                };
                                self.record_batch_step_observation(
                                    &parsed,
                                    &synthetic,
                                    action_id,
                                    &request.call_id,
                                    true,
                                );
                                if code == Some("privacy_paused") {
                                    report.stopped_reason = Some("privacy_paused".to_owned());
                                    break;
                                }
                                output_value = output;
                            }
                            _ => {
                                let localization = match self
                                    .localize_call(
                                        &parsed,
                                        &*kill_token,
                                        foreground_for_localize.as_ref(),
                                    )
                                    .await?
                                {
                                    CallLocalizationOutcome::Proceed(localization) => localization,
                                    CallLocalizationOutcome::Aborted => {
                                        report.status = SubagentLoopStatus::Aborted;
                                        return Ok(report);
                                    }
                                };
                                if let Some(failure) = localization.failure {
                                    let outcome = self
                                        .executor
                                        .execute_localization_failure(
                                            action_id,
                                            &parsed,
                                            &failure.code,
                                            &failure.message,
                                            failure.uia_trace.clone(),
                                        )
                                        .await;
                                    self.record_batch_step_observation(
                                        &parsed,
                                        &outcome,
                                        action_id,
                                        &request.call_id,
                                        true,
                                    );
                                    output_value = outcome.output;
                                } else {
                                    self.ensure_batch_state(SessionState::Acting)?;
                                    let glide_eligible = self.overlay.is_some()
                                        && !self.executor.is_dry_run()
                                        && localization.resolved.is_some()
                                        && matches!(
                                            parsed,
                                            DesktopToolCall::DesktopClick { .. }
                                                | DesktopToolCall::DesktopType {
                                                    target: Some(_),
                                                    ..
                                                }
                                                | DesktopToolCall::DesktopScroll { .. }
                                        );
                                    if glide_eligible {
                                        if let Some(resolved) = localization.resolved.as_ref() {
                                            if !self
                                                .emit_cursor_glide_for_point(
                                                    resolved.point,
                                                    BATCH_CURSOR_GLIDE_MS,
                                                    BATCH_CURSOR_HOLD_MS,
                                                    &*kill_token,
                                                )
                                                .await?
                                            {
                                                report.status = SubagentLoopStatus::Aborted;
                                                return Ok(report);
                                            }
                                        }
                                    }
                                    let step_action_seq = if modifies_screen(&parsed) {
                                        self.stamp_action_seq()
                                    } else {
                                        0
                                    };
                                    let execution = {
                                        let executor = Arc::clone(&self.executor);
                                        let parsed_clone = parsed.clone();
                                        let resolved_clone = localization.resolved.clone();
                                        async move {
                                            executor
                                                .execute_resolved(
                                                    action_id,
                                                    &parsed_clone,
                                                    resolved_clone,
                                                )
                                                .await
                                        }
                                    };
                                    tokio::pin!(execution);
                                    let outcome = {
                                        let kill = kill_token.clone();
                                        let user_abort = self.abort_signal.clone();
                                        tokio::select! {
                                            biased;
                                            _ = kill.cancelled() => None,
                                            _ = user_abort.cancelled() => None,
                                            outcome = &mut execution => Some(outcome),
                                        }
                                    };
                                    let Some(outcome) = outcome else {
                                        self.handle_abort("kill_switch_during_subagent_step")
                                            .await?;
                                        report.status = SubagentLoopStatus::Aborted;
                                        return Ok(report);
                                    };
                                    self.record_batch_step_observation(
                                        &parsed,
                                        &outcome,
                                        action_id,
                                        &request.call_id,
                                        true,
                                    );
                                    output_value = outcome.output.clone();
                                    if outcome.success {
                                        if step_action_seq > 0 {
                                            report.last_action_seq = step_action_seq;
                                        }
                                        if is_write_tool {
                                            report.write_actions += 1;
                                        }
                                        if let Some(focused) =
                                            Self::focused_control_from_value(&output_value)
                                        {
                                            report.focused_control = Some(focused);
                                        }
                                        if is_write_tool {
                                            let refreshed_jpeg = self
                                                .refresh_subagent_screen_jpeg(
                                                    step_action_seq,
                                                    &*kill_token,
                                                )
                                                .await;
                                            if kill_token.is_cancelled()
                                                || self.abort_signal.is_cancelled()
                                            {
                                                let reason = if kill_token.is_cancelled() {
                                                    "kill_switch_during_subagent_step"
                                                } else {
                                                    "user_abort_during_subagent_step"
                                                };
                                                self.handle_abort(reason).await?;
                                                report.status = SubagentLoopStatus::Aborted;
                                                return Ok(report);
                                            }
                                            if self.privacy_blocked_now().await {
                                                report.stopped_reason =
                                                    Some("privacy_paused".to_owned());
                                                break;
                                            }
                                            if let Some(jpeg) = refreshed_jpeg {
                                                if sub_sender.send_image_jpeg(jpeg).await.is_err() {
                                                    report.stopped_reason =
                                                        Some("subagent_disconnected".to_owned());
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(focused) = Self::focused_control_from_value(&output_value) {
                            report.focused_control = Some(focused);
                        }
                        let function_output = FunctionCallOutput {
                            call_id: request.call_id.clone(),
                            output: output_value.to_string(),
                        };
                        if sub_sender
                            .send_function_call_output(function_output, true)
                            .await
                            .is_err()
                        {
                            report.stopped_reason = Some("subagent_disconnected".to_owned());
                            break;
                        }
                        tracing::debug!(
                            goal = %goal,
                            step = report.steps_used.saturating_add(1),
                            tool = parsed.tool_name(),
                            "locator subagent step finished"
                        );
                        report.steps_used += 1;
                        report
                            .executed_actions
                            .push(Self::subagent_executed_label(&parsed));
                    }
                    RealtimeEvent::ResponseDone { response_id, .. } => {
                        sub_pending_extra_images.clear();
                        let is_tool_response = match response_id.as_deref() {
                            Some(id) => {
                                if tool_response_ids.remove(id) {
                                    true
                                } else if tool_without_response_id > 0 {
                                    tool_without_response_id -= 1;
                                    true
                                } else {
                                    false
                                }
                            }
                            None => {
                                if tool_without_response_id > 0 {
                                    tool_without_response_id -= 1;
                                    true
                                } else {
                                    false
                                }
                            }
                        };
                        if is_tool_response {
                            continue;
                        }
                        if report.summary.is_empty() && !text_buffer.trim().is_empty() {
                            report.summary = text_buffer.trim().to_owned();
                        }
                        break;
                    }
                },
            }
        }
        if report.summary.is_empty() && !text_buffer.trim().is_empty() {
            report.summary = text_buffer.trim().to_owned();
        }
        if report.summary.is_empty() && report.stopped_reason.is_some() {
            report.summary = match report.stopped_reason.as_deref() {
                Some("subagent_max_steps_reached") => {
                    "已达到单点定位子流程最大步数上限，已停止继续操作。".to_owned()
                }
                Some("privacy_paused") => "检测到隐私窗口，已停止单点定位子流程。".to_owned(),
                Some(other) => format!("单点定位子流程已停止：{other}"),
                None => String::new(),
            };
        }
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_find_and_act_early_failure(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        goal: &str,
        max_steps: usize,
        code: &'static str,
        message: &str,
        started: Instant,
    ) -> Result<ToolOutcome, EngineError> {
        let tool_name = "desktop_find_and_act";
        let output = json!({
            "ok": false,
            "code": code,
            "message": message,
            "goal": goal,
            "summary": message,
            "steps_used": 0,
            "max_steps": max_steps,
            "executed_actions": [],
            "stopped_reason": code,
            "foreground_window": serde_json::Value::Null,
            "focused_control": serde_json::Value::Null,
        });
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, false, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    false,
                    elapsed,
                    Some(code),
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success: false,
            elapsed_ms: elapsed,
        });
        self.note_tool_outcome_for_thinking(false);
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_find_and_act(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        goal: &str,
        region_hint_image_xy: Option<[f64; 4]>,
        max_steps: usize,
        kill_token: &mut CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let tool_name = "desktop_find_and_act";
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    tool_name,
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            let guide = json!({
                "ok": false,
                "guide_only": true,
                "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
            });
            self.transition_to(SessionState::Acting)?;
            self.send_function_output(&request.call_id, guide.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            return Ok(ToolOutcome::Continue);
        }
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
        });
        let max_steps = max_steps.clamp(1, 5);
        let mut early_failure: Option<(&'static str, String)> = None;
        if self.privacy_blocked_now().await {
            early_failure = Some((
                "privacy_paused",
                "Foreground window matches privacy filter; locator subagent is blocked.".to_owned(),
            ));
        } else if self.realtime_provider.is_none() {
            early_failure = Some((
                "subagent_unavailable",
                "未配置子流程 Provider，请直接使用 desktop_inspect_ui / desktop_zoom_region 完成定位。"
                    .to_owned(),
            ));
        }
        if let Some((code, message)) = early_failure {
            return self
                .finish_find_and_act_early_failure(
                    action_id, request, goal, max_steps, code, &message, started,
                )
                .await;
        }
        let provider = match self.realtime_provider.clone() {
            Some(provider) => provider,
            None => {
                return Ok(ToolOutcome::Continue);
            }
        };
        let mut initial_extra_images: Vec<ExtraImage> = Vec::new();
        if let Some(region_hint) = region_hint_image_xy {
            if self.privacy_blocked_now().await {
                return self
                    .finish_find_and_act_early_failure(
                        action_id,
                        request,
                        goal,
                        max_steps,
                        "privacy_paused",
                        "Foreground window matches privacy filter; locator subagent is blocked.",
                        started,
                    )
                    .await;
            }
            let zoom_call = DesktopToolCall::DesktopZoomRegion {
                region_image_xy: region_hint,
                annotate_som: true,
                query: None,
                max_marks: 40,
            };
            let Some((_, _, code, extra_image)) = self
                .collect_zoom_region_output(&zoom_call, &*kill_token)
                .await?
            else {
                return Ok(ToolOutcome::Aborted);
            };
            if code == Some("privacy_paused") || self.privacy_blocked_now().await {
                return self
                    .finish_find_and_act_early_failure(
                        action_id,
                        request,
                        goal,
                        max_steps,
                        "privacy_paused",
                        "Foreground window matches privacy filter; locator subagent is blocked.",
                        started,
                    )
                    .await;
            }
            if let Some(extra_image) = extra_image {
                initial_extra_images.push(extra_image);
            }
            if kill_token.is_cancelled() || self.abort_signal.is_cancelled() {
                return Ok(ToolOutcome::Aborted);
            }
        }
        let initial_screen_jpeg = self.encode_screen_jpeg_for_subagent().await;
        let sub_config = build_subagent_session_config(goal, max_steps);
        let connect_future = provider.connect(sub_config);
        tokio::pin!(connect_future);
        let connection = tokio::select! {
            biased;
            _ = kill_token.cancelled() => {
                self.handle_abort("kill_switch_during_subagent_connect").await?;
                return Ok(ToolOutcome::Aborted);
            }
            _ = self.abort_signal.cancelled() => {
                self.handle_abort("user_abort_during_subagent_connect").await?;
                return Ok(ToolOutcome::Aborted);
            }
            result = &mut connect_future => result,
        };
        let connection = match connection {
            Ok(connection) => connection,
            Err(error) => {
                let output = json!({
                    "ok": false,
                    "goal": goal,
                    "summary": format!("单点定位子流程连接失败：{error}"),
                    "steps_used": 0,
                    "max_steps": max_steps,
                    "executed_actions": [],
                    "stopped_reason": "subagent_connect_failed",
                    "foreground_window": serde_json::Value::Null,
                    "focused_control": serde_json::Value::Null,
                });
                let elapsed = elapsed_ms(started);
                self.metrics
                    .record_tool_exec(tool_name, false, elapsed, false, false);
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_tool_exec(
                            &self.session_id,
                            turn_id,
                            Some(action_id.get()),
                            tool_name,
                            &request.call_id,
                            false,
                            elapsed,
                            Some("subagent_connect_failed"),
                            None,
                        );
                    }
                }
                self.event_bus.publish(RuntimeEvent::ToolFinished {
                    action_id,
                    call_id: request.call_id.clone(),
                    tool_name: tool_name.to_owned(),
                    success: false,
                    elapsed_ms: elapsed,
                });
                self.note_tool_outcome_for_thinking(false);
                self.next_turn_needs_thinking = true;
                self.transition_to(SessionState::Acting)?;
                self.send_function_output(&request.call_id, output.to_string(), true)
                    .await?;
                self.transition_to(SessionState::Verifying)?;
                self.transition_to(SessionState::Thinking)?;
                return Ok(ToolOutcome::Continue);
            }
        };
        let (sub_sender, sub_events) = connection.split();
        if self.privacy_blocked_now().await {
            let _ = sub_sender.close().await;
            return self
                .finish_find_and_act_early_failure(
                    action_id,
                    request,
                    goal,
                    max_steps,
                    "privacy_paused",
                    "Foreground window matches privacy filter; locator subagent is blocked.",
                    started,
                )
                .await;
        }
        let loop_result = self
            .run_subagent_loop(
                action_id,
                goal,
                region_hint_image_xy,
                max_steps,
                initial_screen_jpeg,
                initial_extra_images,
                sub_sender.clone(),
                sub_events,
                kill_token,
            )
            .await;
        let _ = sub_sender.close().await;
        let loop_report = loop_result?;
        if loop_report.status == SubagentLoopStatus::Aborted {
            return Ok(ToolOutcome::Aborted);
        }
        let final_window = self.executor.foreground_window_info().await;
        if let Some(window) = final_window.as_ref() {
            if !window.process_name.trim().is_empty() {
                self.active_foreground_process = Some(window.process_name.clone());
            }
        }
        let foreground_json = match final_window.as_ref() {
            Some(window) => json!({
                "title": window.title,
                "process_name": window.process_name,
                "hwnd": window.hwnd,
            }),
            None => serde_json::Value::Null,
        };
        if loop_report.status == SubagentLoopStatus::Rejected {
            let output = json!({
                "ok": false,
                "goal": goal,
                "summary": "用户拒绝了单点定位子流程中的高风险操作。",
                "steps_used": loop_report.steps_used,
                "max_steps": loop_report.max_steps,
                "executed_actions": loop_report.executed_actions,
                "stopped_reason": "user_rejected",
                "foreground_window": foreground_json,
                "focused_control": loop_report.focused_control.unwrap_or(serde_json::Value::Null),
                "code": "user_rejected",
                "message": "User rejected this high-risk operation.",
            });
            let elapsed = elapsed_ms(started);
            self.metrics
                .record_tool_exec(tool_name, false, elapsed, false, false);
            if let Some(writer) = &self.telemetry {
                if let Some(turn_id) = self.current_turn_id {
                    writer.write_tool_exec(
                        &self.session_id,
                        turn_id,
                        Some(action_id.get()),
                        tool_name,
                        &request.call_id,
                        false,
                        elapsed,
                        Some("user_rejected"),
                        None,
                    );
                }
            }
            self.event_bus.publish(RuntimeEvent::ToolFinished {
                action_id,
                call_id: request.call_id.clone(),
                tool_name: tool_name.to_owned(),
                success: false,
                elapsed_ms: elapsed,
            });
            self.note_tool_outcome_for_thinking(false);
            self.finish_turn_ended_cleanup().await;
            self.send_function_output(&request.call_id, output.to_string(), false)
                .await?;
            self.transition_to(SessionState::Listening)?;
            return Ok(ToolOutcome::TurnEnded);
        }
        let ok = loop_report.stopped_reason.is_none();
        let stopped_reason = loop_report.stopped_reason.clone();
        let output = json!({
            "ok": ok,
            "goal": goal,
            "summary": loop_report.summary,
            "steps_used": loop_report.steps_used,
            "max_steps": loop_report.max_steps,
            "executed_actions": loop_report.executed_actions,
            "stopped_reason": stopped_reason,
            "foreground_window": foreground_json,
            "focused_control": loop_report.focused_control.unwrap_or(serde_json::Value::Null),
        });
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, ok, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    ok,
                    elapsed,
                    stopped_reason.as_deref(),
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success: ok,
            elapsed_ms: elapsed,
        });
        self.note_tool_outcome_for_thinking(ok);
        if !ok {
            self.next_turn_needs_thinking = true;
        }
        if loop_report.write_actions > 0 {
            self.ensure_batch_state(SessionState::Acting)?;
            if !self
                .finish_batch_frame_verification(loop_report.last_action_seq, &*kill_token)
                .await?
            {
                return Ok(ToolOutcome::Aborted);
            }
            if self.frame_refresh.is_none() {
                if let Some(jpeg) = self.encode_screen_jpeg_for_subagent().await {
                    let _ = self.sender.send_image_jpeg(jpeg).await;
                }
            }
            self.send_function_output(&request.call_id, output.to_string(), true)
                .await?;
            self.transition_to(SessionState::Thinking)?;
        } else {
            self.ensure_batch_state(SessionState::Acting)?;
            self.send_function_output(&request.call_id, output.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
        }
        Ok(ToolOutcome::Continue)
    }

    async fn handle_ppt_inspect_slide(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        parsed: &DesktopToolCall,
        kill_token: &CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let tool_name = "ppt_inspect_slide";
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    tool_name,
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            self.send_guide_only_output(&request.call_id).await?;
            return Ok(ToolOutcome::Continue);
        }
        let slide_index = match parsed {
            DesktopToolCall::PptInspectSlide { slide_index } => *slide_index,
            _ => None,
        };
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
        });

        let (success, output_value, error_code) = if self.privacy_blocked_now().await {
            let output = ppt_privacy_paused_output("PowerPoint slide inspection");
            (false, output, Some("privacy_paused"))
        } else {
            let executor = Arc::clone(&self.executor);
            let execution = async move { executor.inspect_ppt_slide(slide_index).await };
            tokio::pin!(execution);
            let outcome = {
                let kill = kill_token.clone();
                let user_abort = self.abort_signal.clone();
                tokio::select! {
                    biased;
                    _ = kill.cancelled() => None,
                    _ = user_abort.cancelled() => None,
                    result = &mut execution => Some(result),
                }
            };
            let Some(result) = outcome else {
                let reason = if kill_token.is_cancelled() {
                    "kill_switch_during_ppt_inspect"
                } else {
                    "user_abort_during_ppt_inspect"
                };
                self.handle_abort(reason).await?;
                return Ok(ToolOutcome::Aborted);
            };
            match result {
                Ok(snapshot) => {
                    if self.privacy_blocked_now().await {
                        let output = ppt_privacy_paused_output("PowerPoint slide inspection");
                        (false, output, Some("privacy_paused"))
                    } else {
                        (true, json!({"ok": true, "slide": snapshot}), None)
                    }
                }
                Err(error) => {
                    let code = ppt_error_code(&error);
                    (
                        false,
                        json!({
                            "ok": false,
                            "code": code,
                            "message": error.to_string(),
                        }),
                        Some(code),
                    )
                }
            }
        };

        self.note_tool_outcome_for_thinking(success);
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, success, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    success,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success,
            elapsed_ms: elapsed,
        });
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(&request.call_id, output_value.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    async fn handle_ppt_edit_slide(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        parsed: &DesktopToolCall,
        kill_token: &mut CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let tool_name = "ppt_edit_slide";
        let edit_request: PptEditRequest = match parsed {
            DesktopToolCall::PptEditSlide(edit_request) => edit_request.clone(),
            _ => {
                return self
                    .report_invalid_tool_arguments(
                        action_id,
                        request,
                        "expected ppt_edit_slide call",
                    )
                    .await;
            }
        };
        let risk = RiskLevel::L1StandardWrite;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        let risk_level = Self::risk_label(risk);
        self.metrics.record_safety_risk(risk_level);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    tool_name,
                    &format!("L{risk_level}"),
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            self.send_guide_only_output(&request.call_id).await?;
            return Ok(ToolOutcome::Continue);
        }

        let foreground_window = self.executor.foreground_window_info().await;
        self.note_foreground_window(foreground_window.as_ref());
        let foreground = foreground_window
            .as_ref()
            .map(|window| (window.title.clone(), window.process_name.clone()));
        if decision == GateDecision::RequireConfirmation {
            self.transition_to(SessionState::Confirming)?;
            if let Some(switch) = self.kill_switch.as_ref() {
                switch.disarm();
            }
            if let Some(bounds) = self.confirmation_highlight_bounds(parsed, foreground.as_ref()) {
                self.emit_confirmation_highlight(bounds);
            }
            let summary = parsed.summary();
            self.event_bus.publish(RuntimeEvent::ConfirmationRequested {
                action_id,
                tool_name: tool_name.to_owned(),
                summary: summary.clone(),
            });
            let summary_preview = format_sensitive_text(
                &summary,
                self.include_sensitive_content,
                160,
                &self.redactor,
            );
            tracing::info!(
                tool = tool_name,
                summary = %summary_preview,
                "high-risk confirmation requested"
            );
            let confirmation = Arc::clone(&self.confirmation);
            let tool_name_owned = tool_name.to_owned();
            let confirm_future = confirmation.confirm(&tool_name_owned, &summary);
            tokio::pin!(confirm_future);
            let decision = {
                let user_abort = self.abort_signal.clone();
                tokio::select! {
                    biased;
                    _ = user_abort.cancelled() => None,
                    approved = &mut confirm_future => Some(approved),
                }
            };
            let Some(approved) = decision else {
                self.handle_abort("user_abort_during_confirmation").await?;
                return Ok(ToolOutcome::Aborted);
            };
            if !approved {
                self.send_overlay(OverlayCommand::Clear);
                self.metrics.record_confirmation(false);
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_safety_decision(
                            &self.session_id,
                            turn_id,
                            tool_name,
                            &format!("L{risk_level}"),
                            "rejected",
                        );
                    }
                }
                let refusal = json!({
                    "ok": false,
                    "code": "user_rejected",
                    "message": "User rejected this high-risk operation.",
                });
                self.finish_turn_ended_cleanup().await;
                self.sender
                    .send_function_call_output(
                        FunctionCallOutput {
                            call_id: request.call_id.clone(),
                            output: refusal.to_string(),
                        },
                        false,
                    )
                    .await
                    .map_err(|error| EngineError::Provider(error.to_string()))?;
                self.transition_to(SessionState::Listening)?;
                return Ok(ToolOutcome::TurnEnded);
            }
            self.metrics.record_confirmation(true);
            if let Some(writer) = &self.telemetry {
                if let Some(turn_id) = self.current_turn_id {
                    writer.write_safety_decision(
                        &self.session_id,
                        turn_id,
                        tool_name,
                        &format!("L{risk_level}"),
                        "approved",
                    );
                }
            }
            *kill_token = self.arm_round()?;
            self.refresh_active_foreground_process().await;
        }

        self.transition_to(SessionState::Acting)?;
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
        });

        let mut success = false;
        let mut did_apply = false;
        let mut action_seq = 0u64;
        let mut error_code: Option<&'static str> = None;
        let output_value;
        if self.privacy_blocked_now().await {
            output_value = ppt_privacy_paused_output("PowerPoint slide editing");
            error_code = Some("privacy_paused");
        } else if self.executor.is_dry_run() {
            success = true;
            output_value = json!({
                "ok": true,
                "dry_run": true,
                "operation_count": edit_request.operations.len(),
            });
        } else {
            action_seq = self.stamp_action_seq();
            let executor = Arc::clone(&self.executor);
            let request_clone = edit_request.clone();
            let execution = async move { executor.edit_ppt_slide(request_clone).await };
            tokio::pin!(execution);
            let outcome = {
                let kill = kill_token.clone();
                let user_abort = self.abort_signal.clone();
                tokio::select! {
                    biased;
                    _ = kill.cancelled() => None,
                    _ = user_abort.cancelled() => None,
                    result = &mut execution => Some(result),
                }
            };
            let Some(result) = outcome else {
                let reason = if kill_token.is_cancelled() {
                    "kill_switch_during_ppt_edit"
                } else {
                    "user_abort_during_ppt_edit"
                };
                self.handle_abort(reason).await?;
                return Ok(ToolOutcome::Aborted);
            };
            match result {
                Ok(report) => {
                    if self.privacy_blocked_now().await {
                        output_value = ppt_privacy_paused_output("PowerPoint slide editing");
                        error_code = Some("privacy_paused");
                    } else {
                        self.refresh_active_foreground_process().await;
                        let total = report.results.len();
                        let all_ok = total > 0
                            && report.applied_ops == total
                            && report.results.iter().all(|result| result.ok);
                        let partial = report.applied_ops > 0 && !all_ok;
                        let failed_ops = total.saturating_sub(report.applied_ops);
                        success = all_ok;
                        did_apply = report.applied_ops > 0;
                        error_code = if all_ok {
                            None
                        } else if report.applied_ops == 0 {
                            Some("ppt_edit_failed")
                        } else {
                            Some("ppt_edit_partial_failure")
                        };
                        let hint = if report.applied_ops > 0 {
                            PPT_EDIT_HINT
                        } else {
                            PPT_EDIT_FAILED_HINT
                        };
                        output_value = json!({
                            "ok": all_ok,
                            "partial": partial,
                            "applied_ops": report.applied_ops,
                            "failed_ops": failed_ops,
                            "results": report.results,
                            "slide": report.slide,
                            "hint": hint,
                        });
                    }
                }
                Err(error) => {
                    let code = ppt_error_code(&error);
                    error_code = Some(code);
                    output_value = json!({
                        "ok": false,
                        "code": code,
                        "message": error.to_string(),
                    });
                }
            }
        }

        self.note_tool_outcome_for_thinking(success);
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec(tool_name, success, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool_name,
                    &request.call_id,
                    success,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: tool_name.to_owned(),
            success,
            elapsed_ms: elapsed,
        });
        if did_apply {
            if !self
                .finish_batch_frame_verification(action_seq, &*kill_token)
                .await?
            {
                return Ok(ToolOutcome::Aborted);
            }
            self.send_function_output(&request.call_id, output_value.to_string(), true)
                .await?;
            self.transition_to(SessionState::Thinking)?;
        } else {
            self.send_function_output(&request.call_id, output_value.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
        }
        Ok(ToolOutcome::Continue)
    }

    async fn send_guide_only_output(&mut self, call_id: &str) -> Result<(), EngineError> {
        let guide = json!({
            "ok": false,
            "guide_only": true,
            "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
        });
        self.transition_to(SessionState::Acting)?;
        self.send_function_output(call_id, guide.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(())
    }

    async fn handle_task_update_plan(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        goal: &str,
        steps: &[TaskPlanStep],
        note: Option<&str>,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        let risk = RiskLevel::L0ReadOnly;
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        self.metrics.record_safety_risk(Self::risk_label(risk));
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_safety_decision(
                    &self.session_id,
                    turn_id,
                    "task_update_plan",
                    "L0",
                    decision_label(decision),
                );
            }
        }
        if decision == GateDecision::GuideOnly {
            let guide = json!({
                "ok": false,
                "guide_only": true,
                "message": "Guide mode never executes actions; provide step-by-step guidance to the user.",
            });
            self.transition_to(SessionState::Acting)?;
            self.send_function_output(&request.call_id, guide.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
            return Ok(ToolOutcome::Continue);
        }
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: "task_update_plan".to_owned(),
        });
        let done_count = steps
            .iter()
            .filter(|step| step.status == TaskPlanStatus::Done)
            .count();
        let total = steps.len();
        let focus_title = steps
            .iter()
            .find(|step| step.status == TaskPlanStatus::InProgress)
            .or_else(|| {
                steps
                    .iter()
                    .find(|step| step.status != TaskPlanStatus::Done)
            })
            .or_else(|| steps.last())
            .map(|step| step.title.clone())
            .unwrap_or_else(|| goal.to_owned());
        let summary = format!("进度 {done_count}/{total} · {focus_title}");
        self.active_plan = Some(TaskPlanState {
            goal: goal.to_owned(),
            steps: steps.to_vec(),
            note: note.map(str::to_owned),
        });
        self.event_bus.publish(RuntimeEvent::TaskPlanUpdated {
            summary: Some(summary),
        });
        let output = json!({
            "ok": true,
            "completed": done_count,
            "total": total,
        });
        self.transition_to(SessionState::Acting)?;
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec("task_update_plan", true, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    "task_update_plan",
                    &request.call_id,
                    true,
                    elapsed,
                    None,
                    None,
                );
            }
        }
        self.note_tool_outcome_for_thinking(true);
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: "task_update_plan".to_owned(),
            success: true,
            elapsed_ms: elapsed,
        });
        self.send_function_output(&request.call_id, output.to_string(), true)
            .await?;
        self.transition_to(SessionState::Verifying)?;
        self.transition_to(SessionState::Thinking)?;
        Ok(ToolOutcome::Continue)
    }

    fn record_batch_step_observation(
        &self,
        tool: &DesktopToolCall,
        outcome: &ToolExecutionOutcome,
        action_id: dive_core::ActionId,
        call_id: &str,
        record_tool_exec_metric: bool,
    ) {
        if record_tool_exec_metric {
            let elevation_required = outcome.error_code.as_deref() == Some("elevation_required");
            let shell_timeout = outcome.error_code.as_deref() == Some("shell_timeout");
            self.metrics.record_tool_exec(
                tool.tool_name(),
                outcome.success,
                outcome.elapsed_ms,
                elevation_required,
                shell_timeout,
            );
        }
        if let Some(source) = outcome.localization_source {
            self.metrics.record_localization_source(source);
        }
        if let Some(uia_elapsed) = outcome.uia_elapsed_ms {
            self.metrics.record_uia_call(
                uia_elapsed,
                u64::try_from(outcome.uia_visited_nodes.unwrap_or(0)).unwrap_or(u64::MAX),
                outcome.uia_truncated,
                outcome.uia_timed_out,
            );
        }
        if matches!(tool.tool_name(), "system_clipboard" | "desktop_type") {
            self.metrics
                .record_clipboard_retry_count(dive_windows::clipboard_retry_count());
        }
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    tool.tool_name(),
                    call_id,
                    outcome.success,
                    outcome.elapsed_ms,
                    outcome.error_code.as_deref(),
                    outcome.localization_source.map(LocalizationSource::as_str),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_desktop_batch(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        goal: Option<&str>,
        stop_on_window_change: bool,
        steps: &[DesktopBatchStep],
        kill_token: &mut CancellationToken,
    ) -> Result<ToolOutcome, EngineError> {
        let started = Instant::now();
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: "desktop_batch".to_owned(),
        });
        let total_steps = steps.len();
        let mut step_results: Vec<serde_json::Value> = Vec::new();
        let mut completed_steps = 0usize;
        let mut stopped_reason: Option<&'static str> = None;
        let mut stopped_at_step: Option<usize> = None;
        let mut last_error_code: Option<String> = None;
        let mut executed_write = false;
        let mut final_action_seq = 0u64;
        let mut expect_window_change = false;
        let mut expect_window_change_until: Option<Instant> = None;
        let mut same_process_dialog = false;
        let initial_window = self.executor.foreground_window_info().await;
        let initial_hwnd = initial_window.as_ref().map(|window| window.hwnd);
        let mut expected_hwnd = initial_hwnd;
        let mut expected_pid = initial_window.as_ref().map(|window| window.pid);
        let mut seen_same_process_hwnds: HashSet<isize> = HashSet::new();
        if let Some(hwnd) = initial_hwnd {
            seen_same_process_hwnds.insert(hwnd);
        }

        for (index, step) in steps.iter().enumerate() {
            if kill_token.is_cancelled() || self.abort_signal.is_cancelled() {
                self.handle_abort("kill_switch_during_batch").await?;
                return Ok(ToolOutcome::Aborted);
            }
            if self.privacy_blocked_now().await {
                stopped_reason = Some("privacy_paused");
                stopped_at_step = Some(index + 1);
                break;
            }
            let current_window = self.executor.foreground_window_info().await;
            if let Some(window) = current_window.as_ref() {
                if !window.process_name.trim().is_empty() {
                    self.active_foreground_process = Some(window.process_name.clone());
                }
            }
            let switch_step = matches!(
                step,
                DesktopBatchStep::FocusWindow { .. } | DesktopBatchStep::OpenApp { .. }
            );
            if stop_on_window_change && !switch_step {
                if let Some(drift) = apply_batch_drift_guard(
                    &mut expected_hwnd,
                    &mut expected_pid,
                    &mut seen_same_process_hwnds,
                    &mut expect_window_change,
                    &mut expect_window_change_until,
                    current_window.as_ref(),
                    matches!(step, DesktopBatchStep::Wait { .. }),
                ) {
                    same_process_dialog = drift;
                    stopped_reason = Some("foreground_window_changed");
                    stopped_at_step = Some(index + 1);
                    break;
                }
            }
            let foreground = current_window
                .as_ref()
                .map(|window| (window.title.clone(), window.process_name.clone()));

            if let DesktopBatchStep::Wait { ms } = step {
                let risk = RiskLevel::L0ReadOnly;
                let decision = evaluate(self.mode, risk, self.confirm_high_risk);
                self.metrics.record_safety_risk(Self::risk_label(risk));
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_safety_decision(
                            &self.session_id,
                            turn_id,
                            "wait",
                            "L0",
                            decision_label(decision),
                        );
                    }
                }
                if decision == GateDecision::GuideOnly {
                    stopped_reason = Some("guide_only");
                    stopped_at_step = Some(index + 1);
                    break;
                }
                let kill = kill_token.clone();
                let user_abort = self.abort_signal.clone();
                tokio::select! {
                    biased;
                    _ = kill.cancelled() => {
                        self.handle_abort("kill_switch_during_batch_wait").await?;
                        return Ok(ToolOutcome::Aborted);
                    }
                    _ = user_abort.cancelled() => {
                        self.handle_abort("user_abort_during_batch_wait").await?;
                        return Ok(ToolOutcome::Aborted);
                    }
                    _ = tokio::time::sleep(Duration::from_millis(*ms)) => {}
                }
                step_results.push(json!({
                    "step": index + 1,
                    "op": "wait",
                    "ok": true,
                    "summary": step.summary(),
                    "output": {"ok": true, "waited_ms": ms},
                }));
                completed_steps += 1;
                continue;
            }

            let Some(tool) = step.to_tool_call() else {
                stopped_reason = Some("step_failed");
                stopped_at_step = Some(index + 1);
                last_error_code = Some("unsupported_step".to_owned());
                break;
            };
            let action_context = ActionContext {
                window_title: foreground.as_ref().map(|(title, _)| title.as_str()),
                process_name: foreground.as_ref().map(|(_, process)| process.as_str()),
                press_enter: tool.press_enter(),
            };
            let risk_subject = tool
                .hotkey_combo()
                .or_else(|| tool.classification_target().map(str::to_owned));
            let risk = classify_tool_action_with_context(
                tool.tool_name(),
                risk_subject.as_deref(),
                &action_context,
            );
            let decision = evaluate(self.mode, risk, self.confirm_high_risk);
            let risk_level = Self::risk_label(risk);
            self.metrics.record_safety_risk(risk_level);
            if let Some(writer) = &self.telemetry {
                if let Some(turn_id) = self.current_turn_id {
                    writer.write_safety_decision(
                        &self.session_id,
                        turn_id,
                        tool.tool_name(),
                        &format!("L{risk_level}"),
                        decision_label(decision),
                    );
                }
            }
            if decision == GateDecision::GuideOnly {
                stopped_reason = Some("guide_only");
                stopped_at_step = Some(index + 1);
                break;
            }
            let mut foreground_for_localize = foreground;
            if decision == GateDecision::RequireConfirmation {
                self.ensure_batch_state(SessionState::Confirming)?;
                if let Some(switch) = self.kill_switch.as_ref() {
                    switch.disarm();
                }
                if let Some(bounds) =
                    self.confirmation_highlight_bounds(&tool, foreground_for_localize.as_ref())
                {
                    self.emit_confirmation_highlight(bounds);
                }
                let summary = tool.summary();
                self.event_bus.publish(RuntimeEvent::ConfirmationRequested {
                    action_id,
                    tool_name: tool.tool_name().to_owned(),
                    summary: summary.clone(),
                });
                let summary_preview = format_sensitive_text(
                    &summary,
                    self.include_sensitive_content,
                    160,
                    &self.redactor,
                );
                tracing::info!(
                    tool = tool.tool_name(),
                    summary = %summary_preview,
                    "batch step high-risk confirmation requested"
                );
                let confirmation = Arc::clone(&self.confirmation);
                let tool_name = tool.tool_name().to_owned();
                let confirm_future = confirmation.confirm(&tool_name, &summary);
                tokio::pin!(confirm_future);
                let approved = {
                    let user_abort = self.abort_signal.clone();
                    tokio::select! {
                        biased;
                        _ = user_abort.cancelled() => None,
                        approved = &mut confirm_future => Some(approved),
                    }
                };
                let Some(approved) = approved else {
                    self.handle_abort("user_abort_during_confirmation").await?;
                    return Ok(ToolOutcome::Aborted);
                };
                if !approved {
                    self.send_overlay(OverlayCommand::Clear);
                    self.metrics.record_confirmation(false);
                    if let Some(writer) = &self.telemetry {
                        if let Some(turn_id) = self.current_turn_id {
                            writer.write_safety_decision(
                                &self.session_id,
                                turn_id,
                                tool.tool_name(),
                                &format!("L{risk_level}"),
                                "rejected",
                            );
                        }
                    }
                    let mut rejected_steps = step_results.clone();
                    rejected_steps.push(json!({
                        "step": index + 1,
                        "op": step.op_name(),
                        "ok": false,
                        "summary": step.summary(),
                        "output": {"ok": false, "code": "user_rejected"},
                    }));
                    let final_window = self.executor.foreground_window_info().await;
                    let output = json!({
                        "ok": false,
                        "partial": true,
                        "goal": goal.unwrap_or(""),
                        "completed_steps": completed_steps,
                        "total_steps": total_steps,
                        "stopped_at_step": index + 1,
                        "stopped_reason": "user_rejected",
                        "code": "user_rejected",
                        "message": "User rejected this high-risk operation.",
                        "foreground_window": Self::batch_foreground_brief(final_window.as_ref()),
                        "steps": rejected_steps,
                    });
                    let elapsed = elapsed_ms(started);
                    self.metrics
                        .record_tool_exec("desktop_batch", false, elapsed, false, false);
                    if let Some(writer) = &self.telemetry {
                        if let Some(turn_id) = self.current_turn_id {
                            writer.write_tool_exec(
                                &self.session_id,
                                turn_id,
                                Some(action_id.get()),
                                "desktop_batch",
                                &request.call_id,
                                false,
                                elapsed,
                                Some("user_rejected"),
                                None,
                            );
                        }
                    }
                    self.event_bus.publish(RuntimeEvent::ToolFinished {
                        action_id,
                        call_id: request.call_id.clone(),
                        tool_name: "desktop_batch".to_owned(),
                        success: false,
                        elapsed_ms: elapsed,
                    });
                    self.note_tool_outcome_for_thinking(false);
                    self.finish_turn_ended_cleanup().await;
                    self.send_function_output(&request.call_id, output.to_string(), false)
                        .await?;
                    self.transition_to(SessionState::Listening)?;
                    return Ok(ToolOutcome::TurnEnded);
                }
                self.metrics.record_confirmation(true);
                if let Some(writer) = &self.telemetry {
                    if let Some(turn_id) = self.current_turn_id {
                        writer.write_safety_decision(
                            &self.session_id,
                            turn_id,
                            tool.tool_name(),
                            &format!("L{risk_level}"),
                            "approved",
                        );
                    }
                }
                *kill_token = self.arm_round()?;
                if self.privacy_blocked_now().await {
                    self.send_overlay(OverlayCommand::Clear);
                    stopped_reason = Some("privacy_paused");
                    stopped_at_step = Some(index + 1);
                    break;
                }
                let fresh_window = self.executor.foreground_window_info().await;
                if stop_on_window_change {
                    if let Some(dialog) = apply_batch_drift_guard(
                        &mut expected_hwnd,
                        &mut expected_pid,
                        &mut seen_same_process_hwnds,
                        &mut expect_window_change,
                        &mut expect_window_change_until,
                        fresh_window.as_ref(),
                        false,
                    ) {
                        self.send_overlay(OverlayCommand::Clear);
                        same_process_dialog = dialog;
                        stopped_reason = Some("foreground_window_changed");
                        stopped_at_step = Some(index + 1);
                        break;
                    }
                }
                foreground_for_localize =
                    fresh_window.map(|window| (window.title, window.process_name));
            }

            let localization = match self
                .localize_call(&tool, &*kill_token, foreground_for_localize.as_ref())
                .await?
            {
                CallLocalizationOutcome::Proceed(localization) => localization,
                CallLocalizationOutcome::Aborted => return Ok(ToolOutcome::Aborted),
            };
            if let Some(failure) = localization.failure {
                let outcome = self
                    .executor
                    .execute_localization_failure(
                        action_id,
                        &tool,
                        &failure.code,
                        &failure.message,
                        failure.uia_trace.clone(),
                    )
                    .await;
                self.record_batch_step_observation(
                    &tool,
                    &outcome,
                    action_id,
                    &request.call_id,
                    false,
                );
                step_results.push(json!({
                    "step": index + 1,
                    "op": step.op_name(),
                    "ok": false,
                    "summary": step.summary(),
                    "output": outcome.output,
                }));
                stopped_reason = Some("step_failed");
                stopped_at_step = Some(index + 1);
                last_error_code = outcome.error_code.or(Some(failure.code));
                break;
            }
            self.ensure_batch_state(SessionState::Acting)?;
            let glide_eligible = self.overlay.is_some()
                && !self.executor.is_dry_run()
                && localization.failure.is_none()
                && localization.resolved.is_some()
                && matches!(
                    tool,
                    DesktopToolCall::DesktopClick { .. }
                        | DesktopToolCall::DesktopType {
                            target: Some(_),
                            ..
                        }
                        | DesktopToolCall::DesktopScroll { .. }
                );
            if glide_eligible {
                if let Some(resolved) = localization.resolved.as_ref() {
                    if !self
                        .emit_cursor_glide_for_point(
                            resolved.point,
                            BATCH_CURSOR_GLIDE_MS,
                            BATCH_CURSOR_HOLD_MS,
                            &*kill_token,
                        )
                        .await?
                    {
                        return Ok(ToolOutcome::Aborted);
                    }
                }
            }
            let step_action_seq = if modifies_screen(&tool) {
                self.stamp_action_seq()
            } else {
                0
            };
            let execution = {
                let executor = Arc::clone(&self.executor);
                let tool_clone = tool.clone();
                let resolved_clone = localization.resolved.clone();
                async move {
                    executor
                        .execute_resolved(action_id, &tool_clone, resolved_clone)
                        .await
                }
            };
            tokio::pin!(execution);
            let outcome = {
                let kill = kill_token.clone();
                let user_abort = self.abort_signal.clone();
                tokio::select! {
                    biased;
                    _ = kill.cancelled() => None,
                    _ = user_abort.cancelled() => None,
                    outcome = &mut execution => Some(outcome),
                }
            };
            let Some(outcome) = outcome else {
                self.handle_abort("kill_switch_during_batch_step").await?;
                return Ok(ToolOutcome::Aborted);
            };
            self.record_batch_step_observation(&tool, &outcome, action_id, &request.call_id, false);
            let mut output_value = outcome.output.clone();
            if matches!(tool, DesktopToolCall::DesktopClick { .. })
                && outcome.success
                && self.record_click_stagnation(&mut output_value)
            {
                self.next_turn_needs_thinking = true;
            }
            step_results.push(json!({
                "step": index + 1,
                "op": step.op_name(),
                "ok": outcome.success,
                "summary": step.summary(),
                "output": output_value,
            }));
            if outcome.success {
                executed_write = true;
                if step_action_seq > 0 {
                    final_action_seq = step_action_seq;
                }
                completed_steps += 1;
                if matches!(
                    step,
                    DesktopBatchStep::OpenApp { .. } | DesktopBatchStep::FocusWindow { .. }
                ) {
                    let refreshed = self.executor.foreground_window_info().await;
                    expected_hwnd = refreshed.as_ref().map(|window| window.hwnd);
                    expected_pid = refreshed.as_ref().map(|window| window.pid);
                    seen_same_process_hwnds.clear();
                    if let Some(window) = refreshed.as_ref() {
                        seen_same_process_hwnds.insert(window.hwnd);
                    }
                    expect_window_change = matches!(step, DesktopBatchStep::OpenApp { .. });
                    expect_window_change_until = if expect_window_change {
                        Some(Instant::now() + Duration::from_secs(3))
                    } else {
                        None
                    };
                }
                let next_is_non_wait = steps
                    .get(index + 1)
                    .is_some_and(|next| !matches!(next, DesktopBatchStep::Wait { .. }));
                if next_is_non_wait {
                    let kill = kill_token.clone();
                    let user_abort = self.abort_signal.clone();
                    tokio::select! {
                        biased;
                        _ = kill.cancelled() => {
                            self.handle_abort("kill_switch_during_batch_delay").await?;
                            return Ok(ToolOutcome::Aborted);
                        }
                        _ = user_abort.cancelled() => {
                            self.handle_abort("user_abort_during_batch_delay").await?;
                            return Ok(ToolOutcome::Aborted);
                        }
                        _ = tokio::time::sleep(Duration::from_millis(BATCH_DEFAULT_STEP_DELAY_MS)) => {}
                    }
                }
            } else {
                stopped_reason = Some("step_failed");
                stopped_at_step = Some(index + 1);
                last_error_code = outcome
                    .error_code
                    .clone()
                    .or_else(|| {
                        output_value
                            .get("code")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .or_else(|| Some("step_failed".to_owned()));
                break;
            }
        }

        let was_guide_only = stopped_reason == Some("guide_only");
        if matches!(
            stopped_reason,
            Some("foreground_window_changed" | "step_failed" | "privacy_paused")
        ) {
            self.next_turn_needs_thinking = true;
        }
        let final_window = self.executor.foreground_window_info().await;
        if let Some(window) = final_window.as_ref() {
            if !window.process_name.trim().is_empty() {
                self.active_foreground_process = Some(window.process_name.clone());
            }
        }
        let partial = stopped_reason.is_some() || completed_steps < total_steps;
        let ok = !partial;
        let mut output = json!({
            "ok": ok,
            "partial": partial,
            "goal": goal.unwrap_or(""),
            "completed_steps": completed_steps,
            "total_steps": total_steps,
            "stopped_at_step": stopped_at_step,
            "stopped_reason": stopped_reason,
            "same_process_dialog": same_process_dialog,
            "foreground_window": Self::batch_foreground_brief(final_window.as_ref()),
            "steps": step_results,
        });
        if was_guide_only {
            output["guide_only"] = json!(true);
            output["message"] = json!(
                "Guide mode never executes actions; provide step-by-step guidance to the user."
            );
        }
        if let Some(code) = last_error_code.as_deref() {
            output["error_code"] = json!(code);
        }
        let elapsed = elapsed_ms(started);
        self.metrics
            .record_tool_exec("desktop_batch", ok, elapsed, false, false);
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                let error_code =
                    last_error_code
                        .as_deref()
                        .or(if ok { None } else { stopped_reason });
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    "desktop_batch",
                    &request.call_id,
                    ok,
                    elapsed,
                    error_code,
                    None,
                );
            }
        }
        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: "desktop_batch".to_owned(),
            success: ok,
            elapsed_ms: elapsed,
        });
        self.note_tool_outcome_for_thinking(ok);

        if executed_write {
            self.ensure_batch_state(SessionState::Acting)?;
            if !self
                .finish_batch_frame_verification(final_action_seq, &*kill_token)
                .await?
            {
                return Ok(ToolOutcome::Aborted);
            }
            self.send_function_output(&request.call_id, output.to_string(), true)
                .await?;
            self.transition_to(SessionState::Thinking)?;
        } else {
            self.ensure_batch_state(SessionState::Acting)?;
            self.send_function_output(&request.call_id, output.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
        }
        Ok(ToolOutcome::Continue)
    }

    async fn emit_cursor_glide_for_point(
        &mut self,
        point: PhysicalPoint,
        duration_ms: u64,
        hold_ms: u64,
        kill_token: &CancellationToken,
    ) -> Result<bool, EngineError> {
        if self.overlay.is_none() || self.executor.is_dry_run() {
            return Ok(true);
        }
        let from = current_cursor_position().ok();
        self.send_overlay(OverlayCommand::MoveCursor {
            from,
            to: point,
            duration_ms,
            hold_ms,
        });
        let glide_delay = if duration_ms == CURSOR_GLIDE_DURATION_MS {
            self.cursor_glide_delay_ms
        } else {
            duration_ms
        };
        if glide_delay == 0 {
            return Ok(true);
        }
        let kill = kill_token.clone();
        let user_abort = self.abort_signal.clone();
        tokio::select! {
            biased;
            _ = kill.cancelled() => {
                self.handle_abort("kill_switch_during_cursor_glide").await?;
                Ok(false)
            }
            _ = user_abort.cancelled() => {
                self.handle_abort("user_abort_during_cursor_glide").await?;
                Ok(false)
            }
            _ = tokio::time::sleep(Duration::from_millis(glide_delay)) => Ok(true),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_and_report(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        call: &DesktopToolCall,
        kill_token: &CancellationToken,
        resolved_target: Option<ResolvedTarget>,
        localization_failure: Option<LocalizationFailure>,
    ) -> Result<Option<ToolExecutionOutcome>, EngineError> {
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: call.tool_name().to_owned(),
        });
        let modifies_screen = modifies_screen(call);
        let mut action_seq = 0u64;
        let glide_eligible = localization_failure.is_none()
            && resolved_target.is_some()
            && matches!(
                call,
                DesktopToolCall::DesktopClick { .. }
                    | DesktopToolCall::DesktopType {
                        target: Some(_),
                        ..
                    }
                    | DesktopToolCall::DesktopScroll { .. }
            );
        if glide_eligible {
            if let Some(resolved) = resolved_target.as_ref() {
                if !self
                    .emit_cursor_glide_for_point(
                        resolved.point,
                        CURSOR_GLIDE_DURATION_MS,
                        CURSOR_HOLD_MS,
                        kill_token,
                    )
                    .await?
                {
                    return Ok(None);
                }
            }
        }
        // Stamp the action generation only after any cursor glide wait has
        // completed, immediately before the real desktop action executes.
        if modifies_screen {
            if let Some(signals) = &self.capture_signals {
                self.next_action_seq = self.next_action_seq.saturating_add(1).max(1);
                action_seq = self.next_action_seq;
                signals
                    .action_epoch_ms
                    .store(now_epoch_ms(), Ordering::Release);
                signals.action_seq.store(action_seq, Ordering::Release);
            }
        }
        let outcome = {
            let executor = Arc::clone(&self.executor);
            let kill = kill_token.clone();
            let user_abort = self.abort_signal.clone();
            let call_clone = call.clone();
            let resolved_clone = resolved_target.clone();
            let failure_clone = localization_failure.clone();
            let execution = async {
                if let Some(failure) = failure_clone.as_ref() {
                    executor
                        .execute_localization_failure(
                            action_id,
                            &call_clone,
                            &failure.code,
                            &failure.message,
                            failure.uia_trace.clone(),
                        )
                        .await
                } else {
                    executor
                        .execute_resolved(action_id, &call_clone, resolved_clone)
                        .await
                }
            };
            tokio::pin!(execution);
            tokio::select! {
                biased;
                _ = kill.cancelled() => None,
                _ = user_abort.cancelled() => None,
                outcome = &mut execution => Some(outcome),
            }
        };
        let Some(outcome) = outcome else {
            self.handle_abort("kill_switch_during_tool").await?;
            return Ok(None);
        };

        let elevation_required = outcome.error_code.as_deref() == Some("elevation_required");
        let shell_timeout = outcome.error_code.as_deref() == Some("shell_timeout");
        self.metrics.record_tool_exec(
            call.tool_name(),
            outcome.success,
            outcome.elapsed_ms,
            elevation_required,
            shell_timeout,
        );
        if let Some(source) = outcome.localization_source {
            self.metrics.record_localization_source(source);
        }
        if let Some(uia_elapsed) = outcome.uia_elapsed_ms {
            self.metrics.record_uia_call(
                uia_elapsed,
                u64::try_from(outcome.uia_visited_nodes.unwrap_or(0)).unwrap_or(u64::MAX),
                outcome.uia_truncated,
                outcome.uia_timed_out,
            );
        }
        if matches!(call.tool_name(), "system_clipboard" | "desktop_type") {
            self.metrics
                .record_clipboard_retry_count(dive_windows::clipboard_retry_count());
        }
        if let Some(writer) = &self.telemetry {
            if let Some(turn_id) = self.current_turn_id {
                writer.write_tool_exec(
                    &self.session_id,
                    turn_id,
                    Some(action_id.get()),
                    call.tool_name(),
                    &request.call_id,
                    outcome.success,
                    outcome.elapsed_ms,
                    outcome.error_code.as_deref(),
                    outcome.localization_source.map(LocalizationSource::as_str),
                );
            }
        }

        self.note_tool_outcome_for_thinking(outcome.success);
        if outcome.success && call.tool_name() == "system_open_app" {
            let foreground = self.executor.foreground_window_context().await;
            self.note_foreground_process(foreground.as_ref());
        }
        if call.tool_name() == "desktop_focus_window" {
            if let Some(process) = outcome
                .output
                .get("window")
                .and_then(|window| window.get("process_name"))
                .and_then(serde_json::Value::as_str)
            {
                if !process.trim().is_empty() {
                    self.active_foreground_process = Some(process.to_owned());
                }
            }
        }
        let mut output_value = outcome.output.clone();
        if call.tool_name() == "desktop_click" {
            if outcome.success {
                if self.record_click_stagnation(&mut output_value) {
                    self.next_turn_needs_thinking = true;
                }
            } else {
                self.recent_click_points.clear();
            }
        } else {
            self.recent_click_points.clear();
        }

        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: call.tool_name().to_owned(),
            success: outcome.success,
            elapsed_ms: outcome.elapsed_ms,
        });
        if modifies_screen {
            let action_finished_ms = now_epoch_ms();
            self.transition_to(SessionState::Verifying)?;
            if self.frame_refresh.is_some() {
                if self.capture_signals.is_some() {
                    let timeout = if self.verify_delay_ms > 0 {
                        self.verify_delay_ms.max(250).saturating_add(120)
                    } else {
                        0
                    };
                    let first = self
                        .request_frame_refresh(
                            false,
                            timeout,
                            action_seq,
                            action_finished_ms,
                            80,
                            220,
                            kill_token,
                        )
                        .await?;
                    if first == RefreshOutcome::Aborted {
                        return Ok(None);
                    }
                    if first == RefreshOutcome::NeedsFallback {
                        let fallback = self
                            .request_frame_refresh(
                                true,
                                200,
                                action_seq,
                                action_finished_ms,
                                0,
                                0,
                                kill_token,
                            )
                            .await?;
                        if fallback == RefreshOutcome::Aborted {
                            return Ok(None);
                        }
                    }
                } else {
                    let first_timeout = if self.verify_delay_ms > 0 {
                        self.verify_delay_ms.saturating_add(120)
                    } else {
                        0
                    };
                    let first = self
                        .request_frame_refresh(false, first_timeout, 0, 0, 0, 0, kill_token)
                        .await?;
                    if first == RefreshOutcome::Aborted {
                        return Ok(None);
                    }
                    if matches!(
                        first,
                        RefreshOutcome::TimedOut | RefreshOutcome::NeedsFallback
                    ) {
                        let fallback = self
                            .request_frame_refresh(true, 200, 0, 0, 0, 0, kill_token)
                            .await?;
                        if fallback == RefreshOutcome::Aborted {
                            return Ok(None);
                        }
                    }
                }
            }
            self.send_function_output(&request.call_id, output_value.to_string(), true)
                .await?;
            self.transition_to(SessionState::Thinking)?;
        } else {
            self.send_function_output(&request.call_id, output_value.to_string(), true)
                .await?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
        }
        Ok(Some(outcome))
    }

    fn is_privacy_paused(&self) -> bool {
        self.capture_signals
            .as_ref()
            .is_some_and(|signals| signals.privacy_paused.load(Ordering::Acquire))
    }

    async fn privacy_blocked_now(&self) -> bool {
        if self.is_privacy_paused() {
            return true;
        }
        let Some(filter) = &self.privacy_filter else {
            return false;
        };
        let Some((title, process)) = self.executor.foreground_window_context().await else {
            return false;
        };
        filter.check(&title, &process).is_some()
    }

    async fn handle_abort(&mut self, reason: &str) -> Result<(), EngineError> {
        self.send_overlay(OverlayCommand::Clear);
        if let Some(paused) = &self.frame_paused {
            paused.store(true, Ordering::Release);
        }
        let abort_info = self
            .kill_switch
            .as_ref()
            .and_then(|switch| switch.abort_info());
        let (abort_source, abort_latency_ms) = match abort_info {
            Some(info) => {
                let latency = info
                    .triggered_at_ms
                    .map(|triggered| now_epoch_ms().saturating_sub(triggered));
                (info.source, latency)
            }
            None => (reason.to_owned(), None),
        };
        self.metrics.record_abort(&abort_source, abort_latency_ms);
        self.metrics.record_cancel();
        if let Some(writer) = &self.telemetry {
            writer.write_kill_switch_abort(
                &self.session_id,
                self.current_turn_id,
                &abort_source,
                reason,
                abort_latency_ms,
            );
        }
        if self.provider_has_pending_request_options {
            let _ = self
                .sender
                .set_next_request_options(NextRequestOptions::default())
                .await;
            self.provider_has_pending_request_options = false;
        }
        self.pending_extra_images.clear();
        let _ = self.sender.cancel_response().await;
        self.provider_has_pending_request_options = false;
        self.pending_request_thinking = false;
        self.pending_request_disable_tools = false;
        if self.state.state().is_active() {
            let _ = self.transition_to(SessionState::Aborted);
        }
        if self.state.state() == SessionState::Aborted {
            let _ = self.transition_to(SessionState::Listening);
        }
        self.event_bus.publish(RuntimeEvent::Aborted {
            reason: reason.to_owned(),
        });
        if let Some(switch) = self.kill_switch.as_ref() {
            switch.disarm();
        }
        self.rebuild_kill_switch()?;
        Ok(())
    }

    /// Gracefully stop frame pushing, close the realtime connection and release
    /// kill-switch resources.
    pub async fn shutdown(mut self) -> Result<(), EngineError> {
        self.shutdown_token.cancel();
        if let Some(handle) = self.frame_task.take() {
            let _ = handle.await;
        }
        if self.state.state().is_active() {
            let _ = self.transition_to(SessionState::Aborted);
            let _ = self.transition_to(SessionState::Listening);
        }
        if self.state.state() == SessionState::Listening {
            let _ = self.transition_to(SessionState::Idle);
        }
        self.event_bus.publish(RuntimeEvent::SessionStopped);
        self.send_overlay(OverlayCommand::Clear);
        if let Some(overlay) = self.overlay.take() {
            overlay.shutdown();
        }
        let _ = self.sender.close().await;
        if let Some(switch) = self.kill_switch.take() {
            switch.disarm();
            switch.stop();
        }
        if let Some(writer) = &self.telemetry {
            let elapsed_ms = elapsed_ms(self.session_started);
            let snapshot = self.metrics.snapshot();
            writer.write_session_summary(&self.session_id, elapsed_ms, &snapshot);
            writer.flush();
        }
        let _ = self.state();
        Ok(())
    }
}

impl Drop for SessionEngine {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.frame_task.take() {
            handle.abort();
        }
        if let Some(switch) = self.kill_switch.take() {
            switch.disarm();
            switch.stop();
        }
        if let Some(overlay) = self.overlay.take() {
            let _ = overlay.send(OverlayCommand::Clear);
            overlay.shutdown();
        }
    }
}

async fn foreground_privacy_match(
    executor: &Arc<DesktopToolExecutor>,
    privacy_filter: Option<&Arc<PrivacyFilter>>,
) -> Option<String> {
    let filter = privacy_filter?;
    if filter.is_empty() {
        return None;
    }
    let foreground = executor.foreground_window_context().await?;
    filter
        .check(&foreground.0, &foreground.1)
        .map(|matched| matched.pattern)
}

#[allow(clippy::too_many_arguments)]
fn mark_privacy_paused(
    privacy_paused: &mut bool,
    pattern: &str,
    cached: &mut Option<Vec<u8>>,
    latest_fallback: &LatestStreamFallback,
    high_res_frame: Option<&Arc<dyn HighResFrameSource>>,
    capture_signals: Option<&CaptureSignals>,
    event_bus: &EventBus,
    delivered: &mut DeliveredFrameState,
) {
    if !*privacy_paused {
        *privacy_paused = true;
        tracing::warn!(pattern = %pattern, "privacy window detected; pausing screen frame upload");
        event_bus.publish(RuntimeEvent::PrivacyPauseChanged {
            paused: true,
            reason: "privacy window matched".to_owned(),
        });
    }
    if let Some(signals) = capture_signals {
        signals.privacy_paused.store(true, Ordering::Release);
    }
    *cached = None;
    if let Ok(mut slot) = latest_fallback.lock() {
        *slot = None;
    }
    if let Some(source) = high_res_frame {
        source.clear();
    }
    *delivered = DeliveredFrameState::default();
}

fn mark_privacy_cleared(
    privacy_paused: &mut bool,
    capture_signals: Option<&CaptureSignals>,
    event_bus: &EventBus,
) {
    if let Some(signals) = capture_signals {
        signals.privacy_paused.store(false, Ordering::Release);
    }
    if *privacy_paused {
        *privacy_paused = false;
        tracing::warn!("privacy window cleared; resuming screen frame upload");
        event_bus.publish(RuntimeEvent::PrivacyPauseChanged {
            paused: false,
            reason: "privacy window cleared".to_owned(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver_clean_frame(
    sender: &RealtimeSender,
    data: &[u8],
    tag: u64,
    cached: &mut Option<Vec<u8>>,
    latest_fallback: &LatestStreamFallback,
    metrics: &Arc<MetricsRegistry>,
    width: u32,
    height: u32,
    last_sent_image_dims: &Arc<AtomicU64>,
    delivered: &mut DeliveredFrameState,
) {
    *cached = Some(data.to_vec());
    let (dim_w, dim_h) = dive_core::jpeg_dimensions(data).unwrap_or((width, height));
    let packed = (u64::from(dim_w) << 32) | u64::from(dim_h);
    last_sent_image_dims.store(packed, Ordering::Release);
    if let Ok(mut slot) = latest_fallback.try_lock() {
        *slot = Some((data.to_vec(), dim_w, dim_h));
    }
    if sender.send_image_jpeg(data.to_vec()).await.is_ok() {
        metrics.record_image_sent();
        metrics.record_capture_pushed();
        delivered.action_seq = tag;
        delivered.at_ms = now_epoch_ms();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_frame_push_task(
    mut frames: LatestFrameReceiver,
    sender: RealtimeSender,
    shutdown: CancellationToken,
    mut refresh_rx: tokio::sync::mpsc::Receiver<FrameRefreshRequest>,
    paused: Arc<AtomicBool>,
    metrics: Arc<MetricsRegistry>,
    executor: Arc<DesktopToolExecutor>,
    privacy_filter: Option<Arc<PrivacyFilter>>,
    event_bus: EventBus,
    latest_fallback: LatestStreamFallback,
    capture_signals: Option<CaptureSignals>,
    high_res_frame: Option<Arc<dyn HighResFrameSource>>,
    last_sent_image_dims: Arc<AtomicU64>,
    stream_max_width: u32,
    jpeg_quality: u8,
) {
    let mut cached: Option<Vec<u8>> = None;
    let mut privacy_paused = false;
    let mut delivered = DeliveredFrameState::default();
    let mut poll_ticker = tokio::time::interval(Duration::from_millis(500));
    poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    poll_ticker.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = poll_ticker.tick(), if privacy_paused => {
                if foreground_privacy_match(&executor, privacy_filter.as_ref()).await.is_none() {
                    if let Some(signals) = &capture_signals {
                        signals.privacy_paused.store(false, Ordering::Release);
                    }
                }
            }
            latest = frames.recv_latest_with_tag() => {
                match latest {
                    Some((frame, tag)) => {
                        if let Some(signals) = &capture_signals {
                            let active_seq = signals.action_seq.load(Ordering::Acquire);
                            if active_seq > 0 && tag < active_seq {
                                continue;
                            }
                        }
                        if frame.format == FrameFormat::Jpeg {
                            if let Some(pattern) = foreground_privacy_match(&executor, privacy_filter.as_ref()).await {
                                mark_privacy_paused(
                                    &mut privacy_paused,
                                    &pattern,
                                    &mut cached,
                                    &latest_fallback,
                                    high_res_frame.as_ref(),
                                    capture_signals.as_ref(),
                                    &event_bus,
                                    &mut delivered,
                                );
                                continue;
                            }
                            mark_privacy_cleared(&mut privacy_paused, capture_signals.as_ref(), &event_bus);
                            if !paused.load(Ordering::Acquire) {
                                deliver_clean_frame(
                                    &sender,
                                    &frame.data,
                                    tag,
                                    &mut cached,
                                    &latest_fallback,
                                    &metrics,
                                    frame.bounds.width,
                                    frame.bounds.height,
                                    &last_sent_image_dims,
                                    &mut delivered,
                                )
                                .await;
                            } else {
                                cached = Some(frame.data.clone());
                                if let Ok(mut slot) = latest_fallback.try_lock() {
                                    *slot = Some((
                                        frame.data.clone(),
                                        frame.bounds.width,
                                        frame.bounds.height,
                                    ));
                                }
                            }
                        }
                    }
                    None => break,
                }
            }
            request = refresh_rx.recv() => {
                let Some(FrameRefreshRequest {
                    min_action_seq,
                    action_finished_ms,
                    timeout,
                    settle,
                    max_settle,
                    reply,
                }) = request
                else {
                    break;
                };
                if min_action_seq > 0
                    && delivered.action_seq >= min_action_seq
                    && delivered.at_ms >= action_finished_ms
                {
                    let _ = reply.send(FrameRefreshReply::Fresh);
                    continue;
                }
                let deadline = tokio::time::sleep(timeout);
                tokio::pin!(deadline);
                let mut effect_poll = tokio::time::interval(Duration::from_millis(20));
                effect_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut fresh = false;
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            let _ = reply.send(FrameRefreshReply::TimedOut);
                            return;
                        }
                        _ = &mut deadline => break,
                        latest = frames.recv_latest_for_min_tag(min_action_seq) => {
                            match latest {
                                Some((frame, tag)) => {
                                    if frame.format == FrameFormat::Jpeg {
                                        if let Some(pattern) = foreground_privacy_match(&executor, privacy_filter.as_ref()).await {
                                            mark_privacy_paused(
                                                &mut privacy_paused,
                                                &pattern,
                                                &mut cached,
                                                &latest_fallback,
                                                high_res_frame.as_ref(),
                                                capture_signals.as_ref(),
                                                &event_bus,
                                                &mut delivered,
                                            );
                                            fresh = false;
                                            break;
                                        }
                                        mark_privacy_cleared(&mut privacy_paused, capture_signals.as_ref(), &event_bus);
                                        if !paused.load(Ordering::Acquire) {
                                            deliver_clean_frame(
                                                &sender,
                                                &frame.data,
                                                tag,
                                                &mut cached,
                                                &latest_fallback,
                                                &metrics,
                                                frame.bounds.width,
                                                frame.bounds.height,
                                                &last_sent_image_dims,
                                                &mut delivered,
                                            )
                                            .await;
                                        } else {
                                            cached = Some(frame.data.clone());
                                            if let Ok(mut slot) = latest_fallback.try_lock() {
                                                *slot = Some((
                                                    frame.data.clone(),
                                                    frame.bounds.width,
                                                    frame.bounds.height,
                                                ));
                                            }
                                        }
                                        fresh = true;
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                        _ = effect_poll.tick(), if min_action_seq > 0 && high_res_frame.is_some() => {
                            let Some(signals) = capture_signals.as_ref() else {
                                continue;
                            };
                            let effect_seq = signals.last_effect_action_seq.load(Ordering::Acquire);
                            if effect_seq < min_action_seq {
                                continue;
                            }
                            let now_ms = now_epoch_ms();
                            let settle_ms = u64::try_from(settle.as_millis()).unwrap_or(u64::MAX);
                            let max_settle_ms = u64::try_from(max_settle.as_millis()).unwrap_or(u64::MAX);
                            let last_effect_ms = signals.last_effect_ms.load(Ordering::Acquire);
                            let first_effect_ms = signals.first_effect_ms.load(Ordering::Acquire);
                            let settled = (last_effect_ms > 0
                                && now_ms >= last_effect_ms.saturating_add(settle_ms))
                                || (first_effect_ms > 0
                                    && now_ms
                                        >= first_effect_ms.saturating_add(max_settle_ms));
                            if !settled {
                                continue;
                            }
                            if let Some(pattern) = foreground_privacy_match(&executor, privacy_filter.as_ref()).await {
                                mark_privacy_paused(
                                    &mut privacy_paused,
                                    &pattern,
                                    &mut cached,
                                    &latest_fallback,
                                    high_res_frame.as_ref(),
                                    capture_signals.as_ref(),
                                    &event_bus,
                                    &mut delivered,
                                );
                                fresh = false;
                                break;
                            }
                            mark_privacy_cleared(&mut privacy_paused, capture_signals.as_ref(), &event_bus);
                            let Some(source) = high_res_frame.clone() else {
                                break;
                            };
                            let options = EncodeOptions {
                                max_width: stream_max_width.max(1),
                                jpeg_quality: jpeg_quality.clamp(1, 100),
                            };
                            let joined = tokio::task::spawn_blocking(move || source.encode_latest(options)).await;
                            match joined {
                                Ok(Ok(Some(encoded))) => {
                                    if !paused.load(Ordering::Acquire) {
                                        deliver_clean_frame(
                                            &sender,
                                            &encoded.frame.data,
                                            min_action_seq,
                                            &mut cached,
                                            &latest_fallback,
                                            &metrics,
                                            encoded.target_width,
                                            encoded.target_height,
                                            &last_sent_image_dims,
                                            &mut delivered,
                                        )
                                        .await;
                                    } else {
                                        cached = Some(encoded.frame.data.clone());
                                        if let Ok(mut slot) = latest_fallback.try_lock() {
                                            *slot = Some((
                                                encoded.frame.data.clone(),
                                                encoded.target_width,
                                                encoded.target_height,
                                            ));
                                        }
                                    }
                                    fresh = true;
                                }
                                Ok(Ok(None)) => {
                                    tracing::warn!("settled verification frame unavailable from high-res cache");
                                }
                                Ok(Err(error)) => {
                                    tracing::warn!(%error, "settled verification frame encode failed");
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "settled verification frame task failed");
                                }
                            }
                            break;
                        }
                    }
                }
                let reply_value = if fresh {
                    FrameRefreshReply::Fresh
                } else if min_action_seq > 0
                    && (cached.is_none()
                        || (delivered.action_seq == min_action_seq
                            && delivered.at_ms < action_finished_ms))
                {
                    FrameRefreshReply::NeedsFallback
                } else {
                    FrameRefreshReply::TimedOut
                };
                let _ = reply.send(reply_value);
            }
        }
    }
}

pub(crate) fn apply_batch_drift_guard(
    expected_hwnd: &mut Option<isize>,
    expected_pid: &mut Option<u32>,
    seen_same_process_hwnds: &mut HashSet<isize>,
    expect_window_change: &mut bool,
    expect_window_change_until: &mut Option<Instant>,
    current: Option<&WindowInfo>,
    is_wait_step: bool,
) -> Option<bool> {
    let current = current?;
    if current.pid == std::process::id() {
        return None;
    }
    if *expect_window_change
        && expect_window_change_until.is_some_and(|deadline| Instant::now() >= deadline)
    {
        *expect_window_change = false;
        *expect_window_change_until = None;
    }
    if expected_hwnd.is_none() {
        *expected_hwnd = Some(current.hwnd);
        *expected_pid = Some(current.pid);
        seen_same_process_hwnds.insert(current.hwnd);
        return None;
    }
    if Some(current.hwnd) == *expected_hwnd {
        if *expect_window_change && !is_wait_step {
            *expect_window_change = false;
            *expect_window_change_until = None;
        }
        return None;
    }
    if *expect_window_change {
        // OpenApp async activation grace: rebaseline to the newly active window.
        *expected_hwnd = Some(current.hwnd);
        *expected_pid = Some(current.pid);
        *expect_window_change = false;
        *expect_window_change_until = None;
        seen_same_process_hwnds.clear();
        seen_same_process_hwnds.insert(current.hwnd);
        return None;
    }
    let same_process = expected_pid.is_some_and(|pid| current.pid == pid);
    if !same_process {
        return Some(false);
    }
    if seen_same_process_hwnds.contains(&current.hwnd) || current.title.trim().is_empty() {
        // Returning to a known same-process window (e.g. closing an Esc menu)
        // or an untitled same-process popup/menu is not cross-app drift.
        *expected_hwnd = Some(current.hwnd);
        seen_same_process_hwnds.insert(current.hwnd);
        return None;
    }
    Some(true)
}

const PPT_EDIT_HINT: &str = "改动已实时生效在当前 PowerPoint 窗口中（支持 Ctrl+Z 撤销），请结合最新屏幕截图检查视觉排版、字体对比度与元素对齐，如有瑕疵可再调一次 ppt_edit_slide 精修。";
const PPT_EDIT_FAILED_HINT: &str =
    "本次操作未生效，请检查 results 中的错误信息与 slide 对象树并修正参数后重试 ppt_edit_slide。";

fn ppt_error_code(error: &WindowsError) -> &'static str {
    if is_ppt_unavailable_error(error) {
        "ppt_unavailable"
    } else {
        "ppt_error"
    }
}

fn ppt_privacy_paused_output(surface: &str) -> serde_json::Value {
    json!({
        "ok": false,
        "code": "privacy_paused",
        "message": format!("Foreground window matches privacy filter; {surface} is blocked."),
    })
}

fn privacy_paused_tool_output() -> (bool, serde_json::Value, Option<&'static str>) {
    (
        false,
        json!({
            "ok": false,
            "code": "privacy_paused",
            "message": "Foreground window matches privacy filter; UIA/zoom tool output is blocked.",
        }),
        Some("privacy_paused"),
    )
}

fn image_region_to_physical_rect(
    region: [f64; 4],
    image_dims: (u32, u32),
    monitor: MonitorRect,
) -> Option<MonitorRect> {
    if monitor.width == 0 || monitor.height == 0 {
        return None;
    }
    let (image_width, image_height) = if image_dims.0 == 0 || image_dims.1 == 0 {
        (monitor.width, monitor.height)
    } else {
        image_dims
    };
    if image_width == 0 || image_height == 0 {
        return None;
    }
    let map_x = |value: f64| -> i64 {
        let clamped = value.clamp(0.0, f64::from(image_width));
        let raw = f64::from(monitor.origin_x)
            + clamped * f64::from(monitor.width) / f64::from(image_width);
        let min = i64::from(monitor.origin_x);
        let max = min + i64::from(monitor.width);
        (raw.round() as i64).clamp(min, max)
    };
    let map_y = |value: f64| -> i64 {
        let clamped = value.clamp(0.0, f64::from(image_height));
        let raw = f64::from(monitor.origin_y)
            + clamped * f64::from(monitor.height) / f64::from(image_height);
        let min = i64::from(monitor.origin_y);
        let max = min + i64::from(monitor.height);
        (raw.round() as i64).clamp(min, max)
    };
    let left = map_x(region[0]);
    let top = map_y(region[1]);
    let right = map_x(region[2]);
    let bottom = map_y(region[3]);
    if right <= left || bottom <= top {
        return None;
    }
    Some(MonitorRect {
        origin_x: i32::try_from(left).ok()?,
        origin_y: i32::try_from(top).ok()?,
        width: u32::try_from(right - left).ok()?,
        height: u32::try_from(bottom - top).ok()?,
    })
}

fn privacy_paused_read_output() -> (bool, serde_json::Value, Option<&'static str>) {
    (
        false,
        json!({
            "ok": false,
            "code": "privacy_paused",
            "message": "Foreground window matches privacy filter; screen text reading is blocked.",
        }),
        Some("privacy_paused"),
    )
}

fn is_tight_bgra_frame(frame: &RawFrame) -> bool {
    if frame.format != FrameFormat::Bgra8 || frame.width == 0 || frame.height == 0 {
        return false;
    }
    let Ok(width) = usize::try_from(frame.width) else {
        return false;
    };
    let Ok(height) = usize::try_from(frame.height) else {
        return false;
    };
    let Some(pixels) = width.checked_mul(height) else {
        return false;
    };
    let Some(expected_bytes) = pixels.checked_mul(4) else {
        return false;
    };
    let Some(expected_stride) = width.checked_mul(4) else {
        return false;
    };
    frame.stride_bytes == expected_stride && frame.data.len() == expected_bytes
}

fn physical_rect_center_to_image_xy(
    bounds: MonitorRect,
    monitor: MonitorRect,
    image_dims: (u32, u32),
) -> [u32; 2] {
    if monitor.width == 0 || monitor.height == 0 || image_dims.0 == 0 || image_dims.1 == 0 {
        return [0, 0];
    }
    let center_x = f64::from(bounds.origin_x) + f64::from(bounds.width) / 2.0;
    let center_y = f64::from(bounds.origin_y) + f64::from(bounds.height) / 2.0;
    let ix = (center_x - f64::from(monitor.origin_x)) * f64::from(image_dims.0)
        / f64::from(monitor.width);
    let iy = (center_y - f64::from(monitor.origin_y)) * f64::from(image_dims.1)
        / f64::from(monitor.height);
    [
        round_image_axis(ix, image_dims.0),
        round_image_axis(iy, image_dims.1),
    ]
}

fn round_image_axis(value: f64, max: u32) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    let clamped = value.clamp(0.0, f64::from(max));
    u32::try_from(clamped.round() as u64).unwrap_or(max)
}

fn ocr_elapsed_ms(page: &OcrPageResult, fallback_ms: u64) -> u64 {
    if page.elapsed_ms.is_finite() && page.elapsed_ms > 0.0 {
        page.elapsed_ms.round() as u64
    } else {
        fallback_ms
    }
}

fn should_enable_initial_thinking(user_text: &str) -> bool {
    let compact: String = user_text.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.chars().count() < 12 {
        return false;
    }
    let lower = compact.to_lowercase();
    let keywords = [
        "制作",
        "做一页",
        "做个",
        "生成",
        "设计",
        "排版",
        "整理",
        "总结",
        "分析",
        "对比",
        "搜索并",
        "打开并",
        "然后",
        "并且",
        "之后",
        "以及",
        "接着",
        "步骤",
        "封面",
        "ppt",
        "表格",
        "文档",
        "报告",
    ];
    if keywords.iter().any(|keyword| lower.contains(keyword)) {
        return true;
    }
    compact
        .chars()
        .any(|ch| matches!(ch, '，' | '、' | '；' | '。' | ',' | ';'))
}

fn modifies_screen(call: &DesktopToolCall) -> bool {
    matches!(
        call,
        DesktopToolCall::DesktopClick { .. }
            | DesktopToolCall::DesktopType { .. }
            | DesktopToolCall::DesktopHotkey { .. }
            | DesktopToolCall::DesktopScroll { .. }
            | DesktopToolCall::SystemOpenApp { .. }
            | DesktopToolCall::SystemShell { .. }
            | DesktopToolCall::DesktopFocusWindow {
                action: WindowFocusAction::Focus,
                ..
            }
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Duration of the high-risk confirmation highlight sent to the overlay.
const CONFIRM_HIGHLIGHT_DURATION_MS: u64 = 1_500;
/// Standalone click/cursor glide duration and post-arrival hold.
const CURSOR_GLIDE_DURATION_MS: u64 = 360;
const CURSOR_HOLD_MS: u64 = 1_300;
/// Faster, fluid cursor rhythm inside `desktop_batch`.
const BATCH_CURSOR_GLIDE_MS: u64 = 180;
const BATCH_CURSOR_HOLD_MS: u64 = 600;
/// Interruptible delay between adjacent non-wait batch steps.
const BATCH_DEFAULT_STEP_DELAY_MS: u64 = 120;
const CONTINUE_TASK_PROMPT: &str = "请继续执行当前未完成的任务。";

fn decision_label(decision: GateDecision) -> &'static str {
    match decision {
        GateDecision::Allow => "allow",
        GateDecision::RequireConfirmation => "require_confirmation",
        GateDecision::GuideOnly => "guide_only",
    }
}

/// Parse MCP `arguments_json` into a JSON object (empty input means `{}`).
fn parse_mcp_arguments(arguments_json: &str) -> Result<serde_json::Value, String> {
    let trimmed = arguments_json.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|error| format!("invalid arguments JSON: {error}"))?;
    match value {
        serde_json::Value::Object(_) => Ok(value),
        serde_json::Value::Null => Ok(json!({})),
        _ => Err("arguments must be a JSON object".to_owned()),
    }
}

fn mcp_error_code(error: &McpError) -> &'static str {
    match error {
        McpError::ToolNotFound(_) => "mcp_tool_not_found",
        McpError::ServerNotFound(_) => "mcp_server_not_found",
        McpError::Timeout(_) => "mcp_timeout",
        McpError::Unsupported(_) | McpError::UnsupportedTransport(_) => "mcp_unsupported",
        McpError::Protocol(_) => "mcp_protocol_error",
        McpError::Transport(_) | McpError::Io(_) => "mcp_transport_error",
        McpError::ToolExecution(_) => "mcp_tool_error",
        McpError::ConfigParse(_) | McpError::InvalidConfig(_) => "mcp_config_error",
    }
}
