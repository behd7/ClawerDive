use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dive_core::config::{ExecutionMode, VadMode};
use dive_core::events::RuntimeEvent;
use dive_providers::realtime::{
    BoxFuture, FunctionCallRequest, RealtimeCommand, RealtimeConnection, RealtimeEvent,
    RealtimeModality, RealtimeProvider, RealtimeSessionConfig,
};
use dive_providers::ProviderError;
use dive_windows::{
    ClipboardProvider, InputController, MonitorRect, MouseButton, PhysicalPoint, ScrollDirection,
    UiaControlSnapshot, UiaProvider, UiaTreeSnapshot, VirtualKey, WindowsError,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::engine::{
    EngineDependencies, EngineError, EngineOptions, KillSwitch, KillSwitchFactory, SessionEngine,
};
use super::executor::{ConfirmationHandler, DesktopToolExecutor, ShellOutput, SystemToolRunner};
use super::tools::core_tool_definitions;

const SAVED_BUTTON: (&str, i32, i32, u32, u32) = ("保存", 100, 200, 80, 30);

fn monitor() -> MonitorRect {
    MonitorRect {
        origin_x: 0,
        origin_y: 0,
        width: 1920,
        height: 1080,
    }
}

fn saved_controls() -> Vec<UiaControlSnapshot> {
    let (name, x, y, width, height) = SAVED_BUTTON;
    vec![UiaControlSnapshot {
        name: name.to_owned(),
        automation_id: "btn_save".to_owned(),
        control_type: "Button".to_owned(),
        bounds: MonitorRect {
            origin_x: x,
            origin_y: y,
            width,
            height,
        },
        is_enabled: true,
        is_offscreen: false,
    }]
}

struct MockProvider {
    connection: Mutex<Option<RealtimeConnection>>,
    last_session: Mutex<Option<RealtimeSessionConfig>>,
}

impl RealtimeProvider for MockProvider {
    fn provider_name(&self) -> &str {
        "mock-realtime"
    }

    fn model_name(&self) -> &str {
        "mock-model"
    }

    fn connect(
        &self,
        session: RealtimeSessionConfig,
    ) -> BoxFuture<'_, Result<RealtimeConnection, ProviderError>> {
        Box::pin(async move {
            if let Ok(mut slot) = self.last_session.lock() {
                *slot = Some(session);
            }
            let connection = self.connection.lock().ok().and_then(|mut slot| slot.take());
            connection.ok_or_else(|| {
                ProviderError::Connection("mock connection already consumed".to_owned())
            })
        })
    }
}

fn mock_provider() -> (
    Arc<MockProvider>,
    mpsc::Receiver<RealtimeCommand>,
    mpsc::Sender<RealtimeEvent>,
) {
    let (command_tx, command_rx) = mpsc::channel::<RealtimeCommand>(32);
    let (event_tx, event_rx) = mpsc::channel::<RealtimeEvent>(32);
    let connection = RealtimeConnection::from_channels(command_tx, event_rx);
    let provider = Arc::new(MockProvider {
        connection: Mutex::new(Some(connection)),
        last_session: Mutex::new(None),
    });
    (provider, command_rx, event_tx)
}

async fn send_event(tx: &mpsc::Sender<RealtimeEvent>, event: RealtimeEvent) {
    tokio::time::timeout(Duration::from_secs(3), tx.send(event))
        .await
        .expect("timed out sending mock event")
        .expect("mock event receiver alive");
}

async fn recv_command(rx: &mut mpsc::Receiver<RealtimeCommand>) -> RealtimeCommand {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for command")
        .expect("command channel alive")
}

async fn expect_send_text(rx: &mut mpsc::Receiver<RealtimeCommand>, expected: &str) {
    match recv_command(rx).await {
        RealtimeCommand::SendText {
            text,
            trigger_response,
        } => {
            assert_eq!(text, expected);
            assert!(trigger_response);
        }
        other => panic!("expected SendText, got {other:?}"),
    }
}

async fn expect_function_output(rx: &mut mpsc::Receiver<RealtimeCommand>) -> (String, Value, bool) {
    match recv_command(rx).await {
        RealtimeCommand::SendFunctionCallOutput {
            output,
            trigger_response,
        } => {
            let parsed: Value =
                serde_json::from_str(&output.output).expect("function output must be JSON");
            (output.call_id, parsed, trigger_response)
        }
        other => panic!("expected SendFunctionCallOutput, got {other:?}"),
    }
}

fn function_call_done(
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
    }
}

struct MockInput {
    calls: Arc<Mutex<Vec<String>>>,
}

impl InputController for MockInput {
    fn move_cursor(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("move:{},{}", point.x, point.y));
        }
        Ok(())
    }

    fn click(&mut self, point: PhysicalPoint, button: MouseButton) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("click:{},{},{button:?}", point.x, point.y));
        }
        Ok(())
    }

    fn double_click(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("double_click:{},{}", point.x, point.y));
        }
        Ok(())
    }

    fn scroll(
        &mut self,
        direction: ScrollDirection,
        amount: i32,
        at: Option<PhysicalPoint>,
    ) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("scroll:{direction:?}:{amount}:{at:?}"));
        }
        Ok(())
    }

    fn hotkey(&mut self, keys: &[VirtualKey]) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("hotkey:{}", keys.len()));
        }
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("type:{text}"));
        }
        Ok(())
    }
}

struct MockUia {
    controls: Vec<UiaControlSnapshot>,
    calls: Arc<AtomicUsize>,
    delay: Duration,
}

impl UiaProvider for MockUia {
    fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let controls = self.controls.iter().take(limit).cloned().collect();
        Ok(UiaTreeSnapshot {
            controls,
            elapsed_ms: 1.0,
            visited_nodes: self.controls.len(),
            truncated: false,
            timed_out: false,
        })
    }
}

#[derive(Clone)]
struct MockClipboard {
    state: Arc<Mutex<Option<String>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ClipboardProvider for MockClipboard {
    fn read_text(&self) -> Result<Option<String>, WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push("read".to_owned());
        }
        Ok(self.state.lock().ok().and_then(|slot| slot.clone()))
    }

    fn write_text(&self, text: &str) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("write_len:{}", text.len()));
        }
        if let Ok(mut state) = self.state.lock() {
            *state = Some(text.to_owned());
        }
        Ok(())
    }
}

struct MockSystem {
    calls: Arc<Mutex<Vec<String>>>,
}

impl SystemToolRunner for MockSystem {
    fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("open:{name_or_path}:{}", args.join(",")));
        }
        Ok(())
    }

    fn run_shell(&self, command: &str, cwd: Option<&str>) -> Result<ShellOutput, WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("shell:{command}:cwd={cwd:?}"));
        }
        Ok(ShellOutput {
            exit_code: 0,
            stdout: format!("ran:{command}"),
            stderr: String::new(),
        })
    }
}

struct MockConfirmationHandler {
    allow: bool,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl ConfirmationHandler for MockConfirmationHandler {
    fn confirm<'a>(&'a self, tool_name: &'a str, summary: &'a str) -> BoxFuture<'a, bool> {
        let tool_name = tool_name.to_owned();
        let summary = summary.to_owned();
        let allow = self.allow;
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            if let Ok(mut calls) = calls.lock() {
                calls.push((tool_name, summary));
            }
            allow
        })
    }
}

struct MockKillSwitch {
    token: CancellationToken,
    armed: Arc<AtomicBool>,
    arm_count: Arc<AtomicUsize>,
    disarm_count: Arc<AtomicUsize>,
    stop_count: Arc<AtomicUsize>,
}

impl KillSwitch for MockKillSwitch {
    fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
        self.arm_count.fetch_add(1, Ordering::SeqCst);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.disarm_count.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) {
        self.stop_count.fetch_add(1, Ordering::SeqCst);
    }
}

struct MockKillSwitchFactory {
    current_token: Mutex<CancellationToken>,
    created: AtomicUsize,
    arm_count: Arc<AtomicUsize>,
    disarm_count: Arc<AtomicUsize>,
    stop_count: Arc<AtomicUsize>,
    armed: Arc<AtomicBool>,
}

impl MockKillSwitchFactory {
    fn new() -> Self {
        Self {
            current_token: Mutex::new(CancellationToken::new()),
            created: AtomicUsize::new(0),
            arm_count: Arc::new(AtomicUsize::new(0)),
            disarm_count: Arc::new(AtomicUsize::new(0)),
            stop_count: Arc::new(AtomicUsize::new(0)),
            armed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn current_token(&self) -> CancellationToken {
        self.current_token
            .lock()
            .map(|token| token.clone())
            .unwrap_or_else(|_| CancellationToken::new())
    }

    fn created(&self) -> usize {
        self.created.load(Ordering::SeqCst)
    }

    fn arm_count(&self) -> usize {
        self.arm_count.load(Ordering::SeqCst)
    }

    fn disarm_count(&self) -> usize {
        self.disarm_count.load(Ordering::SeqCst)
    }
}

impl KillSwitchFactory for MockKillSwitchFactory {
    fn create(&self) -> Result<Box<dyn KillSwitch>, String> {
        let token = CancellationToken::new();
        if let Ok(mut slot) = self.current_token.lock() {
            *slot = token.clone();
        }
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(MockKillSwitch {
            token,
            armed: Arc::clone(&self.armed),
            arm_count: Arc::clone(&self.arm_count),
            disarm_count: Arc::clone(&self.disarm_count),
            stop_count: Arc::clone(&self.stop_count),
        }))
    }
}

struct MockTools {
    input_calls: Arc<Mutex<Vec<String>>>,
    uia_calls: Arc<AtomicUsize>,
    clipboard: MockClipboard,
    system_calls: Arc<Mutex<Vec<String>>>,
}

fn make_executor(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    uia_delay: Duration,
) -> (Arc<DesktopToolExecutor>, MockTools) {
    let input_calls = Arc::new(Mutex::new(Vec::new()));
    let uia_calls = Arc::new(AtomicUsize::new(0));
    let clipboard = MockClipboard {
        state: Arc::new(Mutex::new(Some("original-clipboard".to_owned()))),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let system_calls = Arc::new(Mutex::new(Vec::new()));
    let input = Box::new(MockInput {
        calls: Arc::clone(&input_calls),
    });
    let uia: Arc<dyn UiaProvider + Send + Sync> = Arc::new(MockUia {
        controls,
        calls: Arc::clone(&uia_calls),
        delay: uia_delay,
    });
    let clipboard_trait: Arc<dyn ClipboardProvider + Send + Sync> = Arc::new(clipboard.clone());
    let system: Arc<dyn SystemToolRunner + Send + Sync> = Arc::new(MockSystem {
        calls: Arc::clone(&system_calls),
    });
    let executor = Arc::new(DesktopToolExecutor::new(
        input,
        uia,
        clipboard_trait,
        system,
        monitor(),
        dry_run,
    ));
    (
        executor,
        MockTools {
            input_calls,
            uia_calls,
            clipboard,
            system_calls,
        },
    )
}

async fn start_engine(
    provider: &Arc<MockProvider>,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    factory: Arc<MockKillSwitchFactory>,
    mode: ExecutionMode,
) -> SessionEngine {
    let dependencies = EngineDependencies {
        executor,
        confirmation,
        kill_switch_factory: factory,
        frames: None,
        force_encode: None,
    };
    let options = EngineOptions {
        mode,
        confirm_high_risk: true,
        idle_fps: 0.5,
    };
    let session = RealtimeSessionConfig {
        modalities: vec![RealtimeModality::Text, RealtimeModality::Audio],
        instructions: Some("test session".to_owned()),
        voice: Some("Cherry".to_owned()),
        input_audio_format: None,
        vad_mode: VadMode::SemanticVad,
        tools: core_tool_definitions(),
    };
    SessionEngine::start(
        provider.as_ref() as &dyn RealtimeProvider,
        session,
        dependencies,
        options,
    )
    .await
    .expect("mock engine should start")
}

fn drain_events(
    receiver: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
) -> Vec<RuntimeEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

fn has_state_change(
    events: &[RuntimeEvent],
    from: dive_core::SessionState,
    to: dive_core::SessionState,
) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            RuntimeEvent::StateChanged { from: f, to: t } if *f == from && *t == to
        )
    })
}

#[tokio::test]
async fn end_to_end_inspect_ui_and_click_save() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "帮我点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_inspect",
                "desktop_inspect_ui",
                r#"{"limit":10}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;

        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_inspect");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(output["controls"].is_array());

        send_event(
            &event_tx,
            function_call_done(
                "call_click",
                "desktop_click",
                r#"{"target":"保存","button":"left"}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;

        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_click");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 140);
        assert_eq!(output["y"], 215);
        assert_eq!(output["button"], "left");

        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "已点击保存".to_owned(),
                response_id: Some("resp_3".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "已点击保存".to_owned(),
                response_id: Some("resp_3".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("帮我点击保存"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let input_calls = tools.input_calls.lock().expect("input calls lock").clone();
    assert_eq!(input_calls, vec!["click:140,215,Left".to_owned()]);
    assert!(tools.uia_calls.load(Ordering::SeqCst) >= 2);
    assert!(tools
        .system_calls
        .lock()
        .expect("system calls lock")
        .is_empty());
    assert!(factory.arm_count() >= 1);
    assert!(factory.disarm_count() >= 1);

    let events = drain_events(&mut events_rx);
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Listening,
        dive_core::SessionState::Thinking
    ));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::ToolRouting,
        dive_core::SessionState::Acting
    ));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Acting,
        dive_core::SessionState::Verifying
    ));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Thinking,
        dive_core::SessionState::Listening
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolFinished { tool_name, success: true, .. } if tool_name == "desktop_click"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::AssistantTextDelta { text } if text == "已点击保存"
    )));
}

#[tokio::test]
async fn high_risk_shell_is_rejected_and_approved_via_confirmation() {
    // Rejected path: runner must not be called and refusal JSON is returned.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: false,
            calls: Arc::clone(&confirmation_calls),
        });
        let mut engine = start_engine(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
        )
        .await;

        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "删除临时目录").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_shell_reject",
                    "system_shell",
                    r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_shell_reject");
            assert!(!trigger, "rejection must not request a new model response");
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "user_rejected");
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("删除临时目录"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task failed");

        assert_eq!(engine.state(), dive_core::SessionState::Listening);
        assert!(tools
            .system_calls
            .lock()
            .expect("system calls lock")
            .is_empty());
        let confirmations = confirmation_calls.lock().expect("confirm calls lock");
        assert_eq!(confirmations.len(), 1);
        assert_eq!(confirmations[0].0, "system_shell");
    }

    // Approved path: runner is called and result is sent back to the model.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::clone(&confirmation_calls),
        });
        let mut engine = start_engine(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
        )
        .await;

        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "清理临时目录").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_shell_allow",
                    "system_shell",
                    r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_shell_allow");
            assert!(trigger);
            assert_eq!(output["ok"], true);
            assert_eq!(output["exit_code"], 0);
            assert_eq!(output["stdout"], r"ran:Remove-Item -Recurse C:\tmp");
            send_event(&event_tx, response_done("resp_2")).await;
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("清理临时目录"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server task timed out")
            .expect("server task failed");

        assert_eq!(engine.state(), dive_core::SessionState::Listening);
        let system_calls = tools
            .system_calls
            .lock()
            .expect("system calls lock")
            .clone();
        assert_eq!(system_calls.len(), 1);
        assert!(system_calls[0].starts_with("shell:Remove-Item -Recurse"));
        assert_eq!(confirmation_calls.lock().expect("confirm lock").len(), 1);
    }
}

#[tokio::test]
async fn guide_mode_never_calls_executor() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::clone(&confirmation_calls),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Guide,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_guide",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_guide");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["guide_only"], true);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(tools
        .input_calls
        .lock()
        .expect("input calls lock")
        .is_empty());
    assert!(tools
        .system_calls
        .lock()
        .expect("system calls lock")
        .is_empty());
    assert_eq!(tools.uia_calls.load(Ordering::SeqCst), 0);
    assert!(confirmation_calls.lock().expect("confirm lock").is_empty());
}

#[tokio::test]
async fn kill_switch_cancellation_aborts_turn_and_cancels_response() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::from_millis(200));
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
    )
    .await;
    let mut events_rx = engine.subscribe_events();
    let token = factory.current_token();
    let uia_calls = Arc::clone(&tools.uia_calls);

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "慢慢点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_slow",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;

        // Wait until the tool executor is actually inside the UIA lookup.
        let started = Instant::now();
        while uia_calls.load(Ordering::SeqCst) == 0 {
            if started.elapsed() > Duration::from_secs(2) {
                panic!("executor never entered UIA lookup");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        token.cancel();

        let mut saw_cancel = false;
        let mut saw_function_output = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), cmd_rx.recv()).await {
                Ok(Some(RealtimeCommand::CancelResponse)) => {
                    saw_cancel = true;
                    break;
                }
                Ok(Some(RealtimeCommand::SendFunctionCallOutput { .. })) => {
                    saw_function_output = true;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(saw_cancel, "engine must send CancelResponse on abort");
        assert!(
            !saw_function_output,
            "aborted tool execution must not report a function output"
        );
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("慢慢点击保存"),
    )
    .await
    .expect("turn timed out")
    .expect("aborted turn should still complete cleanly");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(
        factory.created() >= 2,
        "kill switch must be rebuilt after abort"
    );
    assert!(tools
        .input_calls
        .lock()
        .expect("input calls lock")
        .is_empty());

    let events = drain_events(&mut events_rx);
    assert!(events
        .iter()
        .any(|event| matches!(event, RuntimeEvent::Aborted { .. })));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Acting,
        dive_core::SessionState::Aborted
    ));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Aborted,
        dive_core::SessionState::Listening
    ));
}

#[tokio::test]
async fn dry_run_blocks_writes_but_returns_dry_run_json() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), true, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "dry run 点击和命令").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_dry_click",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_dry_click");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["dry_run"], true);

        send_event(
            &event_tx,
            function_call_done(
                "call_dry_shell",
                "system_shell",
                r#"{"command":"echo hello"}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_dry_shell");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["dry_run"], true);

        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("dry run 点击和命令"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(tools
        .input_calls
        .lock()
        .expect("input calls lock")
        .is_empty());
    assert!(tools
        .system_calls
        .lock()
        .expect("system calls lock")
        .is_empty());
    assert_eq!(
        tools
            .clipboard
            .state
            .lock()
            .expect("clipboard state lock")
            .as_deref(),
        Some("original-clipboard")
    );
}

#[tokio::test]
async fn provider_error_event_ends_turn_without_response_done() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "触发服务端错误").await;
        send_event(
            &event_tx,
            RealtimeEvent::Error {
                code: Some("invalid_request".to_owned()),
                message: "mock provider failure".to_owned(),
            },
        )
        .await;
    });

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        engine.handle_user_text("触发服务端错误"),
    )
    .await
    .expect("provider error must not hang the turn");
    match result {
        Err(EngineError::Provider(message)) => {
            assert!(message.contains("invalid_request"));
            assert!(message.contains("mock provider failure"));
        }
        other => panic!("expected Provider error, got {other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ProviderError { message } if message.contains("invalid_request")
    )));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Thinking,
        dive_core::SessionState::Listening
    ));
}

#[tokio::test]
async fn late_response_done_after_rejection_does_not_end_next_turn() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: false,
        calls: Arc::clone(&confirmation_calls),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "第一次删除").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_reject",
                "system_shell",
                r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                Some("resp_rejected"),
            ),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_reject");
        assert!(!trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "user_rejected");

        // Second turn: replay the late ResponseDone for the rejected response,
        // then pause before sending the real response for the new request.
        expect_send_text(&mut cmd_rx, "第二次打招呼").await;
        send_event(&event_tx, response_done("resp_rejected")).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "第二次回复".to_owned(),
                response_id: Some("resp_fresh".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "第二次回复".to_owned(),
                response_id: Some("resp_fresh".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_fresh")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(3),
        engine.handle_user_text("第一次删除"),
    )
    .await
    .expect("first turn timed out")
    .expect("first turn succeeded");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let _ = drain_events(&mut events_rx);

    tokio::time::timeout(
        Duration::from_secs(3),
        engine.handle_user_text("第二次打招呼"),
    )
    .await
    .expect("second turn timed out")
    .expect("second turn succeeded");
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(tools
        .system_calls
        .lock()
        .expect("system calls lock")
        .is_empty());
    assert_eq!(confirmation_calls.lock().expect("confirm lock").len(), 1);
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::AssistantTextDone { text } if text == "第二次回复"
    )));
    assert!(has_state_change(
        &events,
        dive_core::SessionState::Thinking,
        dive_core::SessionState::Listening
    ));
}
