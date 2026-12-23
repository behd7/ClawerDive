//! Platform-independent session orchestration engine.
//!
//! `SessionEngine` wires the realtime provider contract, bounded event bus,
//! session state machine, safety gating, confirmation flow, tool executor and
//! optional latest-frame push task together. All Windows-specific behavior is
//! injected through traits, so the complete loop is testable with mocks.

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dive_capture::{FrameFormat, LatestFrameReceiver};
use dive_core::config::ExecutionMode;
use dive_core::events::{ActionIdGenerator, EventBus, RuntimeEvent};
use dive_core::state::{SessionState, SessionStateMachine};
use dive_providers::realtime::{
    FunctionCallOutput, FunctionCallRequest, RealtimeEvent, RealtimeEventStream, RealtimeProvider,
    RealtimeSender, RealtimeSessionConfig,
};
use dive_safety::{classify_tool_action, evaluate, GateDecision};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::executor::{ConfirmationHandler, DesktopToolExecutor, ToolExecutionOutcome};
use super::tools::{parse_tool_call, DesktopToolCall};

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
}

/// Tunable engine options.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineOptions {
    pub mode: ExecutionMode,
    pub confirm_high_risk: bool,
    pub idle_fps: f64,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::Drive,
            confirm_high_risk: true,
            idle_fps: 0.5,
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
    frame_notify: Option<Arc<tokio::sync::Notify>>,
    frame_paused: Option<Arc<AtomicBool>>,
    frame_task: Option<JoinHandle<()>>,
    force_encode: Option<Arc<AtomicBool>>,
    ignored_response_ids: HashSet<String>,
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
            frame_notify: None,
            frame_paused: None,
            frame_task: None,
            force_encode: deps.force_encode,
            ignored_response_ids: HashSet::new(),
        };

        if let Some(frames) = deps.frames {
            engine.spawn_frame_task(frames, options.idle_fps);
        }
        engine.transition_to(SessionState::Listening)?;
        Ok(engine)
    }

    fn spawn_frame_task(&mut self, frames: LatestFrameReceiver, idle_fps: f64) {
        let notify = Arc::new(tokio::sync::Notify::new());
        let paused = Arc::new(AtomicBool::new(false));
        let sender = self.sender.clone();
        let shutdown = self.shutdown_token.clone();
        let notify_task = Arc::clone(&notify);
        let paused_task = Arc::clone(&paused);
        let fps = if idle_fps.is_finite() && idle_fps > 0.0 {
            idle_fps
        } else {
            0.5
        };
        let period = Duration::from_secs_f64((1.0 / fps).max(0.016));
        let handle = tokio::spawn(async move {
            run_frame_push_task(frames, sender, shutdown, notify_task, paused_task, period).await;
        });
        self.frame_notify = Some(notify);
        self.frame_paused = Some(paused);
        self.frame_task = Some(handle);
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
        self.state
            .transition_to(next)
            .map_err(|error| EngineError::State(error.to_string()))?;
        self.event_bus
            .publish(RuntimeEvent::StateChanged { from, to: next });
        Ok(())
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

        let kill_token = self.arm_round()?;
        self.transition_to(SessionState::Thinking)?;
        if let Err(error) = self.sender.send_text(text.to_owned(), true).await {
            self.event_bus.publish(RuntimeEvent::ProviderError {
                message: error.to_string(),
            });
            self.handle_abort("send_failed").await?;
            self.end_round();
            self.abort_signal = CancellationToken::new();
            return Err(EngineError::Provider(error.to_string()));
        }

        let result = self.process_turn(&kill_token).await;
        self.end_round();
        if result.is_err() && self.state.state().is_active() {
            let _ = self.transition_to(SessionState::Aborted);
            let _ = self.transition_to(SessionState::Listening);
        }
        self.abort_signal = CancellationToken::new();
        result
    }

    async fn process_turn(&mut self, kill_token: &CancellationToken) -> Result<(), EngineError> {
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
                            self.event_bus
                                .publish(RuntimeEvent::AssistantTextDelta { text: delta });
                        }
                    }
                    RealtimeEvent::TextDelta { delta, .. } => {
                        self.event_bus
                            .publish(RuntimeEvent::AssistantTextDelta { text: delta });
                    }
                    RealtimeEvent::TextDone { text, .. } => {
                        self.event_bus
                            .publish(RuntimeEvent::AssistantTextDone { text });
                    }
                    RealtimeEvent::Error { code, message } => {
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
                    RealtimeEvent::ResponseDone { response_id, .. } => {
                        if let Some(id) = response_id.as_deref() {
                            if self.ignored_response_ids.remove(id) {
                                continue;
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
                    }
                },
            }
        }
    }

    async fn handle_function_call(
        &mut self,
        request: &FunctionCallRequest,
        kill_token: &CancellationToken,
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
        match decision {
            GateDecision::Allow => {
                self.transition_to(SessionState::Acting)?;
                match self
                    .execute_and_report(action_id, request, &parsed, kill_token)
                    .await?
                {
                    Some(_outcome) => {
                        self.finish_action_cycle(true)?;
                        Ok(ToolOutcome::Continue)
                    }
                    None => Ok(ToolOutcome::Aborted),
                }
            }
            GateDecision::RequireConfirmation => {
                self.transition_to(SessionState::Confirming)?;
                let summary = parsed.summary();
                self.event_bus.publish(RuntimeEvent::ConfirmationRequested {
                    action_id,
                    tool_name: parsed.tool_name().to_owned(),
                    summary: summary.clone(),
                });
                let confirmation = Arc::clone(&self.confirmation);
                let tool_name = parsed.tool_name().to_owned();
                let confirm_future = confirmation.confirm(&tool_name, &summary);
                tokio::pin!(confirm_future);
                let decision = {
                    let kill = kill_token.clone();
                    let user_abort = self.abort_signal.clone();
                    tokio::select! {
                        biased;
                        _ = kill.cancelled() => None,
                        _ = user_abort.cancelled() => None,
                        approved = &mut confirm_future => Some(approved),
                    }
                };
                let Some(approved) = decision else {
                    self.handle_abort("kill_switch_during_confirmation").await?;
                    return Ok(ToolOutcome::Aborted);
                };
                if !approved {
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
                self.transition_to(SessionState::Acting)?;
                match self
                    .execute_and_report(action_id, request, &parsed, kill_token)
                    .await?
                {
                    Some(_outcome) => {
                        self.finish_action_cycle(true)?;
                        Ok(ToolOutcome::Continue)
                    }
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
                self.finish_action_cycle(false)?;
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

        self.event_bus.publish(RuntimeEvent::ToolFinished {
            action_id,
            call_id: request.call_id.clone(),
            tool_name: call.tool_name().to_owned(),
            success: outcome.success,
            elapsed_ms: outcome.elapsed_ms,
        });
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
        Ok(Some(outcome))
    }

    fn finish_action_cycle(&mut self, notify_verification: bool) -> Result<(), EngineError> {
        self.transition_to(SessionState::Verifying)?;
        if notify_verification {
            if let Some(force) = &self.force_encode {
                force.store(true, Ordering::Release);
            }
            if let Some(notify) = &self.frame_notify {
                notify.notify_one();
            }
        }
        self.transition_to(SessionState::Thinking)?;
        Ok(())
    }

    async fn handle_abort(&mut self, reason: &str) -> Result<(), EngineError> {
        if let Some(paused) = &self.frame_paused {
            paused.store(true, Ordering::Release);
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

async fn run_frame_push_task(
    mut frames: LatestFrameReceiver,
    sender: RealtimeSender,
    shutdown: CancellationToken,
    notify: Arc<tokio::sync::Notify>,
    paused: Arc<AtomicBool>,
    period: Duration,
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
            _ = ticker.tick() => {
                if !paused.load(Ordering::Acquire) {
                    if let Some(data) = cached.as_ref() {
                        let _ = sender.send_image_jpeg(data.clone()).await;
                    }
                }
            }
            _ = notify.notified() => {
                if !paused.load(Ordering::Acquire) {
                    if let Some(data) = cached.as_ref() {
                        let _ = sender.send_image_jpeg(data.clone()).await;
                    }
                }
            }
        }
    }
}
