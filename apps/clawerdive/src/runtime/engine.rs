//! Platform-independent session orchestration engine.
//!
//! `SessionEngine` wires the realtime provider contract, bounded event bus,
//! session state machine, safety gating, confirmation flow, tool executor and
//! optional latest-frame push task together. All Windows-specific behavior is
//! injected through traits, so the complete loop is testable with mocks.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dive_capture::{FrameFormat, LatestFrameReceiver};
use dive_core::config::ExecutionMode;
use dive_core::events::{ActionIdGenerator, EventBus, RuntimeEvent};
use dive_core::metrics::{LocalizationSource, MetricsRegistry, MetricsSnapshot};
use dive_core::secret::{format_sensitive_text, LogRedactor};
use dive_core::state::{SessionState, SessionStateMachine};
use dive_core::telemetry::{now_epoch_ms, SessionId, TelemetryWriter, TurnId, TurnIdGenerator};
use dive_providers::realtime::{
    FunctionCallOutput, FunctionCallRequest, RealtimeEvent, RealtimeEventStream, RealtimeProvider,
    RealtimeSender, RealtimeSessionConfig,
};
use dive_safety::{classify_tool_action, evaluate, GateDecision, RiskLevel};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::executor::{ConfirmationHandler, DesktopToolExecutor, ToolExecutionOutcome};
use super::tools::{parse_tool_call, DesktopToolCall};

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
}

/// Tunable engine options.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineOptions {
    pub mode: ExecutionMode,
    pub confirm_high_risk: bool,
    pub idle_fps: f64,
    pub include_sensitive_content: bool,
    pub verify_delay_ms: u64,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::Drive,
            confirm_high_risk: true,
            idle_fps: 0.5,
            include_sensitive_content: false,
            verify_delay_ms: 250,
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

struct FrameRefreshRequest {
    wait_for_fresh: bool,
    timeout: Duration,
    reply: tokio::sync::oneshot::Sender<()>,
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
    ignored_response_ids: HashSet<String>,
    metrics: Arc<MetricsRegistry>,
    telemetry: Option<Arc<TelemetryWriter>>,
    session_id: SessionId,
    model_name: String,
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
}

impl SessionEngine {
    /// Connect the provider, start optional frame pushing and enter Listening.
    pub async fn start(
        provider: &dyn RealtimeProvider,
        session: RealtimeSessionConfig,
        deps: EngineDependencies,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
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
            ignored_response_ids: HashSet::new(),
            metrics,
            telemetry,
            session_id,
            model_name,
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
        };

        if let Some(frames) = deps.frames {
            engine.spawn_frame_task(frames, options.idle_fps);
        }
        engine.transition_to(SessionState::Listening)?;
        Ok(engine)
    }

    fn spawn_frame_task(&mut self, frames: LatestFrameReceiver, idle_fps: f64) {
        let (refresh_tx, refresh_rx) = tokio::sync::mpsc::channel::<FrameRefreshRequest>(4);
        let paused = Arc::new(AtomicBool::new(false));
        let sender = self.sender.clone();
        let shutdown = self.shutdown_token.clone();
        let paused_task = Arc::clone(&paused);
        let metrics = Arc::clone(&self.metrics);
        let fps = if idle_fps.is_finite() && idle_fps > 0.0 {
            idle_fps
        } else {
            0.5
        };
        let period = Duration::from_secs_f64((1.0 / fps).max(0.016));
        let handle = tokio::spawn(async move {
            run_frame_push_task(
                frames,
                sender,
                shutdown,
                refresh_rx,
                paused_task,
                period,
                metrics,
            )
            .await;
        });
        self.frame_refresh = Some(refresh_tx);
        self.frame_paused = Some(paused);
        self.frame_task = Some(handle);
    }

    async fn wait_verify_delay(
        &mut self,
        kill_token: &CancellationToken,
    ) -> Result<bool, EngineError> {
        if self.verify_delay_ms == 0 {
            return Ok(true);
        }
        let kill = kill_token.clone();
        let user_abort = self.abort_signal.clone();
        tokio::select! {
            biased;
            _ = kill.cancelled() => {
                self.handle_abort("kill_switch_during_verification").await?;
                Ok(false)
            }
            _ = user_abort.cancelled() => {
                self.handle_abort("user_abort_during_verification").await?;
                Ok(false)
            }
            _ = tokio::time::sleep(Duration::from_millis(self.verify_delay_ms)) => Ok(true),
        }
    }

    async fn request_frame_refresh(
        &mut self,
        wait_for_fresh: bool,
        timeout_ms: u64,
        kill_token: &CancellationToken,
    ) -> Result<bool, EngineError> {
        let Some(refresh_tx) = self.frame_refresh.clone() else {
            return Ok(true);
        };
        if wait_for_fresh {
            if let Some(force) = &self.force_encode {
                force.store(true, Ordering::Release);
            }
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if refresh_tx
            .send(FrameRefreshRequest {
                wait_for_fresh,
                timeout: Duration::from_millis(timeout_ms),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Ok(true);
        }
        let kill = kill_token.clone();
        let user_abort = self.abort_signal.clone();
        tokio::select! {
            biased;
            _ = kill.cancelled() => {
                self.handle_abort("kill_switch_during_frame_refresh").await?;
                Ok(false)
            }
            _ = user_abort.cancelled() => {
                self.handle_abort("user_abort_during_frame_refresh").await?;
                Ok(false)
            }
            _ = reply_rx => Ok(true),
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

    async fn handle_user_text_with_turn(
        &mut self,
        text: &str,
        turn_id: TurnId,
    ) -> Result<(), EngineError> {
        let input_preview =
            format_sensitive_text(text, self.include_sensitive_content, 160, &self.redactor);
        tracing::info!(
            input = %input_preview,
            chars = text.chars().count(),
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
        self.response_tool_counts.clear();
        if self.frame_refresh.is_some()
            && !self.request_frame_refresh(true, 150, &kill_token).await?
        {
            self.end_round();
            let elapsed_ms = self.current_turn_started.map(elapsed_ms).unwrap_or(0);
            self.finalize_turn(turn_id, elapsed_ms, Some("aborted_before_send"));
            self.abort_signal = CancellationToken::new();
            return Ok(());
        }
        self.transition_to(SessionState::Thinking)?;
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
                error,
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
                    self.remember_ignored_response_ids(&mut tool_response_ids);
                    self.handle_abort(reason).await?;
                    return Ok(());
                }
                TurnSignal::Event(None) => {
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
                        self.note_first_token();
                        self.freeze_request_elapsed();
                        let count_key = request
                            .response_id
                            .clone()
                            .unwrap_or_else(|| "__none__".to_owned());
                        *self.response_tool_counts.entry(count_key).or_insert(0) += 1;
                        self.turn_tool_rounds = self.turn_tool_rounds.saturating_add(1);
                        self.metrics.record_tool_round();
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
        let parsed = match parse_tool_call(request) {
            Ok(call) => call,
            Err(message) => {
                let output = json!({
                    "ok": false,
                    "code": "invalid_arguments",
                    "message": message,
                });
                self.transition_to(SessionState::Acting)?;
                self.sender
                    .send_function_call_output(
                        FunctionCallOutput {
                            call_id: request.call_id.clone(),
                            output: output.to_string(),
                        },
                        true,
                    )
                    .await
                    .map_err(|error| EngineError::Provider(error.to_string()))?;
                self.transition_to(SessionState::Verifying)?;
                self.transition_to(SessionState::Thinking)?;
                return Ok(ToolOutcome::Continue);
            }
        };

        let risk = classify_tool_action(parsed.tool_name(), parsed.classification_target());
        let decision = evaluate(self.mode, risk, self.confirm_high_risk);
        let risk_level = Self::risk_label(risk);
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
                self.transition_to(SessionState::Acting)?;
                match self
                    .execute_and_report(action_id, request, &parsed, &*kill_token)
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
                self.transition_to(SessionState::Acting)?;
                match self
                    .execute_and_report(action_id, request, &parsed, &*kill_token)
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
                self.sender
                    .send_function_call_output(
                        FunctionCallOutput {
                            call_id: request.call_id.clone(),
                            output: guide.to_string(),
                        },
                        true,
                    )
                    .await
                    .map_err(|error| EngineError::Provider(error.to_string()))?;
                self.transition_to(SessionState::Verifying)?;
                self.transition_to(SessionState::Thinking)?;
                Ok(ToolOutcome::Continue)
            }
        }
    }

    async fn execute_and_report(
        &mut self,
        action_id: dive_core::ActionId,
        request: &FunctionCallRequest,
        call: &DesktopToolCall,
        kill_token: &CancellationToken,
    ) -> Result<Option<ToolExecutionOutcome>, EngineError> {
        self.event_bus.publish(RuntimeEvent::ToolStarted {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: call.tool_name().to_owned(),
        });

        let outcome = {
            let executor = Arc::clone(&self.executor);
            let kill = kill_token.clone();
            let user_abort = self.abort_signal.clone();
            let call_clone = call.clone();
            tokio::select! {
                biased;
                _ = kill.cancelled() => None,
                _ = user_abort.cancelled() => None,
                outcome = executor.execute(action_id, &call_clone) => Some(outcome),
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

        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: call.tool_name().to_owned(),
            success: outcome.success,
            elapsed_ms: outcome.elapsed_ms,
        });
        let modifies_screen = modifies_screen(call);
        if modifies_screen {
            self.transition_to(SessionState::Verifying)?;
            if self.frame_refresh.is_some() {
                if !self.wait_verify_delay(kill_token).await? {
                    return Ok(None);
                }
                if !self.request_frame_refresh(true, 200, kill_token).await? {
                    return Ok(None);
                }
            }
            self.sender
                .send_function_call_output(
                    FunctionCallOutput {
                        call_id: request.call_id.clone(),
                        output: outcome.output.to_string(),
                    },
                    true,
                )
                .await
                .map_err(|error| EngineError::Provider(error.to_string()))?;
            self.transition_to(SessionState::Thinking)?;
        } else {
            self.sender
                .send_function_call_output(
                    FunctionCallOutput {
                        call_id: request.call_id.clone(),
                        output: outcome.output.to_string(),
                    },
                    true,
                )
                .await
                .map_err(|error| EngineError::Provider(error.to_string()))?;
            self.transition_to(SessionState::Verifying)?;
            self.transition_to(SessionState::Thinking)?;
        }
        Ok(Some(outcome))
    }

    async fn handle_abort(&mut self, reason: &str) -> Result<(), EngineError> {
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
        let _ = self.sender.cancel_response().await;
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
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_frame_push_task(
    mut frames: LatestFrameReceiver,
    sender: RealtimeSender,
    shutdown: CancellationToken,
    mut refresh_rx: tokio::sync::mpsc::Receiver<FrameRefreshRequest>,
    paused: Arc<AtomicBool>,
    period: Duration,
    metrics: Arc<MetricsRegistry>,
) {
    let mut cached: Option<Vec<u8>> = None;
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            latest = frames.recv_latest() => {
                match latest {
                    Some(frame) => {
                        if frame.format == FrameFormat::Jpeg {
                            cached = Some(frame.data.clone());
                        }
                    }
                    None => break,
                }
            }
            request = refresh_rx.recv() => {
                let Some(FrameRefreshRequest { wait_for_fresh, timeout, reply }) = request else {
                    break;
                };
                if wait_for_fresh {
                    let deadline = tokio::time::sleep(timeout);
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            _ = shutdown.cancelled() => {
                                let _ = reply.send(());
                                return;
                            }
                            _ = &mut deadline => break,
                            latest = frames.recv_latest() => {
                                match latest {
                                    Some(frame) => {
                                        if frame.format == FrameFormat::Jpeg {
                                            cached = Some(frame.data.clone());
                                            break;
                                        }
                                    }
                                    None => break,
                                }
                            }
                        }
                    }
                }
                if !paused.load(Ordering::Acquire) {
                    if let Some(data) = cached.as_ref() {
                        if sender.send_image_jpeg(data.clone()).await.is_ok() {
                            metrics.record_image_sent();
                            metrics.record_capture_pushed();
                        }
                    }
                }
                let _ = reply.send(());
            }
            _ = ticker.tick() => {
                if !paused.load(Ordering::Acquire) {
                    if let Some(data) = cached.as_ref() {
                        if sender.send_image_jpeg(data.clone()).await.is_ok() {
                            metrics.record_image_sent();
                            metrics.record_capture_pushed();
                        }
                    }
                }
            }
        }
    }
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
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
