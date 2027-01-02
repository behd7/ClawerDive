use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dive_capture::{
    CaptureError, CapturedFrame, EncodeOptions, EncodedFrame, FrameFormat, LatestFrameChannel,
    LatestFrameReceiver, MonitorBounds, RawFrame,
};
use dive_core::config::{ExecutionMode, LoggingConfig, VadMode};
use dive_core::events::RuntimeEvent;
use dive_core::logging::init_logging_with_counter;
use dive_core::metrics::MetricsRegistry;
use dive_core::telemetry::{now_epoch_ms, TelemetryWriter};
use dive_mcp::{
    make_wire_name, CallToolResult, McpClient, McpError, McpToolDescriptor, McpToolRouter,
};
use dive_providers::realtime::{
    BoxFuture, FunctionCallRequest, NextRequestOptions, RealtimeCommand, RealtimeConnection,
    RealtimeEvent, RealtimeModality, RealtimeProvider, RealtimeSessionConfig, TokenUsage,
};
use dive_providers::{
    GroundingProvider, GroundingRequest, GroundingResult, NormalizedPoint as GroundingPoint,
    ProviderError,
};
use dive_safety::PrivacyFilter;
use dive_windows::{
    select_best_window, ClipboardProvider, InputController, MonitorRect, MouseButton,
    NormalizedPoint, OcrImageRef, OcrLine, OcrPageResult, OcrProvider, OcrWord, OverlayColor,
    OverlayCommand, OverlayController, PhysicalPoint, PptBridge, PptEditOpResult, PptEditReport,
    PptEditRequest, PptShapeInfo, PptSlideSnapshot, ScrollDirection, UiaControlSnapshot,
    UiaProvider, UiaQueryOptions, UiaTreeSnapshot, VirtualKey, WindowInfo, WindowManager,
    WindowsError,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::engine::{
    CaptureSignals, EngineDependencies, EngineError, EngineOptions, HighResFrameSource, KillSwitch,
    KillSwitchAbortInfo, KillSwitchFactory, SessionEngine,
};
use super::executor::{
    ConfirmationHandler, DesktopToolExecutor, LocalizationAttempt, ShellOutput, SystemToolRunner,
};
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

async fn expect_send_text_with_options(
    rx: &mut mpsc::Receiver<RealtimeCommand>,
) -> (String, bool, Option<NextRequestOptions>) {
    let mut options = None;
    loop {
        match recv_command(rx).await {
            RealtimeCommand::SetNextRequestOptions(value) => options = Some(value),
            RealtimeCommand::SendText {
                text,
                trigger_response,
            } => return (text, trigger_response, options),
            other => panic!("expected SendText, got {other:?}"),
        }
    }
}

async fn expect_function_output_with_options(
    rx: &mut mpsc::Receiver<RealtimeCommand>,
) -> (String, Value, bool, Option<NextRequestOptions>) {
    let mut options = None;
    loop {
        match recv_command(rx).await {
            RealtimeCommand::SetNextRequestOptions(value) => options = Some(value),
            RealtimeCommand::SendFunctionCallOutput {
                output,
                trigger_response,
            } => {
                let parsed: Value =
                    serde_json::from_str(&output.output).expect("function output must be JSON");
                return (output.call_id, parsed, trigger_response, options);
            }
            other => panic!("expected SendFunctionCallOutput, got {other:?}"),
        }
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
        usage: None,
    }
}

struct MockInput {
    calls: Arc<Mutex<Vec<String>>>,
    click_delay: Duration,
}

impl InputController for MockInput {
    fn move_cursor(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("move:{},{}", point.x, point.y));
        }
        Ok(())
    }

    fn click(&mut self, point: PhysicalPoint, button: MouseButton) -> Result<(), WindowsError> {
        if !self.click_delay.is_zero() {
            std::thread::sleep(self.click_delay);
        }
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
    abort_info: Arc<Mutex<Option<KillSwitchAbortInfo>>>,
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

    fn abort_info(&self) -> Option<KillSwitchAbortInfo> {
        self.abort_info.lock().ok().and_then(|slot| slot.clone())
    }
}

struct MockKillSwitchFactory {
    current_token: Mutex<CancellationToken>,
    created: AtomicUsize,
    arm_count: Arc<AtomicUsize>,
    disarm_count: Arc<AtomicUsize>,
    stop_count: Arc<AtomicUsize>,
    armed: Arc<AtomicBool>,
    abort_info: Arc<Mutex<Option<KillSwitchAbortInfo>>>,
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
            abort_info: Arc::new(Mutex::new(None)),
        }
    }

    fn set_abort_info(&self, info: Option<KillSwitchAbortInfo>) {
        if let Ok(mut slot) = self.abort_info.lock() {
            *slot = info;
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
            abort_info: Arc::clone(&self.abort_info),
        }))
    }
}

struct MockTools {
    input_calls: Arc<Mutex<Vec<String>>>,
    uia_calls: Arc<AtomicUsize>,
    clipboard: MockClipboard,
    system_calls: Arc<Mutex<Vec<String>>>,
}

#[derive(Clone)]
enum MockPptError {
    Unsupported(String),
    Platform(String),
}

impl MockPptError {
    fn into_windows_error(self) -> WindowsError {
        match self {
            Self::Unsupported(message) => WindowsError::Unsupported(message),
            Self::Platform(message) => WindowsError::Platform(message),
        }
    }
}

#[derive(Clone)]
enum MockPptInspectOutcome {
    Ok(PptSlideSnapshot),
    Err(MockPptError),
}

#[derive(Clone)]
enum MockPptEditOutcome {
    Ok(PptEditReport),
    Err(MockPptError),
}

struct MockPptBridge {
    inspect_outcome: Mutex<MockPptInspectOutcome>,
    edit_outcome: Mutex<MockPptEditOutcome>,
    inspect_calls: AtomicUsize,
    inspect_args: Mutex<Vec<Option<u32>>>,
    edit_calls: AtomicUsize,
    edit_requests: Mutex<Vec<PptEditRequest>>,
    after_inspect: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl MockPptBridge {
    fn new(snapshot: PptSlideSnapshot) -> Self {
        let report = PptEditReport {
            applied_ops: 1,
            results: vec![PptEditOpResult {
                op: "update_shape".to_owned(),
                ok: true,
                shape_id: Some(2),
                message: None,
            }],
            slide: snapshot.clone(),
        };
        Self {
            inspect_outcome: Mutex::new(MockPptInspectOutcome::Ok(snapshot)),
            edit_outcome: Mutex::new(MockPptEditOutcome::Ok(report)),
            inspect_calls: AtomicUsize::new(0),
            inspect_args: Mutex::new(Vec::new()),
            edit_calls: AtomicUsize::new(0),
            edit_requests: Mutex::new(Vec::new()),
            after_inspect: Mutex::new(None),
        }
    }

    fn with_edit_report(snapshot: PptSlideSnapshot, report: PptEditReport) -> Self {
        let bridge = Self::new(snapshot);
        if let Ok(mut slot) = bridge.edit_outcome.lock() {
            *slot = MockPptEditOutcome::Ok(report);
        }
        bridge
    }

    fn set_inspect_error(&self, error: MockPptError) {
        if let Ok(mut slot) = self.inspect_outcome.lock() {
            *slot = MockPptInspectOutcome::Err(error);
        }
    }

    fn set_edit_error(&self, error: MockPptError) {
        if let Ok(mut slot) = self.edit_outcome.lock() {
            *slot = MockPptEditOutcome::Err(error);
        }
    }

    fn set_after_inspect(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut slot) = self.after_inspect.lock() {
            *slot = callback;
        }
    }

    fn inspect_calls(&self) -> usize {
        self.inspect_calls.load(Ordering::SeqCst)
    }

    fn inspect_args(&self) -> Vec<Option<u32>> {
        self.inspect_args.lock().expect("inspect args").clone()
    }

    fn edit_calls(&self) -> usize {
        self.edit_calls.load(Ordering::SeqCst)
    }

    fn edit_requests(&self) -> Vec<PptEditRequest> {
        self.edit_requests.lock().expect("edit requests").clone()
    }
}

impl PptBridge for MockPptBridge {
    fn inspect_slide(&self, slide_index: Option<u32>) -> Result<PptSlideSnapshot, WindowsError> {
        self.inspect_calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut args) = self.inspect_args.lock() {
            args.push(slide_index);
        }
        let outcome = self
            .inspect_outcome
            .lock()
            .expect("inspect outcome lock")
            .clone();
        if let Ok(callback) = self.after_inspect.lock() {
            if let Some(callback) = callback.as_ref() {
                callback();
            }
        }
        match outcome {
            MockPptInspectOutcome::Ok(snapshot) => Ok(snapshot),
            MockPptInspectOutcome::Err(error) => Err(error.into_windows_error()),
        }
    }

    fn edit_slide(&self, request: &PptEditRequest) -> Result<PptEditReport, WindowsError> {
        self.edit_calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut requests) = self.edit_requests.lock() {
            requests.push(request.clone());
        }
        let outcome = self.edit_outcome.lock().expect("edit outcome lock").clone();
        match outcome {
            MockPptEditOutcome::Ok(report) => Ok(report),
            MockPptEditOutcome::Err(error) => Err(error.into_windows_error()),
        }
    }
}

fn sample_ppt_snapshot(name: &str, slide_index: u32, shape_text: &str) -> PptSlideSnapshot {
    PptSlideSnapshot {
        presentation_name: name.to_owned(),
        slide_count: 2,
        slide_index,
        slide_width_pt: 960.0,
        slide_height_pt: 540.0,
        background_fill_type: "gradient".to_owned(),
        background_color_hex: Some("#6E1111".to_owned()),
        shapes: vec![PptShapeInfo {
            shape_id: 2,
            name: "Title 1".to_owned(),
            shape_type: "placeholder".to_owned(),
            left_pt: 120.0,
            top_pt: 88.0,
            width_pt: 720.0,
            height_pt: 188.0,
            text: Some(shape_text.to_owned()),
            font_name: Some("Microsoft YaHei".to_owned()),
            font_size_pt: Some(60.0),
            font_bold: Some(true),
            font_color_hex: Some("#FFFFFF".to_owned()),
            fill_visible: Some(false),
            fill_color_hex: None,
        }],
    }
}

#[derive(Default)]
struct MockWindowState {
    windows: Vec<WindowInfo>,
    elevation_error: bool,
    foreground_delay_ms: u64,
}

#[derive(Clone, Default)]
struct MockWindowManager {
    state: Arc<Mutex<MockWindowState>>,
}

impl MockWindowManager {
    fn with_foreground(title: &str, process_name: &str) -> Self {
        let manager = Self::default();
        manager.set_foreground(title, process_name);
        manager
    }

    fn set_foreground(&self, title: &str, process_name: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.windows = vec![WindowInfo {
                hwnd: 0x100,
                pid: 4321,
                title: title.to_owned(),
                process_name: process_name.to_owned(),
                bounds: MonitorRect {
                    origin_x: 0,
                    origin_y: 0,
                    width: 1920,
                    height: 1080,
                },
                is_visible: true,
                is_minimized: false,
                is_foreground: true,
            }];
        }
    }

    fn set_elevation_error(&self, enabled: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.elevation_error = enabled;
        }
    }

    fn set_foreground_delay_ms(&self, delay_ms: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.foreground_delay_ms = delay_ms;
        }
    }
}

impl WindowManager for MockWindowManager {
    fn foreground_window(&self) -> Result<Option<WindowInfo>, WindowsError> {
        let delay_ms = self
            .state
            .lock()
            .map(|state| state.foreground_delay_ms)
            .unwrap_or(0);
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        let windows = self.list_windows()?;
        Ok(windows.into_iter().find(|window| window.is_foreground))
    }

    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowsError> {
        self.state
            .lock()
            .map(|state| state.windows.clone())
            .map_err(|_| WindowsError::Platform("mock window lock poisoned".to_owned()))
    }

    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, WindowsError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| WindowsError::Platform("mock window lock poisoned".to_owned()))?;
        if state.elevation_error {
            return Err(WindowsError::ElevationRequired);
        }
        let Some(index) = state.windows.iter().position(|window| window.hwnd == hwnd) else {
            return Err(WindowsError::InvalidInput(format!(
                "mock window {hwnd} not found"
            )));
        };
        for window in &mut state.windows {
            window.is_foreground = false;
        }
        state.windows[index].is_foreground = true;
        Ok(state.windows[index].clone())
    }

    fn focus_by_query(&self, query: &str) -> Result<WindowInfo, WindowsError> {
        let windows = self.list_windows()?;
        if self
            .state
            .lock()
            .map(|state| state.elevation_error)
            .unwrap_or(false)
        {
            return Err(WindowsError::ElevationRequired);
        }
        let matched = select_best_window(&windows, query)
            .ok_or_else(|| WindowsError::InvalidInput(format!("no mock window for `{query}`")))?;
        self.focus_window(matched.window.hwnd)
    }
}

struct MockGroundingProvider {
    model_name: String,
    result: Option<GroundingResult>,
    pending: bool,
    calls: Arc<AtomicUsize>,
    started: Arc<AtomicBool>,
    contexts: Arc<Mutex<Vec<Option<String>>>>,
    images: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl GroundingProvider for MockGroundingProvider {
    fn provider_name(&self) -> &str {
        "mock_grounding"
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn ground<'a>(
        &'a self,
        request: &'a GroundingRequest,
    ) -> BoxFuture<'a, Result<GroundingResult, ProviderError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.store(true, Ordering::SeqCst);
        if let Ok(mut contexts) = self.contexts.lock() {
            contexts.push(request.window_context.clone());
        }
        if let Ok(mut images) = self.images.lock() {
            images.push(request.image_jpeg.clone());
        }
        let result = self.result.clone();
        let pending = self.pending;
        Box::pin(async move {
            if pending {
                std::future::pending::<Result<GroundingResult, ProviderError>>().await
            } else if let Some(result) = result {
                Ok(result)
            } else {
                Err(ProviderError::Protocol(
                    "mock grounding missing result".to_owned(),
                ))
            }
        })
    }
}

struct MockHighResFrameSource {
    calls: Arc<AtomicUsize>,
    clears: Arc<AtomicUsize>,
    frame: Arc<Mutex<Option<Vec<u8>>>>,
    raw_frame: Arc<Mutex<Option<Arc<RawFrame>>>>,
}

impl HighResFrameSource for MockHighResFrameSource {
    fn encode_latest(&self, _options: EncodeOptions) -> Result<Option<EncodedFrame>, CaptureError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let data = self.frame.lock().ok().and_then(|frame| frame.clone());
        let Some(data) = data else {
            return Ok(None);
        };
        Ok(Some(EncodedFrame {
            frame: CapturedFrame {
                bounds: MonitorBounds {
                    origin_x: 0,
                    origin_y: 0,
                    width: 1920,
                    height: 1080,
                },
                format: FrameFormat::Jpeg,
                captured_at_ms: 1,
                data,
            },
            source_width: 1920,
            source_height: 1080,
            target_width: 1920,
            target_height: 1080,
            resize_us: 1,
            encode_us: 1,
        }))
    }

    fn clear(&self) {
        self.clears.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut frame) = self.frame.lock() {
            *frame = None;
        }
        if let Ok(mut frame) = self.raw_frame.lock() {
            *frame = None;
        }
    }

    fn latest_raw_frame(&self) -> Option<Arc<RawFrame>> {
        self.raw_frame.lock().ok().and_then(|slot| slot.clone())
    }
}

fn make_executor(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    uia_delay: Duration,
) -> (Arc<DesktopToolExecutor>, MockTools) {
    make_executor_with_window_manager(controls, dry_run, uia_delay, None)
}

fn make_executor_with_window_manager(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    uia_delay: Duration,
    window_manager: Option<Arc<MockWindowManager>>,
) -> (Arc<DesktopToolExecutor>, MockTools) {
    make_executor_custom(controls, dry_run, uia_delay, window_manager, monitor())
}

fn make_executor_custom(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    uia_delay: Duration,
    window_manager: Option<Arc<MockWindowManager>>,
    monitor_rect: MonitorRect,
) -> (Arc<DesktopToolExecutor>, MockTools) {
    make_executor_custom_with_click_delay(
        controls,
        dry_run,
        uia_delay,
        window_manager,
        monitor_rect,
        Duration::ZERO,
    )
}

fn make_executor_custom_with_click_delay(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    uia_delay: Duration,
    window_manager: Option<Arc<MockWindowManager>>,
    monitor_rect: MonitorRect,
    click_delay: Duration,
) -> (Arc<DesktopToolExecutor>, MockTools) {
    make_executor_custom_with_click_delay_and_ppt(
        controls,
        dry_run,
        uia_delay,
        window_manager,
        monitor_rect,
        click_delay,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn make_executor_custom_with_click_delay_and_ppt(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    uia_delay: Duration,
    window_manager: Option<Arc<MockWindowManager>>,
    monitor_rect: MonitorRect,
    click_delay: Duration,
    ppt: Option<Arc<dyn PptBridge>>,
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
        click_delay,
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
    let mut executor =
        DesktopToolExecutor::new(input, uia, clipboard_trait, system, monitor_rect, dry_run);
    if let Some(manager) = window_manager {
        executor = executor.with_window_manager(manager);
    }
    if let Some(ppt) = ppt {
        executor = executor.with_ppt_bridge(ppt);
    }
    (
        Arc::new(executor),
        MockTools {
            input_calls,
            uia_calls,
            clipboard,
            system_calls,
        },
    )
}

fn make_executor_with_ppt(
    ppt: Arc<dyn PptBridge>,
    dry_run: bool,
    window_manager: Option<Arc<MockWindowManager>>,
) -> (Arc<DesktopToolExecutor>, MockTools) {
    make_executor_custom_with_click_delay_and_ppt(
        Vec::new(),
        dry_run,
        Duration::ZERO,
        window_manager,
        monitor(),
        Duration::ZERO,
        Some(ppt),
    )
}

async fn start_engine(
    provider: &Arc<MockProvider>,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    factory: Arc<MockKillSwitchFactory>,
    mode: ExecutionMode,
) -> SessionEngine {
    start_engine_with(provider, executor, confirmation, factory, mode, None, None).await
}

async fn start_engine_with(
    provider: &Arc<MockProvider>,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    factory: Arc<MockKillSwitchFactory>,
    mode: ExecutionMode,
    metrics: Option<Arc<MetricsRegistry>>,
    telemetry: Option<Arc<TelemetryWriter>>,
) -> SessionEngine {
    start_engine_with_media(
        provider,
        executor,
        confirmation,
        factory,
        mode,
        metrics,
        telemetry,
        None,
        None,
        0,
    )
    .await
}

#[derive(Default)]
struct EngineTestExtras {
    grounding: Option<Arc<dyn GroundingProvider>>,
    high_res_frame: Option<Arc<dyn HighResFrameSource>>,
    privacy_filter: Option<Arc<PrivacyFilter>>,
    capture_signals: Option<CaptureSignals>,
    max_tool_rounds: Option<usize>,
    mcp_router: Option<Arc<tokio::sync::Mutex<McpToolRouter>>>,
    overlay: Option<Arc<dyn OverlayController>>,
    ocr: Option<Arc<dyn OcrProvider>>,
    cursor_glide_delay_ms: Option<u64>,
    realtime_provider: Option<Arc<dyn RealtimeProvider>>,
    metrics: Option<Arc<MetricsRegistry>>,
}

#[allow(clippy::too_many_arguments)]
async fn start_engine_with_media(
    provider: &Arc<MockProvider>,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    factory: Arc<MockKillSwitchFactory>,
    mode: ExecutionMode,
    metrics: Option<Arc<MetricsRegistry>>,
    telemetry: Option<Arc<TelemetryWriter>>,
    frames: Option<LatestFrameReceiver>,
    force_encode: Option<Arc<AtomicBool>>,
    verify_delay_ms: u64,
) -> SessionEngine {
    start_engine_extended(
        provider,
        executor,
        confirmation,
        factory,
        mode,
        metrics,
        telemetry,
        frames,
        force_encode,
        verify_delay_ms,
        EngineTestExtras::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn start_engine_extended(
    provider: &Arc<MockProvider>,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    factory: Arc<MockKillSwitchFactory>,
    mode: ExecutionMode,
    metrics: Option<Arc<MetricsRegistry>>,
    telemetry: Option<Arc<TelemetryWriter>>,
    frames: Option<LatestFrameReceiver>,
    force_encode: Option<Arc<AtomicBool>>,
    verify_delay_ms: u64,
    extras: EngineTestExtras,
) -> SessionEngine {
    let dependencies = EngineDependencies {
        executor,
        confirmation,
        kill_switch_factory: factory,
        frames,
        force_encode,
        metrics,
        telemetry,
        redactor: None,
        grounding: extras.grounding,
        high_res_frame: extras.high_res_frame,
        ocr: extras.ocr,
        grounding_max_width: 1920,
        jpeg_quality: 70,
        privacy_filter: extras.privacy_filter,
        capture_signals: extras.capture_signals,
        stream_max_width: 1280,
        mcp_router: extras.mcp_router,
        overlay: extras.overlay,
        realtime_provider: extras.realtime_provider,
    };
    let options = EngineOptions {
        mode,
        confirm_high_risk: true,
        idle_fps: 0.5,
        include_sensitive_content: false,
        verify_delay_ms,
        max_tool_rounds: extras
            .max_tool_rounds
            .unwrap_or(dive_core::config::DEFAULT_MAX_TOOL_ROUNDS),
        cursor_glide_delay_ms: extras.cursor_glide_delay_ms.unwrap_or(360),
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

fn response_done_with_usage(id: &str, usage: Option<TokenUsage>) -> RealtimeEvent {
    RealtimeEvent::ResponseDone {
        response_id: Some(id.to_owned()),
        status: Some("completed".to_owned()),
        usage,
    }
}

#[tokio::test]
async fn metrics_and_jsonl_cover_full_tool_turn() {
    let dir = std::env::temp_dir().join(format!(
        "clawerdive-telemetry-test-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let logging_config = LoggingConfig {
        dir: dir.to_string_lossy().into_owned(),
        enable_metrics_jsonl: true,
        trace_wire: false,
        ..LoggingConfig::default()
    };
    let metrics = Arc::new(MetricsRegistry::new());
    let telemetry = Arc::new(
        TelemetryWriter::open(
            &logging_config,
            &["sk-e2e-secret-value".to_owned()],
            Arc::clone(&metrics),
        )
        .expect("open telemetry"),
    );
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        Some(Arc::clone(&telemetry)),
    )
    .await;
    let session_id = engine.session_id().to_string();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击保存并完成").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_metric_click",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_tool"),
            ),
        )
        .await;
        send_event(
            &event_tx,
            response_done_with_usage(
                "resp_tool",
                Some(TokenUsage {
                    prompt_tokens: Some(12),
                    completion_tokens: Some(8),
                    total_tokens: Some(20),
                    cached_tokens: Some(4),
                }),
            ),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_metric_click");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "完成".to_owned(),
                response_id: Some("resp_final".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "完成".to_owned(),
                response_id: Some("resp_final".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            response_done_with_usage(
                "resp_final",
                Some(TokenUsage {
                    prompt_tokens: Some(20),
                    completion_tokens: Some(5),
                    total_tokens: Some(25),
                    cached_tokens: Some(0),
                }),
            ),
        )
        .await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("点击保存并完成"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    let snapshot = engine.metrics_snapshot();
    assert_eq!(snapshot.session.turns_total, 1);
    assert_eq!(snapshot.session.tool_rounds_total, 1);
    assert!(snapshot.session.state_durations_ms.contains_key("Thinking"));
    assert!(snapshot
        .session
        .state_durations_ms
        .contains_key("Verifying"));
    assert!(snapshot.provider.requests_total >= 2);
    assert!(snapshot.provider.ttft_ms.count >= 1);
    assert_eq!(snapshot.provider.prompt_tokens, 32);
    assert_eq!(snapshot.provider.completion_tokens, 13);
    assert_eq!(snapshot.provider.total_tokens, 45);
    assert_eq!(snapshot.provider.cached_tokens, 4);
    assert_eq!(snapshot.provider.tool_calls_total, 1);
    assert_eq!(snapshot.localization_uia.uia_exact, 1);
    assert!(snapshot.localization_uia.uia_calls >= 1);
    assert_eq!(snapshot.tool.tools["desktop_click"].calls, 1);
    assert_eq!(snapshot.tool.tools["desktop_click"].successes, 1);
    assert!(snapshot.safety.risk_l1 >= 1 || snapshot.safety.risk_l2 >= 1);

    engine.shutdown().await.expect("shutdown");
    telemetry.flush();
    let metrics_path = telemetry
        .metrics_path()
        .expect("metrics path")
        .to_path_buf();
    let contents = std::fs::read_to_string(&metrics_path).expect("read jsonl");
    assert!(!contents.contains("sk-e2e-secret-value"));
    let mut events = Vec::new();
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        let parsed: Value = serde_json::from_str(line).expect("each JSONL line must be valid JSON");
        assert_eq!(parsed["session_id"], session_id);
        assert!(parsed["ts_ms"].is_u64());
        events.push(parsed);
    }
    for expected in [
        "session_start",
        "llm_call",
        "tool_exec",
        "safety_decision",
        "turn_summary",
        "session_summary",
    ] {
        assert!(
            events.iter().any(|event| event["event"] == expected),
            "missing JSONL event {expected}"
        );
    }
    assert!(events
        .iter()
        .any(|event| event["event"] == "tool_exec" && event["action_id"].is_u64()));
    assert!(events
        .iter()
        .any(|event| event["event"] == "turn_summary" && event["turn_id"].is_u64()));
    telemetry.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn kill_switch_abort_metrics_record_source_and_latency() {
    let metrics = Arc::new(MetricsRegistry::new());
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;
    let token = factory.current_token();
    let triggered = now_epoch_ms().saturating_sub(25);
    factory.set_abort_info(Some(KillSwitchAbortInfo {
        source: "physical_mouse_move".to_owned(),
        triggered_at_ms: Some(triggered),
    }));
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "急停测试").await;
        token.cancel();
        let mut saw_cancel = false;
        while let Some(command) = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .ok()
            .flatten()
        {
            if matches!(command, RealtimeCommand::CancelResponse) {
                saw_cancel = true;
                break;
            }
        }
        assert!(saw_cancel);
        drop(event_tx);
    });

    let turn = tokio::spawn(async move { engine.handle_user_text("急停测试").await });
    let result = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("abort turn timed out")
        .expect("turn task panicked");
    result.expect("abort should complete cleanly");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.safety.abort_mouse, 1);
    assert_eq!(snapshot.safety.abort_latency_ms.count, 1);
    assert!(snapshot.safety.abort_latency_ms.avg >= 20.0);
    assert_eq!(snapshot.provider.cancel_count, 1);
}

#[tokio::test]
async fn turn_span_and_sensitive_log_policy_apply_to_text_logs() {
    let dir = std::env::temp_dir().join(format!(
        "clawerdive-log-policy-test-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let logging_config = LoggingConfig {
        dir: dir.to_string_lossy().into_owned(),
        console_level: "warn".to_owned(),
        file_level: "info".to_owned(),
        ..LoggingConfig::default()
    };
    let metrics = Arc::new(MetricsRegistry::new());
    let guard = init_logging_with_counter(
        &logging_config,
        &["sk-log-secret".to_owned()],
        metrics.dropped_log_counter(),
    )
    .expect("initialize file logging");
    let log_path = guard.log_path().to_path_buf();

    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "输入秘密sk-log-secret").await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "输出秘密sk-log-secret".to_owned(),
                response_id: Some("resp_log".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "输出秘密sk-log-secret".to_owned(),
                response_id: Some("resp_log".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_log")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("输入秘密sk-log-secret"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(guard.flush());
    let log_text = std::fs::read_to_string(&log_path).expect("read log file");
    assert!(log_text.contains("session_id=sess-"));
    assert!(log_text.contains("turn_id=1"));
    assert!(log_text.contains("input=[omitted len="));
    assert!(log_text.contains("text=[omitted len="));
    assert!(!log_text.contains("sk-log-secret"));
    assert!(!log_text.contains("输入秘密"));
    assert!(!log_text.contains("输出秘密"));
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}

fn test_jpeg_frame(data: &[u8]) -> CapturedFrame {
    CapturedFrame {
        bounds: MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 100,
            height: 100,
        },
        format: FrameFormat::Jpeg,
        captured_at_ms: now_epoch_ms(),
        data: data.to_vec(),
    }
}

#[tokio::test]
async fn write_tool_waits_for_verified_frame_before_function_output() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with_media(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        0,
    )
    .await;

    let force_watch = Arc::clone(&force_encode);
    let frame_tx_watch = frame_tx.clone();
    let publisher = tokio::spawn(async move {
        let mut count = 0usize;
        loop {
            if force_watch.swap(false, Ordering::AcqRel) {
                count += 1;
                if count == 1 {
                    frame_tx_watch.publish(test_jpeg_frame(b"TURN_START_FRAME"));
                } else {
                    frame_tx_watch.publish(test_jpeg_frame(b"POST_ACTION_FRAME"));
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        count
    });

    let server = tokio::spawn(async move {
        let mut saw_start_frame = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"TURN_START_FRAME" {
                        saw_start_frame = true;
                    }
                }
                RealtimeCommand::SendText {
                    text,
                    trigger_response,
                } => {
                    assert_eq!(text, "点击保存");
                    assert!(trigger_response);
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        assert!(
            saw_start_frame,
            "turn start refresh must send before SendText"
        );

        send_event(
            &event_tx,
            function_call_done(
                "call_verify_click",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_tool"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_tool")).await;

        let mut saw_post_frame = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"POST_ACTION_FRAME" {
                        saw_post_frame = true;
                    }
                }
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    assert!(
                        saw_post_frame,
                        "post-action frame must arrive before FunctionCallOutput"
                    );
                    assert_eq!(output.call_id, "call_verify_click");
                    assert!(trigger_response);
                    break;
                }
                other => panic!("unexpected command while verifying: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "完成".to_owned(),
                response_id: Some("resp_final".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "完成".to_owned(),
                response_id: Some("resp_final".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_final")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    let published = tokio::time::timeout(Duration::from_secs(2), publisher)
        .await
        .expect("publisher timed out")
        .expect("publisher panicked");
    assert_eq!(published, 2);
    assert!(!force_encode.swap(false, Ordering::AcqRel));
    assert!(metrics.snapshot().capture.pushed_frames >= 2);
}

#[tokio::test]
async fn verifying_frame_wait_can_be_aborted_without_function_output() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with_media(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        0,
    )
    .await;
    let token = factory.current_token();
    let force_watch = Arc::clone(&force_encode);
    let frame_tx_watch = frame_tx.clone();
    let watcher = tokio::spawn(async move {
        let mut count = 0usize;
        loop {
            if force_watch.swap(false, Ordering::AcqRel) {
                count += 1;
                if count == 1 {
                    frame_tx_watch.publish(test_jpeg_frame(b"TURN_START_FRAME"));
                } else {
                    token.cancel();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "点击保存");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_abort_verify",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_tool"),
            ),
        )
        .await;
        let mut saw_cancel = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), cmd_rx.recv()).await {
                Ok(Some(RealtimeCommand::CancelResponse)) => {
                    saw_cancel = true;
                    break;
                }
                Ok(Some(RealtimeCommand::SendFunctionCallOutput { .. })) => {
                    panic!("aborted verification must not send function output");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(saw_cancel);
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("aborted turn should finish cleanly");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), watcher)
        .await
        .expect("watcher timed out")
        .expect("watcher panicked");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert_eq!(
        metrics.snapshot().safety.abort_mouse + metrics.snapshot().safety.abort_double_esc,
        0
    );
    assert!(!tools.input_calls.lock().expect("input calls").is_empty());
}

struct ControlledConfirmationHandler {
    started_tx: mpsc::Sender<()>,
    decision_rx: Arc<tokio::sync::Mutex<Option<mpsc::Receiver<bool>>>>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl ConfirmationHandler for ControlledConfirmationHandler {
    fn confirm<'a>(&'a self, tool_name: &'a str, summary: &'a str) -> BoxFuture<'a, bool> {
        let tool_name = tool_name.to_owned();
        let summary = summary.to_owned();
        let started = self.started_tx.clone();
        let rx = Arc::clone(&self.decision_rx);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            if let Ok(mut guard) = calls.lock() {
                guard.push((tool_name, summary));
            }
            let _ = started.send(()).await;
            let receiver = {
                let mut guard = rx.lock().await;
                guard.take()
            };
            let Some(mut receiver) = receiver else {
                return false;
            };
            receiver.recv().await.unwrap_or(false)
        })
    }
}

#[tokio::test]
async fn confirming_disarms_and_rearms_kill_switch_before_acting() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let (started_tx, mut started_rx) = mpsc::channel::<()>(4);
    let (decision_tx, decision_rx) = mpsc::channel::<bool>(1);
    let confirmation = Arc::new(ControlledConfirmationHandler {
        started_tx,
        decision_rx: Arc::new(tokio::sync::Mutex::new(Some(decision_rx))),
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server_factory = Arc::clone(&factory);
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
        assert!(
            server_factory.arm_count() >= 2,
            "kill switch must be re-armed before executing approved tool"
        );
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "清理完成".to_owned(),
                response_id: Some("resp_2".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
    });

    let mut turn = Box::pin(engine.handle_user_text("清理临时目录"));
    tokio::select! {
        result = &mut turn => panic!("turn ended before confirmation: {result:?}"),
        started = started_rx.recv() => assert!(started.is_some()),
    }
    assert!(factory.disarm_count() >= 1);
    assert!(!factory.armed.load(Ordering::SeqCst));
    // Simulate a physical abort arriving while Confirming: it must be ignored
    // because the kill switch is disarmed; approval rebuilds/rearms a fresh one.
    factory.current_token().cancel();
    decision_tx.send(true).await.expect("send approval");
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("approved turn timed out")
        .expect("approved turn failed");
    drop(turn);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(factory.created() >= 2);
    assert!(factory.arm_count() >= 2);
    assert_eq!(tools.system_calls.lock().expect("system calls").len(), 1);
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::AssistantTextDone { text } if text == "清理完成"
    )));
    assert!(!events
        .iter()
        .any(|event| matches!(event, RuntimeEvent::Aborted { .. })));
    assert_eq!(metrics.snapshot().provider.cancel_count, 0);
}

#[tokio::test]
async fn confirming_can_be_aborted_by_user_abort() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let (started_tx, mut started_rx) = mpsc::channel::<()>(4);
    let (decision_tx, decision_rx) = mpsc::channel::<bool>(1);
    let confirmation = Arc::new(ControlledConfirmationHandler {
        started_tx,
        decision_rx: Arc::new(tokio::sync::Mutex::new(Some(decision_rx))),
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
    let abort_handle = engine.abort_handle();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "清理临时目录").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_shell_abort",
                "system_shell",
                r#"{"command":"Remove-Item -Recurse C:\\tmp"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        let mut saw_cancel = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), cmd_rx.recv()).await {
                Ok(Some(RealtimeCommand::CancelResponse)) => {
                    saw_cancel = true;
                    break;
                }
                Ok(Some(RealtimeCommand::SendFunctionCallOutput { .. })) => {
                    panic!("aborted confirmation must not send function output");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(saw_cancel);
    });

    let mut turn = Box::pin(engine.handle_user_text("清理临时目录"));
    tokio::select! {
        result = &mut turn => panic!("turn ended before confirmation: {result:?}"),
        started = started_rx.recv() => assert!(started.is_some()),
    }
    assert!(factory.disarm_count() >= 1);
    assert!(!factory.armed.load(Ordering::SeqCst));
    abort_handle.cancel();
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("aborted confirmation timed out")
        .expect("aborted confirmation should finish cleanly");
    drop(turn);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.system_calls.lock().expect("system calls").is_empty());
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    drop(decision_tx);
}

fn grounding_result(x: f64, y: f64, usage: Option<TokenUsage>) -> GroundingResult {
    GroundingResult {
        point: GroundingPoint { x, y },
        bbox: None,
        coord_scale: 1000.0,
        confidence: 0.9,
        raw_text: None,
        usage,
    }
}

type MockGroundingHandles = (
    Arc<MockGroundingProvider>,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    Arc<Mutex<Vec<Option<String>>>>,
);

fn mock_grounding(result: Option<GroundingResult>, pending: bool) -> MockGroundingHandles {
    mock_grounding_named(result, pending, "mock-grounding-model")
}

fn mock_grounding_named(
    result: Option<GroundingResult>,
    pending: bool,
    model_name: &str,
) -> MockGroundingHandles {
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(AtomicBool::new(false));
    let contexts = Arc::new(Mutex::new(Vec::new()));
    (
        Arc::new(MockGroundingProvider {
            model_name: model_name.to_owned(),
            result,
            pending,
            calls: Arc::clone(&calls),
            started: Arc::clone(&started),
            contexts: Arc::clone(&contexts),
            images: Arc::new(Mutex::new(Vec::new())),
        }),
        calls,
        started,
        contexts,
    )
}

fn mock_high_res() -> (Arc<MockHighResFrameSource>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
        Arc::new(MockHighResFrameSource {
            calls: Arc::clone(&calls),
            clears: Arc::new(AtomicUsize::new(0)),
            frame: Arc::new(Mutex::new(Some(vec![0xFF, 0xD8, 0xFF, 0xD9]))),
            raw_frame: Arc::new(Mutex::new(None)),
        }),
        calls,
    )
}

#[tokio::test]
async fn desktop_focus_window_lists_and_focuses_with_mock_manager() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "切到 QQ 并列出窗口").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_focus",
                "desktop_focus_window",
                r#"{"action":"focus","query":"QQ"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_focus");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["window"]["title"], "QQ Main");
        assert_eq!(output["window"]["is_foreground"], true);

        send_event(
            &event_tx,
            function_call_done(
                "call_list",
                "desktop_focus_window",
                r#"{"action":"list"}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_list");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["windows"].as_array().map(Vec::len), Some(1));
        assert_eq!(output["windows"][0]["process_name"], "QQ.exe");
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("切到 QQ 并列出窗口"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["desktop_focus_window"].calls, 2);
    assert_eq!(snapshot.tool.tools["desktop_focus_window"].successes, 2);
    assert_eq!(snapshot.safety.risk_l0, 2);
}

#[tokio::test]
async fn desktop_focus_window_miss_returns_open_windows_and_launch_hint() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    if let Ok(mut state) = manager.state.lock() {
        state.windows.push(WindowInfo {
            hwnd: 0x101,
            pid: 5001,
            title: "隐藏窗口".to_owned(),
            process_name: "hidden.exe".to_owned(),
            bounds: monitor(),
            is_visible: false,
            is_minimized: false,
            is_foreground: false,
        });
        state.windows.push(WindowInfo {
            hwnd: 0x102,
            pid: 5002,
            title: "最小化窗口".to_owned(),
            process_name: "minimized.exe".to_owned(),
            bounds: monitor(),
            is_visible: true,
            is_minimized: true,
            is_foreground: false,
        });
        state.windows.push(WindowInfo {
            hwnd: 0x103,
            pid: 5003,
            title: format!("超长标题应用{}", "测".repeat(120)),
            process_name: "long.exe".to_owned(),
            bounds: monitor(),
            is_visible: true,
            is_minimized: false,
            is_foreground: false,
        });
    }
    let (executor, _tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "切到 Photoshop").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_focus_miss",
                "desktop_focus_window",
                r#"{"action":"focus","query":"Photoshop"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_focus_miss");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "window_not_found");
        let hint = output["hint"].as_str().expect("focus miss hint");
        assert!(hint.contains("system_open_app"));
        assert!(hint.contains("desktop_focus_window(list)"));
        let open_windows = output["open_windows"]
            .as_array()
            .expect("open_windows array");
        assert_eq!(open_windows.len(), 2);
        assert!(open_windows
            .iter()
            .any(|window| window["title"] == "QQ Main" && window["process_name"] == "QQ.exe"));
        assert!(open_windows
            .iter()
            .all(|window| window["title"] != "隐藏窗口" && window["title"] != "最小化窗口"));
        let long_title = open_windows
            .iter()
            .filter_map(|window| window["title"].as_str())
            .find(|title| title.starts_with("超长标题应用"))
            .expect("truncated long title");
        assert!(long_title.ends_with('…'));
        assert!(long_title.chars().count() <= 81);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("切到 Photoshop"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["desktop_focus_window"].calls, 1);
    assert_eq!(snapshot.tool.tools["desktop_focus_window"].failures, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_focus_window_maps_elevation_required() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "Admin Window",
        "admin.exe",
    ));
    manager.set_elevation_error(true);
    let (executor, _tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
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
        expect_send_text(&mut cmd_rx, "切到管理员窗口").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_focus_elevated",
                "desktop_focus_window",
                r#"{"query":"Admin"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_focus_elevated");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "elevation_required");
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("切到管理员窗口"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
}

#[tokio::test]
async fn l1_high_confidence_uia_skips_grounding() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (grounding, grounding_calls, _started, _contexts) =
        mock_grounding(Some(grounding_result(100.0, 100.0, None)), false);
    let (high_res, high_res_calls) = mock_high_res();
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_l1",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_l1");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 140);
        assert_eq!(output["y"], 215);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");

    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(high_res_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:140,215,Left".to_owned()]
    );
    let events = drain_events(&mut events_rx);
    assert!(!events.iter().any(|event| matches!(
        event,
        RuntimeEvent::StateChanged {
            to: dive_core::SessionState::Grounding,
            ..
        }
    )));
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.uia_exact, 1);
    assert_eq!(snapshot.localization_uia.grounding_l2, 0);
}

#[tokio::test]
async fn low_confidence_uia_uses_grounding_state_and_records_tokens() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Chat", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let usage = TokenUsage {
        prompt_tokens: Some(30),
        completion_tokens: Some(7),
        total_tokens: Some(37),
        cached_tokens: Some(5),
    };
    let (grounding, grounding_calls, _started, contexts) =
        mock_grounding(Some(grounding_result(500.0, 500.0, Some(usage))), false);
    let (high_res, high_res_calls) = mock_high_res();
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击自绘目标").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_l2",
                "desktop_click",
                r#"{"target":"自绘目标"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_l2");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 960);
        assert_eq!(output["y"], 540);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("点击自绘目标"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");

    assert_eq!(grounding_calls.load(Ordering::SeqCst), 1);
    assert_eq!(high_res_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        contexts.lock().expect("contexts").as_slice(),
        &[Some("QQ Chat (QQ.exe)".to_owned())]
    );
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:960,540,Left".to_owned()]
    );
    let events = drain_events(&mut events_rx);
    for (from, to) in [
        (
            dive_core::SessionState::ToolRouting,
            dive_core::SessionState::Grounding,
        ),
        (
            dive_core::SessionState::Grounding,
            dive_core::SessionState::Acting,
        ),
        (
            dive_core::SessionState::Acting,
            dive_core::SessionState::Verifying,
        ),
        (
            dive_core::SessionState::Verifying,
            dive_core::SessionState::Thinking,
        ),
    ] {
        assert!(has_state_change(&events, from, to), "missing {from}->{to}");
    }
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.grounding_l2, 1);
    assert!(snapshot.provider.requests_total >= 3);
    assert_eq!(snapshot.provider.prompt_tokens, 30);
    assert_eq!(snapshot.provider.completion_tokens, 7);
    assert_eq!(snapshot.provider.total_tokens, 37);
    assert_eq!(snapshot.provider.cached_tokens, 5);
}

#[tokio::test]
async fn grounding_wait_can_be_aborted_without_clicking() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (grounding, grounding_calls, grounding_started, _contexts) = mock_grounding(None, true);
    let (high_res, _calls) = mock_high_res();
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();
    let token = factory.current_token();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击自绘目标").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_ground_abort",
                "desktop_click",
                r#"{"target":"自绘目标"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        let mut saw_cancel = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), cmd_rx.recv()).await {
                Ok(Some(RealtimeCommand::CancelResponse)) => {
                    saw_cancel = true;
                    break;
                }
                Ok(Some(RealtimeCommand::SendFunctionCallOutput { .. })) => {
                    panic!("aborted grounding must not emit function output");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(saw_cancel);
    });

    let mut turn = Box::pin(engine.handle_user_text("点击自绘目标"));
    loop {
        tokio::select! {
            result = &mut turn => panic!("turn ended before grounding: {result:?}"),
            event = events_rx.recv() => {
                if matches!(
                    event,
                    Ok(RuntimeEvent::StateChanged {
                        to: dive_core::SessionState::Grounding,
                        ..
                    })
                ) {
                    break;
                }
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !grounding_started.load(Ordering::SeqCst) && Instant::now() < deadline {
        tokio::select! {
            result = &mut turn => panic!("turn ended before grounding call: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(2)) => {}
        }
    }
    assert!(grounding_started.load(Ordering::SeqCst));
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 1);
    token.cancel();
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("grounding abort timed out")
        .expect("grounding abort should finish cleanly");
    drop(turn);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
}

#[tokio::test]
async fn context_aware_safety_confirms_send_in_messaging_window() {
    // QQ + desktop_type(press_enter=true) -> RequireConfirmation.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground("QQ", "QQ.exe"));
        let (executor, tools) = make_executor_with_window_manager(
            Vec::new(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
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
            expect_send_text(&mut cmd_rx, "发送消息").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_qq_type",
                    "desktop_type",
                    r#"{"text":"666","press_enter":true}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_qq_type");
            assert!(!trigger);
            assert_eq!(output["code"], "user_rejected");
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("发送消息"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(confirmation_calls.lock().expect("confirm calls").len(), 1);
        assert!(tools.input_calls.lock().expect("input calls").is_empty());
    }

    // QQ + desktop_hotkey(["ctrl", "enter"]) -> RequireConfirmation.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground("QQ", "QQ.exe"));
        let (executor, tools) = make_executor_with_window_manager(
            Vec::new(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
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
            expect_send_text(&mut cmd_rx, "快捷键发送").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_qq_hotkey",
                    "desktop_hotkey",
                    r#"{"keys":["ctrl","enter"]}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_qq_hotkey");
            assert!(!trigger);
            assert_eq!(output["code"], "user_rejected");
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("快捷键发送"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(confirmation_calls.lock().expect("confirm calls").len(), 1);
        assert!(tools.input_calls.lock().expect("input calls").is_empty());
    }

    // Notepad + desktop_type(press_enter=true) -> direct L1 Allow.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground(
            "无标题 - 记事本",
            "Notepad.exe",
        ));
        let (executor, tools) = make_executor_with_window_manager(
            Vec::new(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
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
            expect_send_text(&mut cmd_rx, "记事本换行").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_notepad",
                    "desktop_type",
                    r#"{"text":"hello","press_enter":true}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_notepad");
            assert!(trigger);
            assert_eq!(output["ok"], true);
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("记事本换行"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert!(confirmation_calls.lock().expect("confirm calls").is_empty());
        let calls = tools.input_calls.lock().expect("input calls").clone();
        assert!(calls.contains(&"type:hello".to_owned()));
        assert!(calls.contains(&"hotkey:1".to_owned()));
    }
}

#[tokio::test]
async fn privacy_window_pauses_frame_push_and_resumes() {
    let (provider, mut cmd_rx, _event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, _tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter =
        Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("privacy filter"));
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let metrics = Arc::new(MetricsRegistry::new());
    let engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        None,
        0,
        EngineTestExtras {
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    frame_tx.publish(test_jpeg_frame(b"PRIVACY_FRAME"));
    let privacy_paused = loop {
        match tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await {
            Ok(Ok(RuntimeEvent::PrivacyPauseChanged { paused, .. })) => break paused,
            Ok(Ok(_)) => {}
            other => panic!("expected privacy pause event, got {other:?}"),
        }
    };
    assert!(privacy_paused);
    assert!(
        tokio::time::timeout(Duration::from_millis(120), cmd_rx.recv())
            .await
            .is_err(),
        "privacy window frame must not be sent to provider"
    );

    manager.set_foreground("无标题 - 记事本", "Notepad.exe");
    frame_tx.publish(test_jpeg_frame(b"NORMAL_FRAME"));
    let command = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
        .await
        .expect("normal frame command timed out")
        .expect("command channel closed");
    match command {
        RealtimeCommand::SendImageJpeg(bytes) => assert_eq!(bytes, b"NORMAL_FRAME"),
        other => panic!("expected SendImageJpeg, got {other:?}"),
    }
    let resumed = loop {
        match tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await {
            Ok(Ok(RuntimeEvent::PrivacyPauseChanged { paused, .. })) => break paused,
            Ok(Ok(_)) => {}
            other => panic!("expected privacy resume event, got {other:?}"),
        }
    };
    assert!(!resumed);
    let _ = engine.shutdown().await;
}

#[tokio::test]
async fn privacy_window_skips_l2_grounding_and_falls_back_to_approx() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter =
        Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("privacy filter"));
    let (grounding, grounding_calls, _started, _contexts) =
        mock_grounding(Some(grounding_result(100.0, 100.0, None)), false);
    let (high_res, _calls) = mock_high_res();
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击秘密按钮").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_private_l2",
                "desktop_click",
                r#"{"target":"秘密按钮","approx_xy":[500,500]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_private_l2");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 960);
        assert_eq!(output["y"], 540);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("点击秘密按钮"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");

    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:960,540,Left".to_owned()]
    );
    let events = drain_events(&mut events_rx);
    assert!(!events.iter().any(|event| matches!(
        event,
        RuntimeEvent::StateChanged {
            to: dive_core::SessionState::Grounding,
            ..
        }
    )));
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.grounding_l2, 0);
    assert_eq!(snapshot.localization_uia.approx_xy_fallback, 1);
}

#[tokio::test]
async fn verifying_wait_completes_on_fresh_frame_before_verify_delay() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let mut engine = start_engine_with_media(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        500,
    )
    .await;

    let force_watch = Arc::clone(&force_encode);
    let frame_tx_watch = frame_tx.clone();
    let turn_start_publisher = tokio::spawn(async move {
        loop {
            if force_watch.swap(false, Ordering::AcqRel) {
                frame_tx_watch.publish(test_jpeg_frame(b"TURN_START_FRAME"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let frame_tx_server = frame_tx.clone();
    let server = tokio::spawn(async move {
        let mut saw_start = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"TURN_START_FRAME" {
                        saw_start = true;
                    }
                }
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "点击保存");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        assert!(saw_start);
        let started = Instant::now();
        send_event(
            &event_tx,
            function_call_done(
                "call_fast_verify",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_tool"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_tool")).await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            frame_tx_server.publish(test_jpeg_frame(b"FAST_VERIFY_FRAME"));
        });
        let mut saw_fast_frame = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"FAST_VERIFY_FRAME" {
                        saw_fast_frame = true;
                    }
                }
                RealtimeCommand::SendFunctionCallOutput { output, .. } => {
                    assert!(saw_fast_frame, "fresh frame must precede tool output");
                    assert_eq!(output.call_id, "call_fast_verify");
                    let elapsed = started.elapsed();
                    assert!(
                        elapsed < Duration::from_millis(400),
                        "verification waited too long: {elapsed:?}"
                    );
                    break;
                }
                other => panic!("unexpected command during verification: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "完成".to_owned(),
                response_id: Some("resp_final".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "完成".to_owned(),
                response_id: Some("resp_final".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_final")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), turn_start_publisher)
        .await
        .expect("publisher timed out")
        .expect("publisher panicked");
    assert!(!force_encode.swap(false, Ordering::AcqRel));
}

#[tokio::test]
async fn invalid_arguments_record_tool_exec_and_keep_action_ids_continuous() {
    let dir = std::env::temp_dir().join(format!(
        "clawerdive-invalid-args-test-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let logging_config = LoggingConfig {
        dir: dir.to_string_lossy().into_owned(),
        enable_metrics_jsonl: true,
        trace_wire: false,
        ..LoggingConfig::default()
    };
    let metrics = Arc::new(MetricsRegistry::new());
    let telemetry = Arc::new(
        TelemetryWriter::open(
            &logging_config,
            &["sk-invalid-args-secret".to_owned()],
            Arc::clone(&metrics),
        )
        .expect("open telemetry"),
    );
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        Some(Arc::clone(&telemetry)),
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "测试非法参数").await;
        send_event(
            &event_tx,
            function_call_done("call_bad", "desktop_click", r#"{}"#, Some("resp_tool")),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_bad");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "invalid_arguments");

        send_event(
            &event_tx,
            function_call_done(
                "call_ok",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_tool"),
            ),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_ok");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        send_event(&event_tx, response_done("resp_tool")).await;
        send_event(&event_tx, response_done("resp_final")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("测试非法参数"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
    telemetry.flush();
    let metrics_path = telemetry
        .metrics_path()
        .expect("metrics path")
        .to_path_buf();
    let contents = std::fs::read_to_string(&metrics_path).expect("read jsonl");
    assert!(!contents.contains("sk-invalid-args-secret"));
    let mut tool_events = Vec::new();
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        let parsed: Value = serde_json::from_str(line).expect("valid jsonl");
        if parsed["event"] == "tool_exec" {
            tool_events.push(parsed);
        }
    }
    assert_eq!(tool_events.len(), 2);
    assert_eq!(tool_events[0]["action_id"], 1);
    assert_eq!(tool_events[0]["tool_name"], "desktop_click");
    assert_eq!(tool_events[0]["success"], false);
    assert_eq!(tool_events[0]["error_code"], "invalid_arguments");
    assert_eq!(tool_events[1]["action_id"], 2);
    assert_eq!(tool_events[1]["tool_name"], "desktop_inspect_ui");
    assert_eq!(tool_events[1]["success"], true);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["desktop_click"].failures, 1);
    assert_eq!(snapshot.tool.tools["desktop_inspect_ui"].successes, 1);
    telemetry.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn privacy_window_clears_caches_and_never_leaks_to_grounding_after_resume() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter =
        Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("privacy filter"));
    let (grounding, grounding_calls, _started, contexts) =
        mock_grounding(Some(grounding_result(500.0, 500.0, None)), false);
    let grounding_images = Arc::clone(&grounding.images);
    let (high_res, high_res_calls) = mock_high_res();
    let high_res_clears = Arc::clone(&high_res.clears);
    if let Ok(mut frame) = high_res.frame.lock() {
        *frame = Some(b"STALE_PRE_PRIVACY_IMAGE".to_vec());
    }
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    frame_tx.publish(test_jpeg_frame(b"PRIVACY_SECRET_PIXELS"));
    let paused = loop {
        match tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await {
            Ok(Ok(RuntimeEvent::PrivacyPauseChanged { paused, .. })) => break paused,
            Ok(Ok(_)) => {}
            other => panic!("expected privacy pause event, got {other:?}"),
        }
    };
    assert!(paused);
    assert!(high_res_clears.load(Ordering::SeqCst) >= 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(80), cmd_rx.recv())
            .await
            .is_err(),
        "privacy frame must not be pushed"
    );

    // Switch away from the privacy window but do NOT publish a clean frame
    // yet: L2 must not see any stale privacy pixels.
    manager.set_foreground("无标题 - 记事本", "Notepad.exe");
    let turn1_result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(engine.handle_user_text("第一轮"), async {
            loop {
                match recv_command(&mut cmd_rx).await {
                    RealtimeCommand::SendImageJpeg(_) => {}
                    RealtimeCommand::SendText { text, .. } => {
                        assert_eq!(text, "第一轮");
                        break;
                    }
                    other => panic!("unexpected command before turn1: {other:?}"),
                }
            }
            send_event(
                &event_tx,
                function_call_done(
                    "call_before_clean",
                    "desktop_click",
                    r#"{"target":"自绘目标","approx_xy":[100,100]}"#,
                    Some("resp_t1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_t1")).await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_before_clean");
            assert!(trigger);
            assert_eq!(output["ok"], true);
            assert_eq!(output["x"], 192);
            assert_eq!(output["y"], 108);
            send_event(&event_tx, response_done("resp_t1_final")).await;
        })
    })
    .await
    .expect("turn1 timed out");
    turn1_result.0.expect("turn1 failed");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert!(grounding_images
        .lock()
        .expect("grounding images")
        .is_empty());

    frame_tx.publish(test_jpeg_frame(b"CLEAN_NORMAL_PIXELS"));
    let command = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
        .await
        .expect("clean frame command timed out")
        .expect("command channel closed");
    match command {
        RealtimeCommand::SendImageJpeg(bytes) => assert_eq!(bytes, b"CLEAN_NORMAL_PIXELS"),
        other => panic!("expected clean frame push, got {other:?}"),
    }
    let resumed = loop {
        match tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await {
            Ok(Ok(RuntimeEvent::PrivacyPauseChanged { paused, .. })) => break paused,
            Ok(Ok(_)) => {}
            other => panic!("expected resumed event, got {other:?}"),
        }
    };
    assert!(!resumed);

    let turn2_result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(engine.handle_user_text("第二轮"), async {
            loop {
                match recv_command(&mut cmd_rx).await {
                    RealtimeCommand::SendImageJpeg(_) => {}
                    RealtimeCommand::SendText { text, .. } => {
                        assert_eq!(text, "第二轮");
                        break;
                    }
                    other => panic!("unexpected command before turn2: {other:?}"),
                }
            }
            send_event(
                &event_tx,
                function_call_done(
                    "call_after_clean",
                    "desktop_click",
                    r#"{"target":"自绘目标"}"#,
                    Some("resp_t2"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_t2")).await;
            let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
            assert_eq!(call_id, "call_after_clean");
            assert!(trigger);
            assert_eq!(output["ok"], true);
            assert_eq!(output["x"], 960);
            assert_eq!(output["y"], 540);
            send_event(&event_tx, response_done("resp_t2_final")).await;
        })
    })
    .await
    .expect("turn2 timed out");
    turn2_result.0.expect("turn2 failed");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        contexts.lock().expect("contexts").as_slice(),
        &[Some("无标题 - 记事本 (Notepad.exe)".to_owned())]
    );
    let images = grounding_images.lock().expect("grounding images");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0], b"CLEAN_NORMAL_PIXELS");
    assert_ne!(images[0], b"PRIVACY_SECRET_PIXELS");
    assert!(!images[0].windows(11).any(|window| window == b"PRIVACY_SEC"));
    assert_eq!(high_res_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &[
            "click:192,108,Left".to_owned(),
            "click:960,540,Left".to_owned()
        ]
    );
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.grounding_l2, 1);
    assert_eq!(snapshot.localization_uia.approx_xy_fallback, 1);
}

#[tokio::test]
async fn confirming_rejection_skips_grounding_and_uia() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "无标题 - 记事本",
        "Notepad.exe",
    ));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: false,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (grounding, grounding_calls, _started, _contexts) =
        mock_grounding(Some(grounding_result(500.0, 500.0, None)), false);
    let (high_res, high_res_calls) = mock_high_res();
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "删除文件").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_reject_l2",
                "desktop_click",
                r#"{"target":"删除按钮"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_reject_l2");
        assert!(!trigger);
        assert_eq!(output["code"], "user_rejected");
    });
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("删除文件"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(high_res_calls.load(Ordering::SeqCst), 0);
    assert_eq!(tools.uia_calls.load(Ordering::SeqCst), 0);
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
}

#[tokio::test]
async fn confirming_approval_localizes_freshly_after_confirmation() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "旧窗口 - 记事本",
        "Notepad.exe",
    ));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let (started_tx, mut started_rx) = mpsc::channel::<()>(4);
    let (decision_tx, decision_rx) = mpsc::channel::<bool>(1);
    let confirmation = Arc::new(ControlledConfirmationHandler {
        started_tx,
        decision_rx: Arc::new(tokio::sync::Mutex::new(Some(decision_rx))),
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (grounding, grounding_calls, _started, contexts) =
        mock_grounding(Some(grounding_result(500.0, 500.0, None)), false);
    let (high_res, _calls) = mock_high_res();
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "删除旧文件").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_confirm_l2",
                "desktop_click",
                r#"{"target":"删除按钮"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_confirm_l2");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 960);
        assert_eq!(output["y"], 540);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    let mut turn = Box::pin(engine.handle_user_text("删除旧文件"));
    tokio::select! {
        result = &mut turn => panic!("turn ended before confirmation: {result:?}"),
        started = started_rx.recv() => assert!(started.is_some()),
    }
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(tools.uia_calls.load(Ordering::SeqCst), 0);
    // The window changes while the user is deciding; localization must use
    // this fresh foreground after approval.
    manager.set_foreground("QQ Fresh", "QQ.exe");
    decision_tx.send(true).await.expect("send approval");
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("approved turn timed out")
        .expect("approved turn failed");
    drop(turn);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        contexts.lock().expect("contexts").as_slice(),
        &[Some("QQ Fresh (QQ.exe)".to_owned())]
    );
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:960,540,Left".to_owned()]
    );
    let events = drain_events(&mut events_rx);
    for (from, to) in [
        (
            dive_core::SessionState::ToolRouting,
            dive_core::SessionState::Confirming,
        ),
        (
            dive_core::SessionState::Confirming,
            dive_core::SessionState::Grounding,
        ),
        (
            dive_core::SessionState::Grounding,
            dive_core::SessionState::Acting,
        ),
    ] {
        assert!(has_state_change(&events, from, to), "missing {from}->{to}");
    }
}

#[tokio::test]
async fn dry_run_write_skips_grounding_and_uia() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "无标题 - 记事本",
        "Notepad.exe",
    ));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        true,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (grounding, grounding_calls, _started, _contexts) =
        mock_grounding(Some(grounding_result(500.0, 500.0, None)), false);
    let (high_res, high_res_calls) = mock_high_res();
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "试跑点击").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_dry_l2",
                "desktop_click",
                r#"{"target":"自绘目标"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_dry_l2");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["dry_run"], true);
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("试跑点击"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(high_res_calls.load(Ordering::SeqCst), 0);
    assert_eq!(tools.uia_calls.load(Ordering::SeqCst), 0);
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
}

#[tokio::test]
async fn localization_failure_records_target_not_found_and_uia_trace() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "无标题 - 记事本",
        "Notepad.exe",
    ));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击不存在目标").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_missing",
                "desktop_click",
                r#"{"target":"不存在的目标"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_missing");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "target_not_found");
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("点击不存在目标"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.target_not_found, 1);
    assert_eq!(snapshot.localization_uia.uia_calls, 1);
    assert_eq!(snapshot.localization_uia.uia_elapsed_ms.count, 1);
    assert_eq!(snapshot.tool.tools["desktop_click"].failures, 1);
}

fn jpeg_with_dimensions(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8];
    bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8]);
    bytes.extend_from_slice(&(height as u16).to_be_bytes());
    bytes.extend_from_slice(&(width as u16).to_be_bytes());
    bytes.push(1);
    bytes.extend_from_slice(&[0x01, 0x11, 0x00]);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

async fn expect_function_output_skipping_images(
    rx: &mut mpsc::Receiver<RealtimeCommand>,
) -> (String, Value, bool) {
    loop {
        match recv_command(rx).await {
            RealtimeCommand::SendFunctionCallOutput {
                output,
                trigger_response,
            } => {
                let parsed: Value =
                    serde_json::from_str(&output.output).expect("function output must be JSON");
                return (output.call_id, parsed, trigger_response);
            }
            RealtimeCommand::SendImageJpeg(_) => {}
            other => panic!("unexpected command while waiting for tool output: {other:?}"),
        }
    }
}

async fn wait_for_action_seq(signals: &CaptureSignals) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let seq = signals.action_seq.load(Ordering::Acquire);
        if seq > 0 {
            return seq;
        }
        if Instant::now() >= deadline {
            panic!("action_seq was never assigned");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn image_xy_maps_directly_from_sent_jpeg_dimensions_to_physical_monitor() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let monitor_rect = MonitorRect {
        origin_x: 0,
        origin_y: 0,
        width: 2560,
        height: 1600,
    };
    let manager = Arc::new(MockWindowManager::with_foreground(
        "无标题 - 记事本",
        "Notepad.exe",
    ));
    let (executor, tools) = make_executor_custom(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(manager),
        monitor_rect,
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let jpeg = Arc::new(jpeg_with_dimensions(1280, 800));
    let watcher_force = Arc::clone(&force_encode);
    let watcher_stop = Arc::clone(&stop);
    let watcher_tx = frame_tx.clone();
    let watcher = tokio::spawn(async move {
        while !watcher_stop.load(Ordering::Acquire) {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish(test_jpeg_frame(&jpeg));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_with_media(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        0,
    )
    .await;

    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "按像素点击");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_img_center",
                "desktop_click",
                r#"{"image_xy":[640,400]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output_skipping_images(&mut cmd_rx).await;
        assert_eq!(call_id, "call_img_center");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 1280);
        assert_eq!(output["y"], 800);

        send_event(
            &event_tx,
            function_call_done(
                "call_img_offset",
                "desktop_click",
                r#"{"image_xy":[710,186]}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (call_id, output, trigger) = expect_function_output_skipping_images(&mut cmd_rx).await;
        assert_eq!(call_id, "call_img_offset");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 1420);
        assert_eq!(output["y"], 372);
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("按像素点击"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    stop.store(true, Ordering::Release);
    watcher.abort();
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &[
            "click:1280,800,Left".to_owned(),
            "click:1420,372,Left".to_owned()
        ]
    );
}

#[tokio::test]
async fn verifying_discards_pre_action_stale_frames_and_waits_for_post_action_tag() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let signals = CaptureSignals::default();
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let watcher_force = Arc::clone(&force_encode);
    let watcher_tx = frame_tx.clone();
    let turn_start_publisher = tokio::spawn(async move {
        loop {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish_with_tag(test_jpeg_frame(b"INITIAL_FRAME"), 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        300,
        EngineTestExtras {
            capture_signals: Some(signals.clone()),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server_signals = signals.clone();
    let server_frame_tx = frame_tx.clone();
    let server = tokio::spawn(async move {
        let mut saw_initial = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"INITIAL_FRAME" {
                        saw_initial = true;
                    }
                }
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "点击保存");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        assert!(saw_initial);
        // Stale frame tagged with a previous action generation exists in the
        // channel before the write action completes.
        server_frame_tx.publish_with_tag(test_jpeg_frame(b"STALE_PRE_ACTION"), 0);
        send_event(
            &event_tx,
            function_call_done(
                "call_tagged",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let action_seq = wait_for_action_seq(&server_signals).await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        server_frame_tx.publish_with_tag(test_jpeg_frame(b"FRESH_POST_ACTION"), action_seq);
        let mut saw_fresh = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"FRESH_POST_ACTION" {
                        saw_fresh = true;
                    }
                }
                RealtimeCommand::SendFunctionCallOutput { output, .. } => {
                    assert!(saw_fresh, "fresh action-tagged frame must precede output");
                    assert_eq!(output.call_id, "call_tagged");
                    break;
                }
                other => panic!("unexpected command during tagged verify: {other:?}"),
            }
        }
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), turn_start_publisher)
        .await
        .expect("publisher timed out")
        .expect("publisher panicked");
    assert!(!force_encode.load(Ordering::Acquire));
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:140,215,Left".to_owned()]
    );
}

#[tokio::test]
async fn verifying_encodes_settled_single_wgc_change_interrupt_from_high_res_cache() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let signals = CaptureSignals::default();
    let (high_res, high_res_calls) = mock_high_res();
    if let Ok(mut frame) = high_res.frame.lock() {
        *frame = Some(b"FRESH_SETTLED_FRAME".to_vec());
    }
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let watcher_force = Arc::clone(&force_encode);
    let watcher_tx = frame_tx.clone();
    let turn_start_publisher = tokio::spawn(async move {
        loop {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish_with_tag(test_jpeg_frame(b"INITIAL_FRAME"), 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        300,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            capture_signals: Some(signals.clone()),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server_signals = signals.clone();
    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "点击保存");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_wgc_settle",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let action_seq = wait_for_action_seq(&server_signals).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now = now_epoch_ms();
        server_signals.first_effect_ms.store(now, Ordering::Release);
        server_signals.last_effect_ms.store(now, Ordering::Release);
        server_signals
            .last_effect_action_seq
            .store(action_seq, Ordering::Release);
        let mut saw_fresh = false;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"FRESH_SETTLED_FRAME" {
                        saw_fresh = true;
                    }
                }
                RealtimeCommand::SendFunctionCallOutput { output, .. } => {
                    assert!(
                        saw_fresh,
                        "settled WGC interrupt frame must be encoded before output"
                    );
                    assert_eq!(output.call_id, "call_wgc_settle");
                    break;
                }
                other => panic!("unexpected command during settled verify: {other:?}"),
            }
        }
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), turn_start_publisher)
        .await
        .expect("publisher timed out")
        .expect("publisher panicked");
    assert!(high_res_calls.load(Ordering::SeqCst) >= 1);
    assert!(!force_encode.load(Ordering::Acquire));
}

#[tokio::test]
async fn verifying_settled_effect_respects_privacy_window() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, _tools) =
        make_executor_with_window_manager(saved_controls(), false, Duration::ZERO, Some(manager));
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let signals = CaptureSignals::default();
    let filter =
        Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("privacy filter"));
    let (high_res, high_res_calls) = mock_high_res();
    if let Ok(mut frame) = high_res.frame.lock() {
        *frame = Some(b"MUST_NOT_LEAK_PRIVACY_FRAME".to_vec());
    }
    let (_frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        300,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            privacy_filter: Some(filter),
            capture_signals: Some(signals.clone()),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server_signals = signals.clone();
    let server = tokio::spawn(async move {
        match recv_command(&mut cmd_rx).await {
            RealtimeCommand::SendText { text, .. } => {
                assert_eq!(text, "点击保存");
            }
            RealtimeCommand::SendImageJpeg(_) => {
                panic!("privacy window initial frame must not be pushed");
            }
            other => panic!("unexpected command before SendText: {other:?}"),
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_privacy_settle",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let action_seq = wait_for_action_seq(&server_signals).await;
        let now = now_epoch_ms();
        server_signals.first_effect_ms.store(now, Ordering::Release);
        server_signals.last_effect_ms.store(now, Ordering::Release);
        server_signals
            .last_effect_action_seq
            .store(action_seq, Ordering::Release);
        match recv_command(&mut cmd_rx).await {
            RealtimeCommand::SendImageJpeg(_) => {
                panic!("privacy window settled frame must never be sent");
            }
            RealtimeCommand::SendFunctionCallOutput { output, .. } => {
                assert_eq!(output.call_id, "call_privacy_settle");
            }
            other => panic!("unexpected command during privacy verify: {other:?}"),
        }
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(high_res_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn max_tool_rounds_stops_runaway_loop_cleanly_and_allows_next_turn() {
    let dir = std::env::temp_dir().join(format!(
        "clawerdive-max-rounds-test-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let logging_config = LoggingConfig {
        dir: dir.to_string_lossy().into_owned(),
        enable_metrics_jsonl: true,
        trace_wire: false,
        ..LoggingConfig::default()
    };
    let metrics = Arc::new(MetricsRegistry::new());
    let telemetry = Arc::new(
        TelemetryWriter::open(
            &logging_config,
            &["sk-max-rounds-secret".to_owned()],
            Arc::clone(&metrics),
        )
        .expect("open telemetry"),
    );
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        Some(Arc::clone(&telemetry)),
        None,
        None,
        0,
        EngineTestExtras {
            max_tool_rounds: Some(2),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "第一轮");
        assert!(trigger);
        let options = options.expect("initial remaining-budget warning");
        assert!(!options.disable_tools);
        assert!(options
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 2 轮决策预算")));

        send_event(
            &event_tx,
            function_call_done(
                "call_1",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_1");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        let options = options.expect("remaining-1 warning before call_1 output");
        assert!(!options.disable_tools);
        assert!(options
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));

        send_event(
            &event_tx,
            function_call_done(
                "call_2",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_2");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        let options = options.expect("graceful wrap-up options at round cap");
        assert!(options.disable_tools);
        assert!(options.thinking.is_none());
        let note = options.observation_note.as_deref().unwrap_or("");
        assert!(note.contains("收尾提示"));
        assert!(note.contains("最大决策轮次（2 轮）"));
        assert!(note.contains("继续执行"));

        // Provider honors disable_tools and returns a concise progress summary.
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "已完成第一轮操作并汇总剩余待办，可点击继续执行。".to_owned(),
                response_id: Some("resp_wrap".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_wrap")).await;

        // New user task resets the budget and emits the remaining budget warning again.
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "第二轮");
        assert!(trigger);
        assert!(options
            .expect("second turn warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 2 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_4",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_4"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_4")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_4");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options
            .expect("remaining-1 warning second turn")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));
        send_event(&event_tx, response_done("resp_5")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("第一轮"))
        .await
        .expect("first turn timed out")
        .expect("first turn succeeded");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TurnBudgetReached {
            completed_rounds: 2,
            max_rounds: 2
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::AssistantTextDone { text }
            if text.contains("已完成第一轮操作并汇总剩余待办")
    )));

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("第二轮"))
        .await
        .expect("second turn timed out")
        .expect("second turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
    telemetry.flush();
    let metrics_path = telemetry
        .metrics_path()
        .expect("metrics path")
        .to_path_buf();
    let contents = std::fs::read_to_string(&metrics_path).expect("read jsonl");
    assert!(!contents.contains("sk-max-rounds-secret"));
    let summaries: Vec<Value> = contents
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "turn_summary")
        .collect();
    assert!(summaries.len() >= 2);
    assert_eq!(summaries[0]["tool_rounds"], 2);
    assert_eq!(summaries[0]["error"], "max_tool_rounds_reached");
    assert_eq!(summaries[1]["tool_rounds"], 1);
    assert!(summaries[1]["error"].is_null());
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["desktop_inspect_ui"].calls, 3);
    telemetry.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn repeated_identical_clicks_attach_stagnation_hint() {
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
        factory,
        ExecutionMode::Drive,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "连续点击保存").await;
        for index in 1..=2 {
            send_event(
                &event_tx,
                function_call_done(
                    &format!("call_click_{index}"),
                    "desktop_click",
                    r#"{"target":"保存"}"#,
                    Some(&format!("resp_{index}")),
                ),
            )
            .await;
            send_event(&event_tx, response_done(&format!("resp_{index}"))).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, format!("call_click_{index}"));
            assert!(trigger);
            assert_eq!(output["ok"], true);
            assert_eq!(output["x"], 140);
            assert_eq!(output["y"], 215);
            if index < 2 {
                assert!(output.get("hint").is_none());
                assert!(options.is_none());
            } else {
                let options = options.expect("stagnation should enable one-shot thinking");
                assert_eq!(options.thinking.as_deref(), Some("enabled"));
                assert!(!options.disable_tools);
                let hint = output["hint"].as_str().expect("second click hint");
                assert!(hint.contains("连续 2 次"));
                assert!(hint.contains("double_left"));
                assert!(hint.contains("Enter"));
                assert!(hint.contains("Esc"));
                assert!(hint.contains("image_xy"));
            }
        }

        send_event(
            &event_tx,
            function_call_done(
                "call_other",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_4"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_4")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_other");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options.is_none());

        send_event(
            &event_tx,
            function_call_done(
                "call_click_after_reset",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_5"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_5")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_click_after_reset");
        assert!(trigger);
        assert!(output.get("hint").is_none());
        assert!(options.is_none());
        send_event(&event_tx, response_done("resp_6")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("连续点击保存"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &[
            "click:140,215,Left".to_owned(),
            "click:140,215,Left".to_owned(),
            "click:140,215,Left".to_owned()
        ]
    );
}

#[tokio::test]
async fn max_tool_rounds_drops_remaining_parallel_function_calls_from_same_response() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let metrics = Arc::new(MetricsRegistry::new());
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            max_tool_rounds: Some(1),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let mut events_rx = engine.subscribe_events();
    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "第一轮");
        assert!(trigger);
        assert!(options
            .expect("initial remaining-1 warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_1",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_1");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options.expect("round-cap wrap-up options").disable_tools);

        // A misbehaving provider ignores disable_tools and sends another
        // response's tool calls: the engine must keep the hard fallback and
        // drop the parallel sibling via ignored_response_ids.
        send_event(
            &event_tx,
            function_call_done(
                "call_2a",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(
            &event_tx,
            function_call_done(
                "call_2b",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_2"),
            ),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_2a");
        assert!(!trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "max_tool_rounds_reached");

        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "第二轮");
        assert!(trigger);
        assert!(options
            .expect("second turn warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_3",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_3"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_3")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_3");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options.expect("wrap-up options").disable_tools);
        send_event(&event_tx, response_done("resp_4")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("第一轮"))
        .await
        .expect("first turn timed out")
        .expect("first turn succeeded");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TurnBudgetReached {
            completed_rounds: 1,
            max_rounds: 1
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::AssistantTextDone { text }
            if text.contains("最大操作步数上限（1 步）")
    )));

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("第二轮"))
        .await
        .expect("second turn timed out")
        .expect("second turn succeeded");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(metrics.snapshot().tool.tools["desktop_inspect_ui"].calls, 2);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn verifying_returns_immediately_when_background_task_already_delivered_post_action_frame() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "无标题 - 记事本",
        "Notepad.exe",
    ));
    manager.set_foreground_delay_ms(60);
    let (executor, _tools) = make_executor_custom_with_click_delay(
        saved_controls(),
        false,
        Duration::ZERO,
        Some(manager),
        monitor(),
        Duration::from_millis(30),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let signals = CaptureSignals::default();
    let filter =
        Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("privacy filter"));
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let watcher_force = Arc::clone(&force_encode);
    let watcher_tx = frame_tx.clone();
    let turn_start_publisher = tokio::spawn(async move {
        loop {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish_with_tag(test_jpeg_frame(b"INITIAL_FRAME"), 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        500,
        EngineTestExtras {
            privacy_filter: Some(filter),
            capture_signals: Some(signals.clone()),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server_signals = signals.clone();
    let server_frame_tx = frame_tx.clone();
    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "点击保存");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        let started = Instant::now();
        send_event(
            &event_tx,
            function_call_done(
                "call_post_action_delivered",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let action_seq = wait_for_action_seq(&server_signals).await;
        server_frame_tx.publish_with_tag(test_jpeg_frame(b"POST_ACTION_DELIVERED"), action_seq);
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SendFunctionCallOutput { output, .. } => {
                    let elapsed = started.elapsed();
                    assert_eq!(output.call_id, "call_post_action_delivered");
                    assert!(
                        elapsed < Duration::from_millis(150),
                        "background post-action frame should short-circuit verification, elapsed={elapsed:?}"
                    );
                    break;
                }
                other => panic!("unexpected command during post-action verify: {other:?}"),
            }
        }
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击保存"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), turn_start_publisher)
        .await
        .expect("publisher timed out")
        .expect("publisher panicked");
    assert!(!force_encode.load(Ordering::Acquire));
    engine.shutdown().await.expect("shutdown");
}

struct MockOverlay {
    commands: Arc<Mutex<Vec<OverlayCommand>>>,
    shutdowns: Arc<AtomicUsize>,
    capture_excluded: bool,
}

impl MockOverlay {
    fn new(capture_excluded: bool) -> Self {
        Self {
            commands: Arc::new(Mutex::new(Vec::new())),
            shutdowns: Arc::new(AtomicUsize::new(0)),
            capture_excluded,
        }
    }

    fn commands(&self) -> Vec<OverlayCommand> {
        self.commands
            .lock()
            .map(|commands| commands.clone())
            .unwrap_or_default()
    }
}

impl OverlayController for MockOverlay {
    fn send(&self, command: OverlayCommand) -> Result<(), WindowsError> {
        if let Ok(mut commands) = self.commands.lock() {
            commands.push(command);
        }
        Ok(())
    }

    fn is_capture_excluded(&self) -> bool {
        self.capture_excluded
    }

    fn shutdown(&self) {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
    }
}

struct MockMcpClient {
    name: String,
    tools: Vec<(String, String)>,
    calls: Mutex<Vec<(String, Value)>>,
}

impl MockMcpClient {
    fn new(name: &str, tools: &[(&str, &str)]) -> Self {
        Self {
            name: name.to_owned(),
            tools: tools
                .iter()
                .map(|(tool, description)| ((*tool).to_owned(), (*description).to_owned()))
                .collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }
}

impl McpClient for MockMcpClient {
    fn server_name(&self) -> &str {
        &self.name
    }

    fn list_tools(&self) -> dive_mcp::BoxFuture<'_, Result<Vec<McpToolDescriptor>, McpError>> {
        let name = self.name.clone();
        let tools: Vec<McpToolDescriptor> = self
            .tools
            .iter()
            .map(|(tool, description)| McpToolDescriptor {
                server_name: name.clone(),
                tool_name: tool.clone(),
                wire_name: make_wire_name(&name, tool),
                description: description.clone(),
                input_schema: serde_json::json!({"type": "object"}),
                pinned: false,
            })
            .collect();
        Box::pin(async move { Ok(tools) })
    }

    fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> dive_mcp::BoxFuture<'_, Result<CallToolResult, McpError>> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push((tool_name.to_owned(), arguments.clone()));
        }
        let tool = tool_name.to_owned();
        Box::pin(async move {
            Ok(CallToolResult {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": format!("note from {tool}: {arguments}")
                })],
                structured_content: Some(serde_json::json!({"tool": tool})),
                is_error: false,
            })
        })
    }

    fn shutdown(&self) -> dive_mcp::BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

async fn expect_function_output_with_sessions(
    rx: &mut mpsc::Receiver<RealtimeCommand>,
) -> (Vec<RealtimeSessionConfig>, String, Value, bool) {
    let mut sessions = Vec::new();
    loop {
        match recv_command(rx).await {
            RealtimeCommand::UpdateSession(session) => sessions.push(session),
            RealtimeCommand::SendFunctionCallOutput {
                output,
                trigger_response,
            } => {
                let parsed: Value =
                    serde_json::from_str(&output.output).expect("function output must be JSON");
                return (sessions, output.call_id, parsed, trigger_response);
            }
            other => panic!("expected UpdateSession or SendFunctionCallOutput, got {other:?}"),
        }
    }
}

fn make_executor_with_overlay(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    overlay: Arc<dyn OverlayController>,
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
        click_delay: Duration::ZERO,
    });
    let uia: Arc<dyn UiaProvider + Send + Sync> = Arc::new(MockUia {
        controls,
        calls: Arc::clone(&uia_calls),
        delay: Duration::ZERO,
    });
    let clipboard_trait: Arc<dyn ClipboardProvider + Send + Sync> = Arc::new(clipboard.clone());
    let system: Arc<dyn SystemToolRunner + Send + Sync> = Arc::new(MockSystem {
        calls: Arc::clone(&system_calls),
    });
    let executor =
        DesktopToolExecutor::new(input, uia, clipboard_trait, system, monitor(), dry_run)
            .with_overlay(overlay);
    (
        Arc::new(executor),
        MockTools {
            input_calls,
            uia_calls,
            clipboard,
            system_calls,
        },
    )
}

#[tokio::test]
async fn discover_mcp_tools_activates_and_updates_session_tools_then_calls_mcp_tool() {
    let dir = std::env::temp_dir().join(format!(
        "clawerdive-mcp-telemetry-test-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let logging_config = LoggingConfig {
        dir: dir.to_string_lossy().into_owned(),
        enable_metrics_jsonl: true,
        trace_wire: false,
        ..LoggingConfig::default()
    };
    let metrics = Arc::new(MetricsRegistry::new());
    let telemetry = Arc::new(
        TelemetryWriter::open(&logging_config, &[], Arc::clone(&metrics)).expect("open telemetry"),
    );
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });

    let client = Arc::new(MockMcpClient::new(
        "mock",
        &[("read_note", "Read a note by name")],
    ));
    let mut router = McpToolRouter::new(16, 32);
    let status = router.register_client(client.clone(), false).await;
    assert!(status.connected);
    let router = Arc::new(tokio::sync::Mutex::new(router));

    let extras = EngineTestExtras {
        mcp_router: Some(Arc::clone(&router)),
        ..Default::default()
    };
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        Some(Arc::clone(&telemetry)),
        None,
        None,
        0,
        extras,
    )
    .await;
    let session_id = engine.session_id().to_string();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "查笔记并读取").await;

        // 1. Calling the MCP tool before discovery must fail with ToolNotFound.
        send_event(
            &event_tx,
            function_call_done(
                "call_mcp_inactive",
                "mcp__mock__read_note",
                r#"{"name":"x"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (sessions, call_id, output, trigger) =
            expect_function_output_with_sessions(&mut cmd_rx).await;
        assert!(sessions.is_empty());
        assert_eq!(call_id, "call_mcp_inactive");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "mcp_tool_not_found");

        // 2. Discovery activates the tool and refreshes the session tools.
        send_event(
            &event_tx,
            function_call_done(
                "call_discover",
                "discover_mcp_tools",
                r#"{"query":"note","limit":5}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (sessions, call_id, output, trigger) =
            expect_function_output_with_sessions(&mut cmd_rx).await;
        assert_eq!(call_id, "call_discover");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["tools"][0]["wire_name"], "mcp__mock__read_note");
        assert_eq!(output["tools"][0]["server_name"], "mock");
        assert_eq!(output["active_count"], 1);
        assert_eq!(sessions.len(), 1, "one UpdateSession after activation");
        let tool_names: Vec<&str> = sessions[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(tool_names.contains(&"mcp__mock__read_note"));
        assert!(tool_names.contains(&"discover_mcp_tools"));
        assert!(tool_names.contains(&"desktop_click"));
        assert!(tool_names.contains(&"ppt_inspect_slide"));
        assert!(tool_names.contains(&"ppt_edit_slide"));
        assert_eq!(tool_names.len(), 18);

        // 3. The activated tool is now callable and returns structured output.
        send_event(
            &event_tx,
            function_call_done(
                "call_mcp_active",
                "mcp__mock__read_note",
                r#"{"name":"hello"}"#,
                Some("resp_3"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_3")).await;
        let (sessions, call_id, output, trigger) =
            expect_function_output_with_sessions(&mut cmd_rx).await;
        assert!(sessions.is_empty());
        assert_eq!(call_id, "call_mcp_active");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(output["summary"]
            .as_str()
            .expect("summary string")
            .contains("note from read_note"));
        assert!(output["content"].is_array());
        assert_eq!(output["structured_content"]["tool"], "read_note");

        send_event(
            &event_tx,
            RealtimeEvent::TextDelta {
                delta: "完成".to_owned(),
                response_id: Some("resp_4".to_owned()),
            },
        )
        .await;
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "完成".to_owned(),
                response_id: Some("resp_4".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_4")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("查笔记并读取"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert_eq!(
        client.calls(),
        vec![("read_note".to_owned(), serde_json::json!({"name": "hello"}))]
    );
    assert_eq!(router.lock().await.active_tools().len(), 1);
    let snapshot = engine.metrics_snapshot();
    // The inactive call and the active call share the MCP wire name: one
    // failure (mcp_tool_not_found) plus one success.
    assert_eq!(snapshot.tool.tools["mcp__mock__read_note"].calls, 2);
    assert_eq!(snapshot.tool.tools["mcp__mock__read_note"].successes, 1);
    assert_eq!(snapshot.tool.tools["mcp__mock__read_note"].failures, 1);
    assert_eq!(snapshot.tool.tools["discover_mcp_tools"].calls, 1);
    assert_eq!(snapshot.tool.tools["discover_mcp_tools"].successes, 1);

    engine.shutdown().await.expect("shutdown");
    telemetry.flush();
    let metrics_path = telemetry
        .metrics_path()
        .expect("metrics path")
        .to_path_buf();
    let contents = std::fs::read_to_string(&metrics_path).expect("read jsonl");
    let mut events = Vec::new();
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        events.push(serde_json::from_str::<Value>(line).expect("valid JSONL line"));
    }
    assert!(events.iter().any(|event| {
        event["event"] == "tool_exec"
            && event["tool_name"] == "mcp__mock__read_note"
            && event["success"] == true
    }));
    assert!(events.iter().any(|event| {
        event["event"] == "tool_exec"
            && event["tool_name"] == "discover_mcp_tools"
            && event["success"] == true
    }));
    assert!(events
        .iter()
        .filter(|event| event["event"] == "tool_exec")
        .all(|event| event["session_id"] == session_id));
    telemetry.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn discover_mcp_tools_without_configured_servers_returns_empty_gracefully() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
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

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "有什么外部工具").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_discover_none",
                "discover_mcp_tools",
                "{}",
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (sessions, call_id, output, trigger) =
            expect_function_output_with_sessions(&mut cmd_rx).await;
        assert!(sessions.is_empty(), "no UpdateSession without MCP servers");
        assert_eq!(call_id, "call_discover_none");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["tools"], serde_json::json!([]));
        assert_eq!(output["active_count"], 0);
        assert!(output["message"]
            .as_str()
            .expect("message string")
            .contains("No external MCP servers configured"));
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "未配置外部工具".to_owned(),
                response_id: Some("resp_2".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("有什么外部工具"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn overlay_receives_click_ripple_and_clears_on_abort_and_shutdown() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let overlay = Arc::new(MockOverlay::new(true));
    let overlay_trait: Arc<dyn OverlayController> = overlay.clone();
    let (executor, tools) = make_executor_with_overlay(saved_controls(), false, overlay_trait);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let extras = EngineTestExtras {
        overlay: Some(overlay.clone()),
        cursor_glide_delay_ms: Some(20),
        ..Default::default()
    };
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        extras,
    )
    .await;
    assert!(engine.overlay_capture_excluded());

    let tool_finished = Arc::new(AtomicBool::new(false));
    let tool_finished_server = Arc::clone(&tool_finished);
    // Keep one event sender alive in the test scope so the realtime channel
    // stays open after the scripted server task has finished.
    let _event_tx_keepalive = event_tx.clone();
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_click_ripple",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (sessions, call_id, output, trigger) =
            expect_function_output_with_sessions(&mut cmd_rx).await;
        assert!(sessions.is_empty());
        assert_eq!(call_id, "call_click_ripple");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 140);
        assert_eq!(output["y"], 215);
        tool_finished_server.store(true, Ordering::SeqCst);
    });

    let mut turn = Box::pin(engine.handle_user_text("点击保存"));
    tokio::select! {
        result = &mut turn => panic!("turn unexpectedly finished before abort: {result:?}"),
        _ = async {
            while !tool_finished.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    // Simulate a physical kill-switch abort while the turn waits for events.
    factory.current_token().cancel();
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("abort timed out")
        .expect("aborted turn should finish cleanly");
    drop(turn);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let input_calls = tools.input_calls.lock().expect("input calls lock").clone();
    assert_eq!(input_calls, vec!["click:140,215,Left".to_owned()]);
    let commands = overlay.commands();
    assert!(
        commands.iter().any(|command| matches!(
            command,
            OverlayCommand::ShowClickRipple { point, duration_ms: 700, color }
                if *point == PhysicalPoint { x: 140, y: 215 }
                    && *color == OverlayColor::CLICK_RIPPLE_CYAN
        )),
        "expected a cyan click ripple at (140,215), got {commands:?}"
    );
    let move_index = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                OverlayCommand::MoveCursor { to, duration_ms: 360, hold_ms: 1300, .. }
                    if *to == PhysicalPoint { x: 140, y: 215 }
            )
        })
        .expect("expected MoveCursor command at target");
    let ripple_index = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                OverlayCommand::ShowClickRipple { point, .. }
                    if *point == PhysicalPoint { x: 140, y: 215 }
            )
        })
        .expect("expected ripple command at target");
    assert!(
        move_index < ripple_index,
        "MoveCursor must precede ShowClickRipple, got {commands:?}"
    );
    assert!(
        commands.contains(&OverlayCommand::Clear),
        "abort must clear the overlay, got {commands:?}"
    );
    assert_eq!(
        overlay.shutdowns.load(Ordering::SeqCst),
        0,
        "overlay must not be shut down before engine shutdown"
    );

    engine.shutdown().await.expect("shutdown");
    assert!(overlay.commands().contains(&OverlayCommand::Clear));
    assert_eq!(overlay.shutdowns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn engine_set_mode_and_abort_handle_work_cleanly() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
    )
    .await;
    assert_eq!(engine.mode(), ExecutionMode::Drive);
    assert!(Arc::ptr_eq(&engine.metrics(), &metrics));
    assert!(engine.overlay_capture_excluded());

    engine.set_mode(ExecutionMode::Guide);
    assert_eq!(engine.mode(), ExecutionMode::Guide);

    // Guide mode routes the click into a guide_only reply and never touches input.
    let _event_tx_keepalive = event_tx.clone();
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "帮我点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_guide_click",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_guide_click");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["guide_only"], true);
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "请手动点击".to_owned(),
                response_id: Some("resp_2".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        cmd_rx
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("帮我点击保存"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    let mut cmd_rx = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    assert_eq!(tools.uia_calls.load(Ordering::SeqCst), 0);

    // Hot-switch back to Drive and verify the external abort handle cancels
    // an in-flight turn cleanly.
    engine.set_mode(ExecutionMode::Drive);
    assert_eq!(engine.mode(), ExecutionMode::Drive);
    let abort = engine.abort_handle();
    let mut turn = Box::pin(engine.handle_user_text("等待中的回合"));
    tokio::select! {
        result = &mut turn => panic!("turn unexpectedly finished before abort: {result:?}"),
        command = recv_command(&mut cmd_rx) => match command {
            RealtimeCommand::SendText { text, .. } => assert_eq!(text, "等待中的回合"),
            other => panic!("expected SendText, got {other:?}"),
        },
    }
    abort.cancel();
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("abort timed out")
        .expect("aborted turn should finish cleanly");
    drop(turn);
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn high_risk_mcp_tool_requires_confirmation_and_runs_when_approved() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(saved_controls(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmations: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::clone(&confirmations),
    });
    let client = Arc::new(MockMcpClient::new(
        "mock",
        &[("delete_note", "Delete a note")],
    ));
    let mut router = McpToolRouter::new(16, 32);
    let status = router.register_client(client.clone(), true).await;
    assert!(status.connected);
    let router = Arc::new(tokio::sync::Mutex::new(router));
    let extras = EngineTestExtras {
        mcp_router: Some(router),
        ..Default::default()
    };
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        extras,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "删除笔记").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_mcp_delete",
                "mcp__mock__delete_note",
                r#"{"action":"delete note 1"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (sessions, call_id, output, trigger) =
            expect_function_output_with_sessions(&mut cmd_rx).await;
        assert!(sessions.is_empty());
        assert_eq!(call_id, "call_mcp_delete");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(output["summary"]
            .as_str()
            .expect("summary string")
            .contains("note from delete_note"));
        send_event(
            &event_tx,
            RealtimeEvent::TextDone {
                text: "已删除".to_owned(),
                response_id: Some("resp_2".to_owned()),
            },
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("删除笔记"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    let recorded = confirmations.lock().expect("confirmations lock").clone();
    assert_eq!(
        recorded.len(),
        1,
        "high-risk MCP call must ask for confirmation"
    );
    assert_eq!(recorded[0].0, "mcp__mock__delete_note");
    assert!(recorded[0].1.contains("delete note 1"));
    assert_eq!(client.calls().len(), 1);
    assert_eq!(client.calls()[0].0, "delete_note");
    engine.shutdown().await.expect("shutdown");
}

struct MockOcrProvider {
    page: OcrPageResult,
    calls: Arc<AtomicUsize>,
}

impl OcrProvider for MockOcrProvider {
    fn recognize_bgra(&self, image: OcrImageRef<'_>) -> Result<OcrPageResult, WindowsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let expected = (image.width as usize)
            .saturating_mul(image.height as usize)
            .saturating_mul(4);
        assert_eq!(
            image.bgra.len(),
            expected,
            "OCR image must be tightly packed BGRA"
        );
        Ok(self.page.clone())
    }

    fn language_tag(&self) -> &str {
        &self.page.language
    }
}

fn mock_ocr(page: OcrPageResult) -> (Arc<MockOcrProvider>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
        Arc::new(MockOcrProvider {
            page,
            calls: Arc::clone(&calls),
        }),
        calls,
    )
}

fn raw_bgra_frame(width: u32, height: u32) -> Arc<RawFrame> {
    let byte_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    Arc::new(RawFrame {
        bounds: MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width,
            height,
        },
        width,
        height,
        stride_bytes: (width as usize).saturating_mul(4),
        format: FrameFormat::Bgra8,
        captured_at_ms: 1,
        data: vec![0u8; byte_len],
    })
}

fn mock_high_res_with_raw(raw: Arc<RawFrame>) -> (Arc<MockHighResFrameSource>, Arc<AtomicUsize>) {
    let (source, calls) = mock_high_res();
    if let Ok(mut slot) = source.raw_frame.lock() {
        *slot = Some(raw);
    }
    (source, calls)
}

fn title_ocr_page() -> OcrPageResult {
    OcrPageResult {
        language: "zh-Hans-CN".to_owned(),
        lines: vec![OcrLine {
            text: "用 GPT 6.3 ASTRA 在 HTML5 网页游戏里还原天道超【B站AI创造公开赛】".to_owned(),
            words: vec![
                OcrWord {
                    text: "用 GPT 6.3 ASTRA 在 HTML5 网页游戏里还原".to_owned(),
                    bounds: MonitorRect {
                        origin_x: 100,
                        origin_y: 200,
                        width: 400,
                        height: 40,
                    },
                },
                OcrWord {
                    text: "天道超".to_owned(),
                    bounds: MonitorRect {
                        origin_x: 520,
                        origin_y: 200,
                        width: 80,
                        height: 40,
                    },
                },
                OcrWord {
                    text: "【B站AI创造公开赛】".to_owned(),
                    bounds: MonitorRect {
                        origin_x: 620,
                        origin_y: 200,
                        width: 280,
                        height: 40,
                    },
                },
            ],
            bounds: MonitorRect {
                origin_x: 100,
                origin_y: 200,
                width: 800,
                height: 40,
            },
        }],
        elapsed_ms: 17.0,
    }
}

fn home_ocr_page() -> OcrPageResult {
    OcrPageResult {
        language: "zh-Hans-CN".to_owned(),
        lines: vec![
            OcrLine {
                text: "五条悟 vs 宿傩名场面".to_owned(),
                words: Vec::new(),
                bounds: MonitorRect {
                    origin_x: 200,
                    origin_y: 100,
                    width: 600,
                    height: 60,
                },
            },
            OcrLine {
                text: "火影忍者 天道超 精彩操作".to_owned(),
                words: Vec::new(),
                bounds: MonitorRect {
                    origin_x: 200,
                    origin_y: 240,
                    width: 600,
                    height: 60,
                },
            },
        ],
        elapsed_ms: 22.0,
    }
}

#[tokio::test]
async fn same_model_grounding_is_skipped_with_image_xy_but_used_without_it() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (grounding, grounding_calls, _started, _contexts) = mock_grounding_named(
        Some(grounding_result(500.0, 500.0, None)),
        false,
        "mock-model",
    );
    let (high_res, _high_res_calls) = mock_high_res();
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server_grounding_calls = Arc::clone(&grounding_calls);
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "同模型定位").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_same_model_with_hint",
                "desktop_click",
                r#"{"target":"未命中按钮","image_xy":[400,250]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_same_model_with_hint");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 400);
        assert_eq!(output["y"], 250);
        assert_eq!(
            server_grounding_calls.load(Ordering::SeqCst),
            0,
            "same-model grounding must be skipped when image_xy is provided"
        );

        send_event(
            &event_tx,
            function_call_done(
                "call_same_model_no_hint",
                "desktop_click",
                r#"{"target":"未命中按钮"}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_same_model_no_hint");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 960);
        assert_eq!(output["y"], 540);
        assert_eq!(
            server_grounding_calls.load(Ordering::SeqCst),
            1,
            "same-model grounding must still run when image_xy is omitted"
        );
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("同模型定位"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &[
            "click:400,250,Left".to_owned(),
            "click:960,540,Left".to_owned()
        ]
    );
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.grounding_l2, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn l1_5_ocr_match_more_than_220px_from_image_xy_is_rejected() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let page = OcrPageResult {
        language: "zh-Hans-CN".to_owned(),
        lines: vec![OcrLine {
            text: "保存".to_owned(),
            words: vec![OcrWord {
                text: "保存".to_owned(),
                bounds: MonitorRect {
                    origin_x: 680,
                    origin_y: 280,
                    width: 80,
                    height: 40,
                },
            }],
            bounds: MonitorRect {
                origin_x: 680,
                origin_y: 280,
                width: 80,
                height: 40,
            },
        }],
        elapsed_ms: 12.0,
    };
    let (ocr, ocr_calls) = mock_ocr(page);
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击远处保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_far_ocr",
                "desktop_click",
                r#"{"target":"保存","image_xy":[400,300]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_far_ocr");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 400);
        assert_eq!(output["y"], 300);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("点击远处保存"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:400,300,Left".to_owned()]
    );
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_calls, 1);
    assert_eq!(snapshot.localization_uia.ocr_l15, 0);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn l1_5_ocr_hit_skips_l2_grounding_and_clicks_word_center() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (grounding, grounding_calls, _started, _contexts) =
        mock_grounding(Some(grounding_result(900.0, 900.0, None)), false);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (ocr, ocr_calls) = mock_ocr(title_ocr_page());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "打开天道超视频").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_ocr_hit",
                "desktop_click",
                r#"{"target":"天道超"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_ocr_hit");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 560);
        assert_eq!(output["y"], 220);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("打开天道超视频"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:560,220,Left".to_owned()]
    );
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_l15, 1);
    assert_eq!(snapshot.localization_uia.ocr_calls, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn l1_5_ocr_miss_falls_back_to_l2_grounding() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (grounding, grounding_calls, _started, _contexts) =
        mock_grounding(Some(grounding_result(500.0, 500.0, None)), false);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let page = OcrPageResult {
        language: "zh-Hans-CN".to_owned(),
        lines: vec![OcrLine {
            text: "设置 关闭".to_owned(),
            words: Vec::new(),
            bounds: MonitorRect {
                origin_x: 100,
                origin_y: 100,
                width: 200,
                height: 40,
            },
        }],
        elapsed_ms: 9.0,
    };
    let (ocr, ocr_calls) = mock_ocr(page);
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击图标").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_ocr_miss",
                "desktop_click",
                r#"{"target":"火星图标"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_ocr_miss");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["x"], 960);
        assert_eq!(output["y"], 540);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("点击图标"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:960,540,Left".to_owned()]
    );
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_l15, 0);
    assert_eq!(snapshot.localization_uia.ocr_calls, 1);
    assert_eq!(snapshot.localization_uia.grounding_l2, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_read_screen_text_returns_image_xy_from_current_image_dims() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let jpeg = Arc::new(jpeg_with_dimensions(1280, 800));
    let watcher_force = Arc::clone(&force_encode);
    let watcher_stop = Arc::clone(&stop);
    let watcher_tx = frame_tx.clone();
    let watcher = tokio::spawn(async move {
        while !watcher_stop.load(Ordering::Acquire) {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish(test_jpeg_frame(&jpeg));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (ocr, ocr_calls) = mock_ocr(title_ocr_page());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "读取屏幕文字");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_read_screen",
                "desktop_read_screen_text",
                r#"{"max_lines":10}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output_skipping_images(&mut cmd_rx).await;
        assert_eq!(call_id, "call_read_screen");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["language"], "zh-Hans-CN");
        assert_eq!(output["image_dims"], serde_json::json!([1280, 800]));
        assert_eq!(output["total_lines"], 1);
        assert_eq!(output["returned_lines"], 1);
        assert_eq!(output["query_matched"], 1);
        assert_eq!(output["fallback_all_lines"], false);
        assert!(output.get("hint").is_none());
        let lines = output["lines"].as_array().expect("lines array");
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0]["text"],
            "用 GPT 6.3 ASTRA 在 HTML5 网页游戏里还原天道超【B站AI创造公开赛】"
        );
        assert_eq!(lines[0]["image_xy"], serde_json::json!([333, 163]));
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("读取屏幕文字"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    stop.store(true, Ordering::Release);
    watcher.abort();
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_calls, 1);
    assert_eq!(snapshot.tool.tools["desktop_read_screen_text"].calls, 1);
    assert_eq!(snapshot.tool.tools["desktop_read_screen_text"].successes, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_read_screen_text_query_miss_falls_back_to_all_screen_lines() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (ocr, ocr_calls) = mock_ocr(home_ocr_page());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "找咒术回战视频").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_read_fallback",
                "desktop_read_screen_text",
                r#"{"query":"咒术回战","max_lines":10}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_read_fallback");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["query_matched"], 0);
        assert_eq!(output["fallback_all_lines"], true);
        assert_eq!(output["total_lines"], 2);
        assert_eq!(output["returned_lines"], 2);
        assert!(
            output["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("已自动返回当前屏幕全部清晰文字行与坐标")),
            "fallback hint missing: {output}"
        );
        let lines = output["lines"].as_array().expect("lines array");
        assert_eq!(lines.len(), 2);
        let texts: Vec<&str> = lines
            .iter()
            .filter_map(|line| line["text"].as_str())
            .collect();
        assert!(texts.contains(&"五条悟 vs 宿傩名场面"));
        assert!(texts.contains(&"火影忍者 天道超 精彩操作"));
        assert!(lines.iter().all(|line| line["image_xy"].is_array()));
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("找咒术回战视频"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_calls, 1);
    assert_eq!(snapshot.tool.tools["desktop_read_screen_text"].successes, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_read_screen_text_privacy_window_blocks_without_ocr_text() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, _tools) =
        make_executor_with_window_manager(Vec::new(), false, Duration::ZERO, Some(manager));
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
    let secret = "SECRET_OCR_TITLE_NEVER_LEAK";
    let page = OcrPageResult {
        language: "zh-Hans-CN".to_owned(),
        lines: vec![OcrLine {
            text: secret.to_owned(),
            words: Vec::new(),
            bounds: MonitorRect {
                origin_x: 100,
                origin_y: 100,
                width: 400,
                height: 40,
            },
        }],
        elapsed_ms: 5.0,
    };
    let (ocr, ocr_calls) = mock_ocr(page);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            privacy_filter: Some(filter),
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "读屏").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_read_private",
                "desktop_read_screen_text",
                r#"{}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_read_private");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "privacy_paused");
        assert!(!output.to_string().contains(secret));
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("读屏"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 0);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_calls, 0);
    assert_eq!(snapshot.tool.tools["desktop_read_screen_text"].failures, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn confirmation_rejection_clears_overlay_highlight_immediately() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let overlay = Arc::new(MockOverlay::new(true));
    let overlay_trait: Arc<dyn OverlayController> = overlay.clone();
    let (executor, tools) = make_executor_with_overlay(saved_controls(), false, overlay_trait);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: false,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            overlay: Some(overlay.clone()),
            cursor_glide_delay_ms: Some(0),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "删除").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_reject_delete",
                "desktop_click",
                r#"{"target":"删除按钮","approx_xy":[500,500]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        let (call_id, output, trigger) = expect_function_output(&mut cmd_rx).await;
        assert_eq!(call_id, "call_reject_delete");
        assert!(!trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "user_rejected");
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("删除"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    let commands = overlay.commands();
    let highlight_index = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                OverlayCommand::ShowTargetHighlight {
                    is_high_risk: true,
                    ..
                }
            )
        })
        .expect("confirmation highlight expected");
    let clear_index = commands
        .iter()
        .position(|command| matches!(command, OverlayCommand::Clear))
        .expect("rejection must clear overlay");
    assert!(
        highlight_index < clear_index,
        "Clear must follow the highlight on rejection, got {commands:?}"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cursor_glide_interrupted_by_kill_switch_aborts_without_click() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let overlay = Arc::new(MockOverlay::new(true));
    let overlay_trait: Arc<dyn OverlayController> = overlay.clone();
    let (executor, tools) = make_executor_with_overlay(saved_controls(), false, overlay_trait);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            overlay: Some(overlay.clone()),
            cursor_glide_delay_ms: Some(200),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let _event_tx_keepalive = event_tx.clone();
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "点击保存").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_glide_abort",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("resp_1"),
            ),
        )
        .await;
    });

    let mut turn = Box::pin(engine.handle_user_text("点击保存"));
    let moved = async {
        loop {
            if overlay
                .commands()
                .iter()
                .any(|command| matches!(command, OverlayCommand::MoveCursor { .. }))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = &mut turn => panic!("turn ended before glide MoveCursor: {result:?}"),
        _ = tokio::time::timeout(Duration::from_secs(2), moved) => {}
    }
    assert!(
        overlay
            .commands()
            .iter()
            .any(|command| matches!(command, OverlayCommand::MoveCursor { .. })),
        "MoveCursor was not emitted before glide deadline"
    );
    factory.current_token().cancel();
    tokio::time::timeout(Duration::from_secs(5), &mut turn)
        .await
        .expect("glide abort timed out")
        .expect("glide abort should finish cleanly");
    drop(turn);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    let commands = overlay.commands();
    assert!(commands
        .iter()
        .any(|command| matches!(command, OverlayCommand::MoveCursor { .. })));
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, OverlayCommand::ShowClickRipple { .. })),
        "interrupted glide must not click or ripple: {commands:?}"
    );
    assert!(commands.contains(&OverlayCommand::Clear));
    engine.shutdown().await.expect("shutdown");
}

fn set_mock_foreground(manager: &Arc<MockWindowManager>, hwnd: isize, title: &str, process: &str) {
    if let Ok(mut state) = manager.state.lock() {
        state.windows = vec![WindowInfo {
            hwnd,
            pid: 4321,
            title: title.to_owned(),
            process_name: process.to_owned(),
            bounds: monitor(),
            is_visible: true,
            is_minimized: false,
            is_foreground: true,
        }];
    }
}

fn make_executor_with_overlay_and_window_manager(
    controls: Vec<UiaControlSnapshot>,
    dry_run: bool,
    overlay: Arc<dyn OverlayController>,
    manager: Arc<MockWindowManager>,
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
        click_delay: Duration::ZERO,
    });
    let uia: Arc<dyn UiaProvider + Send + Sync> = Arc::new(MockUia {
        controls,
        calls: Arc::clone(&uia_calls),
        delay: Duration::ZERO,
    });
    let clipboard_trait: Arc<dyn ClipboardProvider + Send + Sync> = Arc::new(clipboard.clone());
    let system: Arc<dyn SystemToolRunner + Send + Sync> = Arc::new(MockSystem {
        calls: Arc::clone(&system_calls),
    });
    let executor =
        DesktopToolExecutor::new(input, uia, clipboard_trait, system, monitor(), dry_run)
            .with_window_manager(manager)
            .with_overlay(overlay);
    (
        Arc::new(executor),
        MockTools {
            input_calls,
            uia_calls,
            clipboard,
            system_calls,
        },
    )
}

fn high_risk_delete_controls() -> Vec<UiaControlSnapshot> {
    vec![UiaControlSnapshot {
        name: "删除".to_owned(),
        automation_id: "btn_delete".to_owned(),
        control_type: "Button".to_owned(),
        bounds: MonitorRect {
            origin_x: 200,
            origin_y: 300,
            width: 100,
            height: 40,
        },
        is_enabled: true,
        is_offscreen: false,
    }]
}

#[tokio::test]
async fn desktop_scroll_image_xy_skips_same_model_grounding() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (grounding, grounding_calls, _started, _contexts) = mock_grounding_named(
        Some(grounding_result(900.0, 900.0, None)),
        false,
        "mock-model",
    );
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            grounding: Some(grounding),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "滚动列表").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_scroll_img",
                "desktop_scroll",
                r#"{"direction":"down","amount":2,"target":"未命中按钮","image_xy":[500,400]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_scroll_img");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], true);
        assert_eq!(output["amount"], 2);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("滚动列表"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(grounding_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["scroll:Down:2:Some(PhysicalPoint { x: 500, y: 400 })".to_owned()]
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn task_update_plan_injects_observation_note_and_new_task_clears_it() {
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
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "做任务规划");
        assert!(trigger);
        assert!(options.is_none());
        send_event(
            &event_tx,
            function_call_done(
                "call_plan",
                "task_update_plan",
                r#"{"goal":"制作封面","steps":[{"title":"收集素材","status":"done"},{"title":"切换设计主题配色","status":"in_progress"},{"title":"导出","status":"done"}],"note":"保持配色统一"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_plan");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["completed"], 2);
        assert_eq!(output["total"], 3);
        let options = options.expect("active plan must be injected before next request");
        assert!(!options.disable_tools);
        assert!(options.thinking.is_none());
        let note = options.observation_note.as_deref().unwrap_or("");
        assert!(note.contains("[当前任务进度] 目标：制作封面"));
        assert!(note.contains("1.[x] 收集素材"));
        assert!(note.contains("2.[>] 切换设计主题配色"));
        assert!(note.contains("3.[x] 导出"));
        assert!(note.contains("保持配色统一"));
        send_event(&event_tx, response_done("resp_2")).await;

        // New user task clears the plan (TaskPlanUpdated(None)) and sends no plan note.
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "新任务");
        assert!(trigger);
        assert!(options.is_none());
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("做任务规划"),
    )
    .await
    .expect("first turn timed out")
    .expect("first turn succeeded");
    let instructions = provider
        .last_session
        .lock()
        .expect("session lock")
        .as_ref()
        .and_then(|session| session.instructions.clone());
    assert_eq!(
        instructions.as_deref(),
        Some("test session"),
        "task plan must never mutate static system prompt/session instructions"
    );
    let first_events = drain_events(&mut events_rx);
    assert!(first_events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TaskPlanUpdated { summary: Some(summary) }
            if summary == "进度 2/3 · 切换设计主题配色"
    )));

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("新任务"))
        .await
        .expect("second turn timed out")
        .expect("second turn succeeded");
    let second_events = drain_events(&mut events_rx);
    assert!(second_events
        .iter()
        .any(|event| matches!(event, RuntimeEvent::TaskPlanUpdated { summary: None })));
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn continue_current_task_preserves_plan_and_enables_thinking() {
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

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "做任务规划");
        assert!(trigger);
        assert!(options.is_none());
        send_event(
            &event_tx,
            function_call_done(
                "call_plan",
                "task_update_plan",
                r#"{"goal":"撰写报告","steps":[{"title":"整理大纲","status":"done"},{"title":"撰写正文","status":"in_progress"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_plan");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options
            .and_then(|value| value.observation_note)
            .is_some_and(|note| note.contains("[当前任务进度]")));
        send_event(&event_tx, response_done("resp_2")).await;

        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert!(text.contains("继续"));
        assert!(trigger);
        let options = options.expect("continue should enable thinking and keep task plan");
        assert_eq!(options.thinking.as_deref(), Some("enabled"));
        assert!(!options.disable_tools);
        let note = options.observation_note.as_deref().unwrap_or("");
        assert!(note.contains("[当前任务进度] 目标：撰写报告"));
        assert!(note.contains("1.[x] 整理大纲"));
        assert!(note.contains("2.[>] 撰写正文"));
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("做任务规划"),
    )
    .await
    .expect("first turn timed out")
    .expect("first turn succeeded");
    let mut events_rx = engine.subscribe_events();
    tokio::time::timeout(Duration::from_secs(5), engine.continue_current_task())
        .await
        .expect("continue timed out")
        .expect("continue succeeded");
    let events = drain_events(&mut events_rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TaskPlanUpdated { summary: None })),
        "continue_current_task must preserve the active plan"
    );
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn initial_complex_task_enables_thinking_once_while_short_task_stays_fast() {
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

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert!(text.contains("制作一页"));
        assert!(trigger);
        let options = options.expect("complex initial task should request one-shot thinking");
        assert_eq!(options.thinking.as_deref(), Some("enabled"));
        assert!(!options.disable_tools);
        send_event(&event_tx, response_done("resp_1")).await;

        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "打开B站");
        assert!(trigger);
        assert!(
            options.is_none(),
            "short simple tasks must not emit options"
        );
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("请帮我制作一页介绍人工智能的PPT并生成封面"),
    )
    .await
    .expect("first turn timed out")
    .expect("first turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("打开B站"))
        .await
        .expect("second turn timed out")
        .expect("second turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn decision_rounds_count_parallel_calls_from_same_response_once() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let metrics = Arc::new(MetricsRegistry::new());
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            max_tool_rounds: Some(2),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "并行调用");
        assert!(trigger);
        assert!(options
            .expect("initial remaining warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 2 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_1a",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(
            &event_tx,
            function_call_done(
                "call_1b",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let mut call_ids = Vec::new();
        for _ in 0..2 {
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert!(trigger);
            assert_eq!(output["ok"], true);
            let note = options
                .expect("parallel calls still share one decision round")
                .observation_note
                .unwrap_or_default();
            assert!(note.contains("剩余 1 轮决策预算"));
            call_ids.push(call_id);
        }
        assert_eq!(call_ids, vec!["call_1a".to_owned(), "call_1b".to_owned()]);

        send_event(
            &event_tx,
            function_call_done(
                "call_2",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_2"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_2")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_2");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        let options = options.expect("second decision round hits graceful wrap-up");
        assert!(options.disable_tools);
        assert!(options.thinking.is_none());
        assert!(options
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("收尾提示")));
        send_event(&event_tx, response_done("resp_wrap")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("并行调用"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TurnBudgetReached {
            completed_rounds: 2,
            max_rounds: 2
        }
    )));
    assert_eq!(metrics.snapshot().tool.tools["desktop_inspect_ui"].calls, 3);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_runs_multiple_steps_with_fast_glide_and_one_verification() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let overlay = Arc::new(MockOverlay::new(true));
    let overlay_trait: Arc<dyn OverlayController> = overlay.clone();
    let (executor, tools) = make_executor_with_overlay_and_window_manager(
        saved_controls(),
        false,
        Arc::clone(&overlay_trait),
        Arc::clone(&manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            overlay: Some(overlay_trait),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "批量操作").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch",
                "desktop_batch",
                r#"{"goal":"批量保存并滚动","steps":[{"op":"click","target":"保存"},{"op":"scroll","direction":"down","amount":2,"image_xy":[500,600]},{"op":"wait","ms":50}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], true);
        assert_eq!(output["partial"], false);
        assert_eq!(output["goal"], "批量保存并滚动");
        assert_eq!(output["completed_steps"], 3);
        assert_eq!(output["total_steps"], 3);
        assert!(output["stopped_at_step"].is_null());
        assert!(output["stopped_reason"].is_null());
        assert_eq!(output["foreground_window"]["hwnd"], 0x100);
        assert_eq!(output["foreground_window"]["title"], "QQ Main");
        let steps = output["steps"].as_array().expect("steps array");
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["op"], "click");
        assert_eq!(steps[0]["ok"], true);
        assert_eq!(steps[1]["op"], "scroll");
        assert_eq!(steps[1]["ok"], true);
        assert_eq!(steps[2]["op"], "wait");
        assert_eq!(steps[2]["output"]["waited_ms"], 50);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("批量操作"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    let calls = tools.input_calls.lock().expect("input calls").clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], "click:140,215,Left");
    assert_eq!(
        calls[1],
        "scroll:Down:2:Some(PhysicalPoint { x: 500, y: 600 })"
    );
    let commands = overlay.commands();
    let batch_moves: Vec<_> = commands
        .iter()
        .filter_map(|command| match command {
            OverlayCommand::MoveCursor {
                to,
                duration_ms,
                hold_ms,
                ..
            } if *duration_ms == 180 && *hold_ms == 600 => Some(*to),
            _ => None,
        })
        .collect();
    assert_eq!(
        batch_moves,
        vec![
            PhysicalPoint { x: 140, y: 215 },
            PhysicalPoint { x: 500, y: 600 }
        ]
    );
    assert!(
        !commands.iter().any(|command| matches!(
            command,
            OverlayCommand::MoveCursor {
                duration_ms: 360,
                ..
            }
        )),
        "batch clicks must not use standalone 360ms glide: {commands:?}"
    );
    let events = drain_events(&mut events_rx);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                RuntimeEvent::StateChanged {
                    to: dive_core::SessionState::Verifying,
                    ..
                }
            ))
            .count(),
        1,
        "batch must perform one unified verification"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                RuntimeEvent::ToolStarted { tool_name, .. } if tool_name == "desktop_batch"
            ))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                RuntimeEvent::ToolFinished { tool_name, success: true, .. }
                    if tool_name == "desktop_batch"
            ))
            .count(),
        1
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_stops_on_foreground_window_drift_and_enables_thinking() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        saved_controls(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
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
    let switch_manager = Arc::clone(&manager);

    let server = tokio::spawn(async move {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            set_mock_foreground(&switch_manager, 0x777, "Explorer", "explorer.exe");
        });
        expect_send_text(&mut cmd_rx, "切窗熔断").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_drift",
                "desktop_batch",
                r#"{"goal":"防漂移","steps":[{"op":"wait","ms":200},{"op":"click","target":"保存"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_drift");
        assert!(trigger);
        let options = options.expect("drift stop should enable next-round thinking");
        assert_eq!(options.thinking.as_deref(), Some("enabled"));
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["completed_steps"], 1);
        assert_eq!(output["total_steps"], 2);
        assert_eq!(output["stopped_at_step"], 2);
        assert_eq!(output["stopped_reason"], "foreground_window_changed");
        assert_eq!(output["foreground_window"]["hwnd"], 0x777);
        assert_eq!(output["foreground_window"]["title"], "Explorer");
        assert_eq!(output["steps"].as_array().map(Vec::len), Some(1));
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("切窗熔断"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_fail_fast_on_localization_failure() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, tools) = make_executor(Vec::new(), false, Duration::ZERO);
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
        expect_send_text(&mut cmd_rx, "批量失败").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_fail",
                "desktop_batch",
                r#"{"goal":"失败即停","steps":[{"op":"click","target":"不存在按钮"},{"op":"click","target":"保存"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_fail");
        assert!(trigger);
        let options = options.expect("step failure should enable next-round thinking");
        assert_eq!(options.thinking.as_deref(), Some("enabled"));
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["completed_steps"], 0);
        assert_eq!(output["total_steps"], 2);
        assert_eq!(output["stopped_at_step"], 1);
        assert_eq!(output["stopped_reason"], "step_failed");
        assert_eq!(output["error_code"], "target_not_found");
        let steps = output["steps"].as_array().expect("steps array");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0]["ok"], false);
        assert_eq!(steps[0]["output"]["code"], "target_not_found");
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("批量失败"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_stops_immediately_on_privacy_window() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        saved_controls(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let privacy_filter =
        Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            privacy_filter: Some(privacy_filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let switch_manager = Arc::clone(&manager);

    let server = tokio::spawn(async move {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            set_mock_foreground(&switch_manager, 0x444, "1Password - Vault", "1Password.exe");
        });
        expect_send_text(&mut cmd_rx, "隐私中止").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_privacy",
                "desktop_batch",
                r#"{"goal":"隐私中止","steps":[{"op":"wait","ms":200},{"op":"click","target":"保存"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_privacy");
        assert!(trigger);
        assert_eq!(
            options
                .expect("privacy stop should enable next-round thinking")
                .thinking
                .as_deref(),
            Some("enabled")
        );
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["completed_steps"], 1);
        assert_eq!(output["stopped_at_step"], 2);
        assert_eq!(output["stopped_reason"], "privacy_paused");
        assert_eq!(output["foreground_window"]["hwnd"], 0x444);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("隐私中止"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_confirmation_approved_continues_and_rearmed() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        high_risk_delete_controls(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::clone(&confirmation_calls),
    });
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        Arc::clone(&factory),
        ExecutionMode::Drive,
        None,
        None,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "批量删除").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_confirm",
                "desktop_batch",
                r#"{"goal":"确认后继续","steps":[{"op":"click","target":"删除"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_confirm");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], true);
        assert_eq!(output["completed_steps"], 1);
        assert_eq!(output["steps"][0]["ok"], true);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("批量删除"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(confirmation_calls.lock().expect("confirm calls").len(), 1);
    assert!(factory.arm_count() >= 2, "approval must re-arm kill switch");
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:250,320,Left".to_owned()]
    );
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_confirmation_rejected_clears_overlay_and_stops_turn() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let overlay = Arc::new(MockOverlay::new(true));
    let overlay_trait: Arc<dyn OverlayController> = overlay.clone();
    let (executor, tools) = make_executor_with_overlay_and_window_manager(
        high_risk_delete_controls(),
        false,
        Arc::clone(&overlay_trait),
        Arc::clone(&manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: false,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            overlay: Some(overlay_trait),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "批量删除").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_reject",
                "desktop_batch",
                r#"{"goal":"拒绝中止","steps":[{"op":"click","target":"删除"},{"op":"click","target":"删除"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_reject");
        assert!(!trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["completed_steps"], 0);
        assert_eq!(output["total_steps"], 2);
        assert_eq!(output["stopped_at_step"], 1);
        assert_eq!(output["stopped_reason"], "user_rejected");
        assert_eq!(output["code"], "user_rejected");
        assert_eq!(output["steps"].as_array().map(Vec::len), Some(1));
        assert_eq!(output["steps"][0]["ok"], false);
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("批量删除"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(tools.input_calls.lock().expect("input calls").is_empty());
    assert!(overlay.commands().contains(&OverlayCommand::Clear));
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn consecutive_two_failed_tools_enable_next_round_thinking() {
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

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "连续失败").await;
        for index in 1..=2 {
            send_event(
                &event_tx,
                function_call_done(
                    &format!("call_fail_{index}"),
                    "desktop_click",
                    r#"{"target":"永不存在的按钮"}"#,
                    Some(&format!("resp_{index}")),
                ),
            )
            .await;
            send_event(&event_tx, response_done(&format!("resp_{index}"))).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, format!("call_fail_{index}"));
            assert!(trigger);
            assert_eq!(output["ok"], false);
            if index < 2 {
                assert!(options.is_none());
            } else {
                assert_eq!(
                    options
                        .expect("two consecutive tool failures should enable thinking")
                        .thinking
                        .as_deref(),
                    Some("enabled")
                );
            }
        }
        send_event(&event_tx, response_done("resp_3")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("连续失败"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_counts_as_one_decision_round() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            max_tool_rounds: Some(1),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "批量等待");
        assert!(trigger);
        assert!(options
            .expect("max-1 initial warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_round",
                "desktop_batch",
                r#"{"goal":"两步只算一轮","steps":[{"op":"wait","ms":50},{"op":"wait","ms":50}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_round");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["completed_steps"], 2);
        let options = options.expect("multi-step batch must hit round cap after one round");
        assert!(options.disable_tools);
        assert!(options
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("最大决策轮次（1 轮）")));
        send_event(&event_tx, response_done("resp_wrap")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("批量等待"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TurnBudgetReached {
            completed_rounds: 1,
            max_rounds: 1
        }
    )));
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unused_pending_request_options_are_cleared_after_parallel_rejection() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) = make_executor_with_window_manager(
        high_risk_delete_controls(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: false,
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
        expect_send_text(&mut cmd_rx, "并行拒绝").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_plan_parallel",
                "task_update_plan",
                r#"{"goal":"并行计划","steps":[{"title":"步骤一","status":"in_progress"}]}"#,
                Some("resp_parallel"),
            ),
        )
        .await;
        send_event(
            &event_tx,
            function_call_done(
                "call_reject_parallel",
                "desktop_click",
                r#"{"target":"删除"}"#,
                Some("resp_parallel"),
            ),
        )
        .await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_plan_parallel");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        let plan_options = options.expect("plan output should send pending options");
        assert!(!plan_options.disable_tools);
        assert!(plan_options
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("[当前任务进度]")));

        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_reject_parallel");
        assert!(!trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "user_rejected");
        let cleared = options.expect("rejection must explicitly clear pending provider options");
        assert!(
            cleared.is_empty(),
            "clear command must use default NextRequestOptions, got {cleared:?}"
        );

        // A brand-new task must not inherit any stale options from the rejected parallel batch.
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "新任务");
        assert!(trigger);
        assert!(options.is_none());
        send_event(&event_tx, response_done("resp_new")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("并行拒绝"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("新任务"))
        .await
        .expect("new turn timed out")
        .expect("new turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn sticky_thinking_survives_parallel_tool_options_rebuild() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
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
        expect_send_text(&mut cmd_rx, "并行思考").await;
        for call_id in ["call_fail_1", "call_fail_2"] {
            send_event(
                &event_tx,
                function_call_done(
                    call_id,
                    "desktop_click",
                    r#"{"target":"永不存在的按钮"}"#,
                    Some("resp_parallel"),
                ),
            )
            .await;
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_plan_after_failures",
                "task_update_plan",
                r#"{"goal":"并行修复计划","steps":[{"title":"重试步骤","status":"in_progress"}]}"#,
                Some("resp_parallel"),
            ),
        )
        .await;

        let (call_id, output, _, options) = expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_fail_1");
        assert_eq!(output["ok"], false);
        assert!(options.is_none());

        let (call_id, output, _, options) = expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_fail_2");
        assert_eq!(output["ok"], false);
        let options = options.expect("second failure enables thinking");
        assert_eq!(options.thinking.as_deref(), Some("enabled"));

        let (call_id, output, _, options) = expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_plan_after_failures");
        assert_eq!(output["ok"], true);
        let sticky = options.expect("plan output keeps sticky options");
        assert_eq!(
            sticky.thinking.as_deref(),
            Some("enabled"),
            "parallel plan rebuild must not overwrite thinking=true: {sticky:?}"
        );
        assert!(sticky
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("[当前任务进度] 目标：并行修复计划")));
        send_event(&event_tx, response_done("resp_parallel")).await;
        send_event(&event_tx, response_done("resp_done")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("并行思考"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TaskPlanUpdated { summary: Some(summary) }
            if summary.contains("重试步骤")
    )));
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn parallel_sibling_rejection_at_round_cap_does_not_mark_budget_error() {
    let dir = std::env::temp_dir().join(format!(
        "clawerdive-sibling-reject-test-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let logging_config = LoggingConfig {
        dir: dir.to_string_lossy().into_owned(),
        enable_metrics_jsonl: true,
        trace_wire: false,
        ..LoggingConfig::default()
    };
    let metrics = Arc::new(MetricsRegistry::new());
    let telemetry = Arc::new(
        TelemetryWriter::open(&logging_config, &[], Arc::clone(&metrics)).expect("telemetry open"),
    );
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) = make_executor_with_window_manager(
        high_risk_delete_controls(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: false,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        Some(Arc::clone(&telemetry)),
        None,
        None,
        0,
        EngineTestExtras {
            max_tool_rounds: Some(1),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "并行拒绝");
        assert!(trigger);
        assert!(options
            .expect("initial max-1 warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_inspect_ok",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_cap"),
            ),
        )
        .await;
        send_event(
            &event_tx,
            function_call_done(
                "call_reject_sibling",
                "desktop_click",
                r#"{"target":"删除"}"#,
                Some("resp_cap"),
            ),
        )
        .await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_inspect_ok");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options.expect("round-cap options").disable_tools);

        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_reject_sibling");
        assert!(!trigger);
        assert_eq!(output["code"], "user_rejected");
        let cleared = options.expect("sibling rejection clears pending wrap-up options");
        assert!(cleared.is_empty());
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("并行拒绝"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    let events = drain_events(&mut events_rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TurnBudgetReached { .. })),
        "sibling rejection ends turn before wrap-up, so no budget-reached event"
    );
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
    telemetry.flush();
    let path = telemetry
        .metrics_path()
        .expect("metrics path")
        .to_path_buf();
    let contents = std::fs::read_to_string(&path).expect("read metrics");
    let summaries: Vec<Value> = contents
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "turn_summary")
        .collect();
    assert!(!summaries.is_empty());
    assert!(
        summaries[0]["error"].is_null(),
        "sibling rejection must not report max_tool_rounds_reached: {:?}",
        summaries[0]
    );
    telemetry.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn budget_wrapup_provider_error_still_publishes_turn_budget_reached() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            max_tool_rounds: Some(1),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "收尾报错");
        assert!(trigger);
        assert!(options
            .expect("initial budget warning")
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("剩余 1 轮决策预算")));
        send_event(
            &event_tx,
            function_call_done(
                "call_cap",
                "desktop_inspect_ui",
                r#"{"limit":5}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_cap");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert!(options.expect("wrap-up options").disable_tools);
        send_event(
            &event_tx,
            RealtimeEvent::Error {
                code: Some("server_error".to_owned()),
                message: "wrapup failed".to_owned(),
            },
        )
        .await;
    });

    let result = tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("收尾报错"))
        .await
        .expect("turn timed out");
    assert!(result.is_err(), "provider error should surface from turn");
    let events = drain_events(&mut events_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::TurnBudgetReached {
            completed_rounds: 1,
            max_rounds: 1
        }
    )));
    assert!(events
        .iter()
        .any(|event| matches!(event, RuntimeEvent::ProviderError { .. })));
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(engine.state(), dive_core::SessionState::Listening);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn task_update_plan_guide_mode_returns_guide_only_without_plan_or_event() {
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
        ExecutionMode::Guide,
    )
    .await;
    let mut events_rx = engine.subscribe_events();

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "做任务规划").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_plan_guide",
                "task_update_plan",
                r#"{"goal":"Guide 计划","steps":[{"title":"步骤一","status":"pending"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_plan_guide");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], false);
        assert_eq!(output["guide_only"], true);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("做任务规划"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    let events = drain_events(&mut events_rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TaskPlanUpdated { summary: Some(_) })),
        "guide mode must not update the active plan"
    );
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_first_write_failure_does_not_request_verification_frame() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let (executor, _tools) = make_executor(Vec::new(), false, Duration::ZERO);
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let watcher_force = Arc::clone(&force_encode);
    let watcher_stop = Arc::clone(&stop);
    let watcher_tx = frame_tx.clone();
    let watcher = tokio::spawn(async move {
        while !watcher_stop.load(Ordering::Acquire) {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish(test_jpeg_frame(b"INITIAL_FRAME"));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        0,
        EngineTestExtras::default(),
    )
    .await;

    let server = tokio::spawn(async move {
        let mut images = 0usize;
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => images += 1,
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "首步失败");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        assert_eq!(images, 1, "initial turn-start frame expected");
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_first_fail",
                "desktop_batch",
                r#"{"goal":"首步失败不验证","steps":[{"op":"focus_window","hwnd":999}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let mut options = None;
        let (call_id, output, trigger) = loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => images += 1,
                RealtimeCommand::SetNextRequestOptions(value) => options = Some(value),
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    let parsed: Value = serde_json::from_str(&output.output).expect("json output");
                    break (output.call_id, parsed, trigger_response);
                }
                other => panic!("unexpected command while waiting batch output: {other:?}"),
            }
        };
        assert_eq!(call_id, "call_batch_first_fail");
        assert!(trigger);
        assert!(
            options
                .expect("failed batch should enable next-round thinking")
                .thinking
                .as_deref()
                == Some("enabled")
        );
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["completed_steps"], 0);
        assert_eq!(output["stopped_at_step"], 1);
        assert_eq!(output["stopped_reason"], "step_failed");
        assert_eq!(
            images, 1,
            "first-step execution failure with no prior successful write must skip verification frame"
        );
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("首步失败"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    stop.store(true, Ordering::Release);
    watcher.abort();
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_open_app_rebaselines_async_window_once_then_catches_later_drift() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        saved_controls(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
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
    let switch_one = Arc::clone(&manager);
    let switch_two = Arc::clone(&manager);

    let server = tokio::spawn(async move {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            set_mock_foreground(&switch_one, 0x888, "Notepad", "notepad.exe");
        });
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            set_mock_foreground(&switch_two, 0x999, "Chrome", "chrome.exe");
        });
        expect_send_text(&mut cmd_rx, "异步切窗").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_open",
                "desktop_batch",
                r#"{"goal":"异步切窗重基线","steps":[{"op":"open_app","name_or_path":"notepad.exe"},{"op":"wait","ms":400},{"op":"click","target":"保存"},{"op":"wait","ms":400},{"op":"click","target":"保存"}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_open");
        assert!(trigger);
        assert_eq!(
            options
                .expect("later drift should enable thinking")
                .thinking
                .as_deref(),
            Some("enabled")
        );
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["completed_steps"], 4);
        assert_eq!(output["total_steps"], 5);
        assert_eq!(output["stopped_at_step"], 5);
        assert_eq!(output["stopped_reason"], "foreground_window_changed");
        assert_eq!(output["foreground_window"]["hwnd"], 0x999);
        assert_eq!(output["steps"].as_array().map(Vec::len), Some(4));
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("异步切窗"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(
        tools.system_calls.lock().expect("system calls").as_slice(),
        &["open:notepad.exe:".to_owned()]
    );
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:140,215,Left".to_owned()]
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_confirmation_approval_rechecks_privacy_and_drift() {
    for scenario in ["privacy", "drift"] {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
        let (executor, tools) = make_executor_with_window_manager(
            high_risk_delete_controls(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let (started_tx, mut started_rx) = mpsc::channel::<()>(4);
        let (decision_tx, decision_rx) = mpsc::channel::<bool>(1);
        let confirmation = Arc::new(ControlledConfirmationHandler {
            started_tx,
            decision_rx: Arc::new(tokio::sync::Mutex::new(Some(decision_rx))),
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let privacy_filter = if scenario == "privacy" {
            Some(Arc::new(
                PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"),
            ))
        } else {
            None
        };
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            None,
            None,
            None,
            None,
            0,
            EngineTestExtras {
                privacy_filter,
                ..EngineTestExtras::default()
            },
        )
        .await;
        let switch_manager = Arc::clone(&manager);
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "确认后复查").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_batch_recheck",
                    "desktop_batch",
                    r#"{"goal":"确认后复查","steps":[{"op":"click","target":"删除"}]}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            started_rx.recv().await.expect("confirmation should start");
            if scenario == "privacy" {
                set_mock_foreground(&switch_manager, 0x444, "1Password - Vault", "1Password.exe");
            } else {
                set_mock_foreground(&switch_manager, 0x777, "Explorer", "explorer.exe");
            }
            decision_tx.send(true).await.expect("send approval");
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_batch_recheck");
            assert!(trigger);
            assert_eq!(
                options
                    .expect("stop should enable thinking")
                    .thinking
                    .as_deref(),
                Some("enabled")
            );
            assert_eq!(output["ok"], false);
            assert_eq!(output["partial"], true);
            assert_eq!(output["completed_steps"], 0);
            assert_eq!(output["stopped_at_step"], 1);
            let expected_reason = if scenario == "privacy" {
                "privacy_paused"
            } else {
                "foreground_window_changed"
            };
            assert_eq!(output["stopped_reason"], expected_reason);
            send_event(&event_tx, response_done("resp_2")).await;
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("确认后复查"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert!(
            tools.input_calls.lock().expect("input calls").is_empty(),
            "approved step must not execute after {scenario} change"
        );
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn desktop_batch_records_l1_5_localization_metrics_per_step() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_window_manager(
        Vec::new(),
        false,
        Duration::ZERO,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (ocr, ocr_calls) = mock_ocr(title_ocr_page());
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        None,
        None,
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            ocr: Some(ocr),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "批量识别").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_batch_ocr",
                "desktop_batch",
                r#"{"goal":"批量 OCR 定位","steps":[{"op":"click","target":"天道超","image_xy":[560,220]}]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_batch_ocr");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], true);
        assert_eq!(output["steps"][0]["ok"], true);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("批量识别"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.localization_uia.ocr_calls, 1);
    assert_eq!(snapshot.localization_uia.ocr_l15, 1);
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:560,220,Left".to_owned()]
    );
    engine.shutdown().await.expect("shutdown");
}

fn deep_control(
    name: &str,
    automation_id: &str,
    control_type: &str,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> UiaControlSnapshot {
    UiaControlSnapshot {
        name: name.to_owned(),
        automation_id: automation_id.to_owned(),
        control_type: control_type.to_owned(),
        bounds: MonitorRect {
            origin_x: x,
            origin_y: y,
            width,
            height,
        },
        is_enabled: true,
        is_offscreen: false,
    }
}

struct MockDeepUia {
    controls: Vec<UiaControlSnapshot>,
    focused: Option<UiaControlSnapshot>,
    popup_window_count: usize,
    options_log: Arc<Mutex<Vec<UiaQueryOptions>>>,
}

impl UiaProvider for MockDeepUia {
    fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
        Ok(UiaTreeSnapshot {
            controls: self.controls.iter().take(limit).cloned().collect(),
            elapsed_ms: 1.0,
            visited_nodes: self.controls.len(),
            truncated: self.controls.len() > limit,
            timed_out: false,
        })
    }

    fn inspect_with_options(
        &self,
        options: &UiaQueryOptions,
    ) -> Result<dive_windows::UiaInspectResult, WindowsError> {
        if let Ok(mut log) = self.options_log.lock() {
            log.push(options.clone());
        }
        let snapshot = UiaTreeSnapshot {
            controls: self.controls.clone(),
            elapsed_ms: 2.5,
            visited_nodes: self.controls.len(),
            truncated: false,
            timed_out: false,
        };
        let tree = dive_windows::filter_tree_snapshot(snapshot, options);
        Ok(dive_windows::UiaInspectResult {
            tree,
            focused: if options.include_focused {
                self.focused.clone()
            } else {
                None
            },
            popup_window_count: if options.include_same_process_popups {
                self.popup_window_count
            } else {
                0
            },
        })
    }
}

fn make_executor_with_uia_provider(
    uia: Arc<dyn UiaProvider + Send + Sync>,
    manager: Option<Arc<MockWindowManager>>,
    overlay: Option<Arc<dyn OverlayController>>,
    monitor_rect: MonitorRect,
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
        click_delay: Duration::ZERO,
    });
    let clipboard_trait: Arc<dyn ClipboardProvider + Send + Sync> = Arc::new(clipboard.clone());
    let system: Arc<dyn SystemToolRunner + Send + Sync> = Arc::new(MockSystem {
        calls: Arc::clone(&system_calls),
    });
    let mut executor =
        DesktopToolExecutor::new(input, uia, clipboard_trait, system, monitor_rect, false);
    if let Some(manager) = manager {
        executor = executor.with_window_manager(manager);
    }
    if let Some(overlay) = overlay {
        executor = executor.with_overlay(overlay);
    }
    (
        Arc::new(executor),
        MockTools {
            input_calls,
            uia_calls,
            clipboard,
            system_calls,
        },
    )
}

fn set_mock_foreground_pid(
    manager: &Arc<MockWindowManager>,
    hwnd: isize,
    pid: u32,
    title: &str,
    process: &str,
) {
    if let Ok(mut state) = manager.state.lock() {
        state.windows = vec![WindowInfo {
            hwnd,
            pid,
            title: title.to_owned(),
            process_name: process.to_owned(),
            bounds: monitor(),
            is_visible: true,
            is_minimized: false,
            is_foreground: true,
        }];
    }
}

struct ScriptedSubagentProvider {
    connections: Mutex<VecDeque<RealtimeConnection>>,
    sessions: Arc<Mutex<Vec<RealtimeSessionConfig>>>,
}

impl RealtimeProvider for ScriptedSubagentProvider {
    fn provider_name(&self) -> &str {
        "scripted-subagent-provider"
    }

    fn model_name(&self) -> &str {
        "scripted-subagent-model"
    }

    fn connect(
        &self,
        session: RealtimeSessionConfig,
    ) -> BoxFuture<'_, Result<RealtimeConnection, ProviderError>> {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.push(session);
        }
        let connection = self
            .connections
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front());
        Box::pin(async move {
            connection.ok_or_else(|| {
                ProviderError::Connection("scripted provider has no connection".to_owned())
            })
        })
    }
}

async fn start_engine_with_dyn_provider(
    provider: &Arc<dyn RealtimeProvider>,
    executor: Arc<DesktopToolExecutor>,
    confirmation: Arc<dyn ConfirmationHandler>,
    factory: Arc<MockKillSwitchFactory>,
    mode: ExecutionMode,
    extras: EngineTestExtras,
) -> SessionEngine {
    let dependencies = EngineDependencies {
        executor,
        confirmation,
        kill_switch_factory: factory,
        frames: None,
        force_encode: None,
        metrics: extras.metrics,
        telemetry: None,
        redactor: None,
        grounding: extras.grounding,
        high_res_frame: extras.high_res_frame,
        ocr: extras.ocr,
        grounding_max_width: 1920,
        jpeg_quality: 70,
        privacy_filter: extras.privacy_filter,
        capture_signals: extras.capture_signals,
        stream_max_width: 1280,
        mcp_router: extras.mcp_router,
        overlay: extras.overlay,
        realtime_provider: Some(Arc::clone(provider)),
    };
    let options = EngineOptions {
        mode,
        confirm_high_risk: true,
        idle_fps: 0.5,
        include_sensitive_content: false,
        verify_delay_ms: 0,
        max_tool_rounds: extras
            .max_tool_rounds
            .unwrap_or(dive_core::config::DEFAULT_MAX_TOOL_ROUNDS),
        cursor_glide_delay_ms: extras.cursor_glide_delay_ms.unwrap_or(0),
    };
    let session = RealtimeSessionConfig {
        modalities: vec![RealtimeModality::Text, RealtimeModality::Audio],
        instructions: Some("test session".to_owned()),
        voice: Some("Cherry".to_owned()),
        input_audio_format: None,
        vad_mode: VadMode::SemanticVad,
        tools: core_tool_definitions(),
    };
    SessionEngine::start(provider.as_ref(), session, dependencies, options)
        .await
        .expect("dynamic provider engine should start")
}

#[tokio::test]
async fn desktop_inspect_ui_returns_image_xy_focused_popups_and_blocks_privacy() {
    let controls = vec![
        deep_control("设置背景格式", "bgPane", "Pane", 200, 100, 300, 40),
        deep_control("背景图案", "bgPattern", "Button", 1500, 900, 120, 40),
    ];
    let focused = deep_control("字体颜色", "fontColor", "SplitButton", 400, 150, 80, 30);
    let options_log = Arc::new(Mutex::new(Vec::new()));
    let uia = Arc::new(MockDeepUia {
        controls,
        focused: Some(focused),
        popup_window_count: 2,
        options_log: Arc::clone(&options_log),
    });
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) = make_executor_with_uia_provider(uia, Some(manager), None, monitor());
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_with(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "检查面板").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_inspect_deep",
                "desktop_inspect_ui",
                r#"{"limit":10,"query":"背景","region_image_xy":[0,0,960,540],"include_popups":true,"include_focused":true}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_inspect_deep");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], true);
        let controls = output["controls"].as_array().expect("controls");
        assert_eq!(controls.len(), 1);
        assert_eq!(controls[0]["name"], "设置背景格式");
        assert_eq!(controls[0]["automation_id"], "bgPane");
        assert_eq!(controls[0]["control_type"], "Pane");
        assert_eq!(controls[0]["enabled"], true);
        assert_eq!(controls[0]["image_xy"], serde_json::json!([350, 120]));
        assert_eq!(controls[0]["bounds"]["origin_x"], 200);
        assert_eq!(output["focused"]["name"], "字体颜色");
        assert_eq!(output["focused"]["control_type"], "SplitButton");
        assert_eq!(output["focused"]["automation_id"], "fontColor");
        assert_eq!(output["focused"]["image_xy"], serde_json::json!([440, 165]));
        assert_eq!(output["popup_window_count"], 2);
        assert_eq!(output["foreground_window"]["title"], "QQ Main");
        assert_eq!(output["foreground_window"]["process_name"], "QQ.exe");
        assert_eq!(output["truncated"], false);
        assert_eq!(output["timed_out"], false);
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("检查面板"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    let recorded = options_log.lock().expect("options log").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].limit, 10);
    assert_eq!(recorded[0].query.as_deref(), Some("背景"));
    let region = recorded[0].region.expect("local region mapped");
    assert_eq!(
        (
            region.origin_x,
            region.origin_y,
            region.width,
            region.height
        ),
        (0, 0, 960, 540)
    );
    assert!(recorded[0].include_same_process_popups);
    assert!(recorded[0].include_focused);
    engine.shutdown().await.expect("shutdown");

    // Privacy: both initial gate and secret control text must stay hidden.
    let secret = deep_control(
        "SECRET_CONTROL_NEVER_LEAK",
        "secret",
        "Button",
        10,
        10,
        50,
        30,
    );
    let options_log = Arc::new(Mutex::new(Vec::new()));
    let uia = Arc::new(MockDeepUia {
        controls: vec![secret],
        focused: None,
        popup_window_count: 0,
        options_log: Arc::clone(&options_log),
    });
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, _tools) = make_executor_with_uia_provider(uia, Some(manager), None, monitor());
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "读控件").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_inspect_private",
                "desktop_inspect_ui",
                "{}",
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_inspect_private");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "privacy_paused");
        assert!(!output.to_string().contains("SECRET_CONTROL_NEVER_LEAK"));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("读控件"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(
        options_log.lock().expect("options log").is_empty(),
        "privacy window must block before any UIA query"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn localize_with_uia_uses_local_region_then_global_query_penetration() {
    let mut controls = Vec::new();
    for index in 0..180 {
        controls.push(deep_control(
            &format!("噪声按钮{index}"),
            &format!("noise{index}"),
            "Button",
            1050,
            200 + (index % 40) * 10,
            80,
            24,
        ));
    }
    controls.push(deep_control(
        "设置背景格式",
        "bgPane",
        "Pane",
        620,
        300,
        160,
        40,
    ));
    let options_log = Arc::new(Mutex::new(Vec::new()));
    let uia = Arc::new(MockDeepUia {
        controls,
        focused: None,
        popup_window_count: 1,
        options_log: Arc::clone(&options_log),
    });
    let (executor, _tools) = make_executor_with_uia_provider(uia, None, None, monitor());

    let approx = NormalizedPoint { x: 250.0, y: 300.0 };
    let local = executor
        .localize_with_uia("设置背景格式", Some(approx))
        .await;
    match local {
        LocalizationAttempt::Resolved(resolved) => {
            assert_eq!(resolved.point, PhysicalPoint { x: 700, y: 320 });
        }
        other => panic!("local region UIA should resolve, got {other:?}"),
    }
    let recorded = options_log.lock().expect("options log").clone();
    assert_eq!(recorded.len(), 1);
    let region = recorded[0].region.expect("local region present");
    assert_eq!((region.origin_x, region.origin_y), (160, 4));
    assert_eq!((region.width, region.height), (640, 640));
    assert!(recorded[0].query.is_none());
    assert!(recorded[0].include_same_process_popups);

    // Without approx_xy (or when local misses), global keyword query still resolves.
    let global = executor.localize_with_uia("设置背景格式", None).await;
    match global {
        LocalizationAttempt::Resolved(resolved) => {
            assert_eq!(resolved.point, PhysicalPoint { x: 700, y: 320 });
        }
        other => panic!("global query UIA should resolve, got {other:?}"),
    }
    let recorded = options_log.lock().expect("options log").clone();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[1].region.is_none());
    assert_eq!(recorded[1].query.as_deref(), Some("设置背景格式"));
    assert!(recorded[1].include_same_process_popups);
}

#[tokio::test]
async fn power_point_playbook_is_injected_into_observation_note_without_touching_system_prompt() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let manager = Arc::new(MockWindowManager::with_foreground(
        "演示文稿 - PowerPoint",
        "POWERPNT.EXE",
    ));
    let (executor, _tools) =
        make_executor_with_window_manager(Vec::new(), false, Duration::ZERO, Some(manager));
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
        let (text, trigger, options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "制作封面");
        assert!(trigger);
        let options = options.expect("PowerPoint playbook should add observation note");
        assert!(!options.disable_tools);
        assert!(options.extra_images.is_empty());
        let note = options.observation_note.as_deref().unwrap_or("");
        assert!(note.contains("[应用操作提示: PowerPoint]"), "note={note}");
        assert!(note.contains("Alt+Q"));
        assert!(note.contains("设置背景格式"));
        assert!(note.contains("desktop_zoom_region"));
        send_event(&event_tx, response_done("resp_1")).await;
    });
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("制作封面"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    let instructions = provider
        .last_session
        .lock()
        .expect("session lock")
        .as_ref()
        .and_then(|session| session.instructions.clone());
    assert_eq!(instructions.as_deref(), Some("test session"));
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_batch_does_not_false_stop_on_same_process_menu_and_stops_on_dialog_or_cross_process(
) {
    // Case B: same-process untitled menu then returning to known main window.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground("Main App", "demo.exe"));
        set_mock_foreground_pid(&manager, 0x100, 500, "Main App", "demo.exe");
        let (executor, tools) = make_executor_with_window_manager(
            saved_controls(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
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
        let m1 = Arc::clone(&manager);
        let m2 = Arc::clone(&manager);
        let server = tokio::spawn(async move {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                set_mock_foreground_pid(&m1, 0x200, 500, "", "demo.exe");
            });
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(220)).await;
                set_mock_foreground_pid(&m2, 0x100, 500, "Main App", "demo.exe");
            });
            expect_send_text(&mut cmd_rx, "同进程菜单").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_batch_same_process",
                    "desktop_batch",
                    r#"{"goal":"菜单返回不误熔断","steps":[{"op":"wait","ms":150},{"op":"wait","ms":150},{"op":"click","target":"保存"}]}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_batch_same_process");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], true);
            assert_eq!(output["partial"], false);
            assert_eq!(output["completed_steps"], 3);
            assert_eq!(output["stopped_reason"], serde_json::Value::Null);
            assert_eq!(output["same_process_dialog"], false);
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("同进程菜单"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(
            tools.input_calls.lock().expect("input calls").as_slice(),
            &["click:140,215,Left".to_owned()]
        );
        engine.shutdown().await.expect("shutdown");
    }

    // Case C: same-process brand-new named modal dialog stops and flags same_process_dialog.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground("Main App", "demo.exe"));
        set_mock_foreground_pid(&manager, 0x100, 500, "Main App", "demo.exe");
        let (executor, tools) = make_executor_with_window_manager(
            saved_controls(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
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
        let m = Arc::clone(&manager);
        let server = tokio::spawn(async move {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                set_mock_foreground_pid(&m, 0x300, 500, "字体", "demo.exe");
            });
            expect_send_text(&mut cmd_rx, "同进程弹窗").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_batch_modal",
                    "desktop_batch",
                    r#"{"goal":"同进程模态熔断","steps":[{"op":"wait","ms":150},{"op":"click","target":"保存"}]}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_batch_modal");
            assert!(trigger);
            assert_eq!(
                options.expect("stop thinking").thinking.as_deref(),
                Some("enabled")
            );
            assert_eq!(output["ok"], false);
            assert_eq!(output["stopped_reason"], "foreground_window_changed");
            assert_eq!(output["same_process_dialog"], true);
            assert_eq!(output["stopped_at_step"], 2);
            assert_eq!(output["foreground_window"]["title"], "字体");
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("同进程弹窗"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert!(tools.input_calls.lock().expect("input calls").is_empty());
        engine.shutdown().await.expect("shutdown");
    }

    // Case A: cross-process focus steal hard-stops immediately.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let manager = Arc::new(MockWindowManager::with_foreground("Main App", "demo.exe"));
        set_mock_foreground_pid(&manager, 0x100, 500, "Main App", "demo.exe");
        let (executor, tools) = make_executor_with_window_manager(
            saved_controls(),
            false,
            Duration::ZERO,
            Some(Arc::clone(&manager)),
        );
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
        let m = Arc::clone(&manager);
        let server = tokio::spawn(async move {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                set_mock_foreground_pid(&m, 0x400, 600, "Chrome", "chrome.exe");
            });
            expect_send_text(&mut cmd_rx, "跨进程抢焦").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_batch_cross",
                    "desktop_batch",
                    r#"{"goal":"跨进程熔断","steps":[{"op":"wait","ms":150},{"op":"click","target":"保存"}]}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_batch_cross");
            assert!(trigger);
            assert_eq!(
                options.expect("stop thinking").thinking.as_deref(),
                Some("enabled")
            );
            assert_eq!(output["ok"], false);
            assert_eq!(output["stopped_reason"], "foreground_window_changed");
            assert_eq!(output["same_process_dialog"], false);
            assert_eq!(output["foreground_window"]["hwnd"], 0x400);
            assert_eq!(output["foreground_window"]["process_name"], "chrome.exe");
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("跨进程抢焦"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert!(tools.input_calls.lock().expect("input calls").is_empty());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn desktop_zoom_region_crops_marks_attaches_extra_image_and_blocks_privacy() {
    let monitor_rect = MonitorRect {
        origin_x: 0,
        origin_y: 0,
        width: 640,
        height: 400,
    };
    let controls = vec![
        deep_control("红色色块", "redSwatch", "DataItem", 150, 150, 40, 40),
        deep_control("蓝色色块", "blueSwatch", "DataItem", 250, 150, 40, 40),
    ];
    let focused = deep_control("红色色块", "redSwatch", "DataItem", 150, 150, 40, 40);
    let options_log = Arc::new(Mutex::new(Vec::new()));
    let uia = Arc::new(MockDeepUia {
        controls,
        focused: Some(focused),
        popup_window_count: 1,
        options_log: Arc::clone(&options_log),
    });
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) =
        make_executor_with_uia_provider(uia, Some(manager), None, monitor_rect);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "放大区域").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_zoom",
                "desktop_zoom_region",
                r#"{"region_image_xy":[100,100,400,300],"annotate_som":true,"query":"红","max_marks":10}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_zoom");
        assert!(trigger);
        let options = options.expect("zoom output should attach ExtraImage options");
        assert_eq!(options.extra_images.len(), 1);
        assert!(options.extra_images[0].jpeg_bytes.len() > 100);
        assert!(options.extra_images[0]
            .caption
            .contains("局部高清放大图（区域 [100,100,400,300]，含 1 个编号标框）"));
        assert_eq!(output["ok"], true);
        assert_eq!(
            output["crop_image_xy"],
            serde_json::json!([100, 100, 400, 300])
        );
        assert!(output["output_dims"][0].as_u64().is_some_and(|w| w > 0));
        assert_eq!(output["rendered_marks"], 1);
        assert_eq!(output["marks"][0]["id"], 1);
        assert_eq!(output["marks"][0]["name"], "红色色块");
        assert_eq!(output["marks"][0]["control_type"], "DataItem");
        assert_eq!(
            output["marks"][0]["image_xy"],
            serde_json::json!([170, 170])
        );
        assert_eq!(output["focused"]["name"], "红色色块");
        assert!(output["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("desktop_click")));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("放大区域"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");

    // Privacy: zoom must not crop or upload any extra image.
    let options_log = Arc::new(Mutex::new(Vec::new()));
    let uia = Arc::new(MockDeepUia {
        controls: Vec::new(),
        focused: None,
        popup_window_count: 0,
        options_log: Arc::clone(&options_log),
    });
    let manager = Arc::new(MockWindowManager::with_foreground(
        "1Password - Vault",
        "1Password.exe",
    ));
    let (executor, _tools) =
        make_executor_with_uia_provider(uia, Some(manager), None, monitor_rect);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "隐私放大").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_zoom_private",
                "desktop_zoom_region",
                r#"{"region_image_xy":[100,100,400,300]}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_zoom_private");
        assert!(trigger);
        assert!(
            options.is_none(),
            "privacy block must not attach extra image"
        );
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "privacy_paused");
        assert!(!output.to_string().contains("jpeg"));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("隐私放大"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert!(options_log.lock().expect("options log").is_empty());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_find_and_act_runs_isolated_subagent_zoom_click_and_delivers_compact_package() {
    let (main_cmd_tx, mut main_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (main_event_tx, main_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let main_connection = RealtimeConnection::from_channels(main_cmd_tx, main_event_rx);
    let (sub_cmd_tx, mut sub_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (sub_event_tx, sub_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let sub_connection = RealtimeConnection::from_channels(sub_cmd_tx, sub_event_rx);
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn RealtimeProvider> = Arc::new(ScriptedSubagentProvider {
        connections: Mutex::new(VecDeque::from([main_connection, sub_connection])),
        sessions: Arc::clone(&sessions),
    });

    let monitor_rect = MonitorRect {
        origin_x: 0,
        origin_y: 0,
        width: 640,
        height: 400,
    };
    let controls = vec![
        deep_control("保存", "btn_save", "Button", 100, 200, 80, 30),
        deep_control("红色色块", "redSwatch", "DataItem", 150, 150, 40, 40),
    ];
    let focused = deep_control("红色色块", "redSwatch", "DataItem", 150, 150, 40, 40);
    let uia = Arc::new(MockDeepUia {
        controls,
        focused: Some(focused),
        popup_window_count: 1,
        options_log: Arc::new(Mutex::new(Vec::new())),
    });
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, tools) = make_executor_with_uia_provider(uia, Some(manager), None, monitor_rect);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let mut engine = start_engine_with_dyn_provider(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            metrics: Some(Arc::clone(&metrics)),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let main_server = tokio::spawn(async move {
        expect_send_text(&mut main_cmd_rx, "定位并点击").await;
        send_event(
            &main_event_tx,
            function_call_done(
                "call_find",
                "desktop_find_and_act",
                r#"{"goal":"放大查看并点击保存","region_hint_image_xy":[50,50,350,260],"max_steps":5}"#,
                Some("resp_main_1"),
            ),
        )
        .await;
        send_event(&main_event_tx, response_done("resp_main_1")).await;
        let mut main_images = 0usize;
        let mut main_options = Vec::new();
        let (call_id, output, trigger) = loop {
            match recv_command(&mut main_cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => main_images += 1,
                RealtimeCommand::SetNextRequestOptions(options) => main_options.push(options),
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    let parsed: Value = serde_json::from_str(&output.output).expect("json output");
                    break (output.call_id, parsed, trigger_response);
                }
                other => panic!("unexpected main command while waiting find_and_act: {other:?}"),
            }
        };
        assert_eq!(call_id, "call_find");
        assert!(trigger);
        assert!(
            main_options.is_empty(),
            "main connection must not receive subagent extra images/options: {main_options:?}"
        );
        assert!(
            main_images >= 1,
            "main should receive verification screenshot"
        );
        assert_eq!(output["ok"], true);
        assert_eq!(output["goal"], "放大查看并点击保存");
        assert_eq!(output["steps_used"], 2);
        assert_eq!(output["max_steps"], 5);
        let summary = output["summary"].as_str().expect("summary");
        assert!(summary.contains("已点击保存按钮"), "summary={summary}");
        let actions = output["executed_actions"].as_array().expect("actions");
        assert!(actions.iter().any(|action| action == "desktop_zoom_region"));
        assert!(actions.iter().any(|action| action
            .as_str()
            .is_some_and(|label| label.starts_with("desktop_click"))));
        assert!(output["stopped_reason"].is_null());
        assert_eq!(output["foreground_window"]["title"], "QQ Main");
        assert_eq!(output["focused_control"]["name"], "红色色块");
        send_event(&main_event_tx, response_done("resp_main_2")).await;
    });

    let sub_server = tokio::spawn(async move {
        let mut initial_image = false;
        let mut initial_extra = false;
        loop {
            match recv_command(&mut sub_cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => initial_image = true,
                RealtimeCommand::SetNextRequestOptions(options) => {
                    if options.extra_images.len() == 1 {
                        initial_extra = true;
                        assert!(options.extra_images[0].caption.contains("局部高清放大图"));
                    }
                }
                RealtimeCommand::SendText {
                    text,
                    trigger_response,
                } => {
                    assert!(text.contains("放大查看并点击保存"));
                    assert!(trigger_response);
                    break;
                }
                other => panic!("unexpected sub command before SendText: {other:?}"),
            }
        }
        assert!(initial_image, "subagent should receive initial screen JPEG");
        assert!(
            initial_extra,
            "region_hint should attach initial SoM zoom image"
        );
        send_event(
            &sub_event_tx,
            function_call_done(
                "sub_call_zoom",
                "desktop_zoom_region",
                r#"{"region_image_xy":[120,100,360,260],"annotate_som":true,"query":"红","max_marks":5}"#,
                Some("sub_resp_1"),
            ),
        )
        .await;
        let (zoom_call_id, zoom_output, zoom_trigger, zoom_options) =
            expect_function_output_with_options(&mut sub_cmd_rx).await;
        assert_eq!(zoom_call_id, "sub_call_zoom");
        assert!(zoom_trigger);
        let zoom_options =
            zoom_options.expect("subagent zoom should attach extra image to sub only");
        assert_eq!(zoom_options.extra_images.len(), 1);
        assert_eq!(zoom_output["ok"], true);
        assert_eq!(zoom_output["rendered_marks"], 1);
        assert_eq!(zoom_output["marks"][0]["name"], "红色色块");
        send_event(&sub_event_tx, response_done("sub_resp_1")).await;
        send_event(
            &sub_event_tx,
            function_call_done(
                "sub_call_click",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("sub_resp_2"),
            ),
        )
        .await;
        let mut saw_click_image = false;
        let (click_call_id, click_output, click_trigger) = loop {
            match recv_command(&mut sub_cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => saw_click_image = true,
                RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    let parsed: Value = serde_json::from_str(&output.output).expect("json output");
                    break (output.call_id, parsed, trigger_response);
                }
                other => panic!("unexpected sub command while waiting click output: {other:?}"),
            }
        };
        assert_eq!(click_call_id, "sub_call_click");
        assert!(click_trigger);
        assert_eq!(click_output["ok"], true);
        assert_eq!(click_output["x"], 140);
        assert_eq!(click_output["y"], 215);
        assert!(
            saw_click_image,
            "subagent write action should refresh verification screenshot to sub"
        );
        send_event(&sub_event_tx, response_done("sub_resp_2")).await;
        send_event(
            &sub_event_tx,
            RealtimeEvent::TextDone {
                text: "已点击保存按钮".to_owned(),
                response_id: Some("sub_resp_final".to_owned()),
            },
        )
        .await;
        send_event(&sub_event_tx, response_done("sub_resp_final")).await;
        loop {
            match recv_command(&mut sub_cmd_rx).await {
                RealtimeCommand::Close => break,
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendFunctionCallOutput { .. } => {}
                other => panic!("unexpected sub command before Close: {other:?}"),
            }
        }
    });

    tokio::time::timeout(
        Duration::from_secs(8),
        engine.handle_user_text("定位并点击"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), main_server)
        .await
        .expect("main server timed out")
        .expect("main server panicked");
    tokio::time::timeout(Duration::from_secs(5), sub_server)
        .await
        .expect("sub server timed out")
        .expect("sub server panicked");
    assert_eq!(
        tools.input_calls.lock().expect("input calls").as_slice(),
        &["click:140,215,Left".to_owned()]
    );
    let recorded = sessions.lock().expect("sessions").clone();
    assert_eq!(recorded.len(), 2, "main + one isolated subagent connection");
    let sub_tools: Vec<&str> = recorded[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(sub_tools.len(), 7);
    for allowed in [
        "desktop_inspect_ui",
        "desktop_zoom_region",
        "desktop_read_screen_text",
        "desktop_click",
        "desktop_type",
        "desktop_hotkey",
        "desktop_scroll",
    ] {
        assert!(sub_tools.contains(&allowed), "missing {allowed}");
    }
    for forbidden in [
        "desktop_find_and_act",
        "desktop_batch",
        "system_shell",
        "system_open_app",
        "task_update_plan",
        "discover_mcp_tools",
    ] {
        assert!(!sub_tools.contains(&forbidden), "leaked {forbidden}");
    }
    let prompt = recorded[1].instructions.as_deref().unwrap_or("");
    assert!(prompt.contains("放大查看并点击保存"));
    assert!(prompt.contains("最多有 5 步预算"));
    assert_eq!(recorded[1].modalities, vec![RealtimeModality::Text]);
    let snapshot = engine.metrics_snapshot();
    assert_eq!(
        snapshot.tool.tools["desktop_find_and_act"].calls, 1,
        "outer find_and_act metric should stay single"
    );
    assert_eq!(
        snapshot.tool.tools["desktop_zoom_region"].calls, 1,
        "subagent zoom step should record its own tool metric"
    );
    assert_eq!(
        snapshot.tool.tools["desktop_click"].calls, 1,
        "subagent click step should record its own tool metric"
    );
    engine.shutdown().await.expect("shutdown");
}

#[allow(clippy::type_complexity)]
fn make_scripted_provider(
    include_sub: bool,
) -> (
    Arc<dyn RealtimeProvider>,
    Arc<Mutex<Vec<RealtimeSessionConfig>>>,
    mpsc::Receiver<RealtimeCommand>,
    mpsc::Sender<RealtimeEvent>,
    Option<mpsc::Receiver<RealtimeCommand>>,
    Option<mpsc::Sender<RealtimeEvent>>,
) {
    let (main_cmd_tx, main_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (main_event_tx, main_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let main_connection = RealtimeConnection::from_channels(main_cmd_tx, main_event_rx);
    let mut connections = VecDeque::from([main_connection]);
    let mut sub_cmd_rx = None;
    let mut sub_event_tx = None;
    if include_sub {
        let (sub_cmd_tx, sub_cmd_rx_inner) = mpsc::channel::<RealtimeCommand>(64);
        let (sub_event_tx_inner, sub_event_rx) = mpsc::channel::<RealtimeEvent>(64);
        connections.push_back(RealtimeConnection::from_channels(sub_cmd_tx, sub_event_rx));
        sub_cmd_rx = Some(sub_cmd_rx_inner);
        sub_event_tx = Some(sub_event_tx_inner);
    }
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn RealtimeProvider> = Arc::new(ScriptedSubagentProvider {
        connections: Mutex::new(connections),
        sessions: Arc::clone(&sessions),
    });
    (
        provider,
        sessions,
        main_cmd_rx,
        main_event_tx,
        sub_cmd_rx,
        sub_event_tx,
    )
}

#[tokio::test]
async fn desktop_find_and_act_subagent_max_steps_stops_and_enables_thinking() {
    let (provider, sessions, mut main_cmd_rx, main_event_tx, sub_cmd_rx, sub_event_tx) =
        make_scripted_provider(true);
    let mut sub_cmd_rx = sub_cmd_rx.expect("sub cmd rx");
    let sub_event_tx = sub_event_tx.expect("sub event tx");
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let uia = Arc::new(MockDeepUia {
        controls: Vec::new(),
        focused: None,
        popup_window_count: 0,
        options_log: Arc::new(Mutex::new(Vec::new())),
    });
    let (executor, _tools) = make_executor_with_uia_provider(uia, Some(manager), None, monitor());
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_with_dyn_provider(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        EngineTestExtras::default(),
    )
    .await;
    let main_server = tokio::spawn(async move {
        expect_send_text(&mut main_cmd_rx, "子流程步数").await;
        send_event(
            &main_event_tx,
            function_call_done(
                "call_find_cap",
                "desktop_find_and_act",
                r#"{"goal":"检查控件但不超步数","max_steps":1}"#,
                Some("resp_main_1"),
            ),
        )
        .await;
        send_event(&main_event_tx, response_done("resp_main_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut main_cmd_rx).await;
        assert_eq!(call_id, "call_find_cap");
        assert!(trigger);
        assert_eq!(
            options
                .expect("max steps failure should enable thinking")
                .thinking
                .as_deref(),
            Some("enabled")
        );
        assert_eq!(output["ok"], false);
        assert_eq!(output["stopped_reason"], "subagent_max_steps_reached");
        assert_eq!(output["steps_used"], 1);
        assert_eq!(output["max_steps"], 1);
        send_event(&main_event_tx, response_done("resp_main_2")).await;
    });
    let sub_server = tokio::spawn(async move {
        loop {
            match recv_command(&mut sub_cmd_rx).await {
                RealtimeCommand::SendText {
                    trigger_response, ..
                } => {
                    assert!(trigger_response);
                    break;
                }
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                other => panic!("unexpected sub command before SendText: {other:?}"),
            }
        }
        send_event(
            &sub_event_tx,
            function_call_done("sub_step_1", "desktop_inspect_ui", "{}", Some("sub_resp_1")),
        )
        .await;
        let (call_id, output, trigger, _) =
            expect_function_output_with_options(&mut sub_cmd_rx).await;
        assert_eq!(call_id, "sub_step_1");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        send_event(&sub_event_tx, response_done("sub_resp_1")).await;
        send_event(
            &sub_event_tx,
            function_call_done("sub_step_2", "desktop_inspect_ui", "{}", Some("sub_resp_2")),
        )
        .await;
        loop {
            match recv_command(&mut sub_cmd_rx).await {
                RealtimeCommand::Close => break,
                RealtimeCommand::SendFunctionCallOutput { .. } => {
                    panic!("subagent over-budget step must not execute");
                }
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                other => panic!("unexpected sub command before Close: {other:?}"),
            }
        }
    });
    tokio::time::timeout(
        Duration::from_secs(8),
        engine.handle_user_text("子流程步数"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), main_server)
        .await
        .expect("main server timed out")
        .expect("main server panicked");
    tokio::time::timeout(Duration::from_secs(5), sub_server)
        .await
        .expect("sub server timed out")
        .expect("sub server panicked");
    assert_eq!(sessions.lock().expect("sessions").len(), 2);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn desktop_find_and_act_subagent_aborts_immediately_on_kill_or_user_abort_and_closes() {
    for via_abort_handle in [false, true] {
        let (provider, sessions, mut main_cmd_rx, main_event_tx, sub_cmd_rx, sub_event_tx) =
            make_scripted_provider(true);
        let mut sub_cmd_rx = sub_cmd_rx.expect("sub cmd rx");
        let _sub_event_tx = sub_event_tx.expect("sub event tx");
        let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
        let uia = Arc::new(MockDeepUia {
            controls: Vec::new(),
            focused: None,
            popup_window_count: 0,
            options_log: Arc::new(Mutex::new(Vec::new())),
        });
        let (executor, _tools) =
            make_executor_with_uia_provider(uia, Some(manager), None, monitor());
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let mut engine = start_engine_with_dyn_provider(
            &provider,
            executor,
            confirmation,
            Arc::clone(&factory),
            ExecutionMode::Drive,
            EngineTestExtras::default(),
        )
        .await;
        let abort_handle = engine.abort_handle();
        let (started_tx, mut started_rx) = mpsc::channel::<()>(1);
        let main_server = tokio::spawn(async move {
            expect_send_text(&mut main_cmd_rx, "急停子流程").await;
            send_event(
                &main_event_tx,
                function_call_done(
                    "call_find_abort",
                    "desktop_find_and_act",
                    r#"{"goal":"等待被中断","max_steps":3}"#,
                    Some("resp_main_abort"),
                ),
            )
            .await;
            send_event(&main_event_tx, response_done("resp_main_abort")).await;
        });
        let sub_server = tokio::spawn(async move {
            loop {
                match recv_command(&mut sub_cmd_rx).await {
                    RealtimeCommand::SendText { .. } => break,
                    RealtimeCommand::SendImageJpeg(_)
                    | RealtimeCommand::SetNextRequestOptions(_) => {}
                    other => panic!("unexpected sub command before SendText: {other:?}"),
                }
            }
            let _ = started_tx.send(()).await;
            loop {
                match recv_command(&mut sub_cmd_rx).await {
                    RealtimeCommand::Close => break,
                    RealtimeCommand::SendFunctionCallOutput { .. } => {
                        panic!("aborted subagent must not emit function output");
                    }
                    RealtimeCommand::SendImageJpeg(_)
                    | RealtimeCommand::SetNextRequestOptions(_) => {}
                    other => panic!("unexpected sub command while aborting: {other:?}"),
                }
            }
        });
        let mut turn = Box::pin(engine.handle_user_text("急停子流程"));
        tokio::select! {
            result = &mut turn => panic!("turn ended before subagent started: {result:?}"),
            started = started_rx.recv() => assert!(started.is_some()),
        }
        if via_abort_handle {
            abort_handle.cancel();
        } else {
            factory.current_token().cancel();
        }
        tokio::time::timeout(Duration::from_secs(5), &mut turn)
            .await
            .expect("abort timed out")
            .expect("aborted turn should finish cleanly");
        drop(turn);
        tokio::time::timeout(Duration::from_secs(5), main_server)
            .await
            .expect("main server timed out")
            .expect("main server panicked");
        tokio::time::timeout(Duration::from_secs(5), sub_server)
            .await
            .expect("sub server timed out")
            .expect("sub server panicked");
        assert_eq!(engine.state(), dive_core::SessionState::Listening);
        assert_eq!(
            sessions.lock().expect("sessions").len(),
            2,
            "main + sub connection should have been opened"
        );
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn desktop_find_and_act_subagent_confirmation_approval_and_rejection() {
    for allow in [true, false] {
        let (provider, _sessions, mut main_cmd_rx, main_event_tx, sub_cmd_rx, sub_event_tx) =
            make_scripted_provider(true);
        let mut sub_cmd_rx = sub_cmd_rx.expect("sub cmd rx");
        let sub_event_tx = sub_event_tx.expect("sub event tx");
        let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
        let uia = Arc::new(MockDeepUia {
            controls: high_risk_delete_controls(),
            focused: None,
            popup_window_count: 0,
            options_log: Arc::new(Mutex::new(Vec::new())),
        });
        let overlay = Arc::new(MockOverlay::new(true));
        let overlay_trait: Arc<dyn OverlayController> = overlay.clone();
        let (executor, tools) = make_executor_with_uia_provider(
            uia,
            Some(manager),
            Some(Arc::clone(&overlay_trait)),
            monitor(),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
        let confirmation = Arc::new(MockConfirmationHandler {
            allow,
            calls: Arc::clone(&confirmation_calls),
        });
        let mut engine = start_engine_with_dyn_provider(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            EngineTestExtras {
                overlay: Some(overlay_trait),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let main_server = tokio::spawn(async move {
            expect_send_text(&mut main_cmd_rx, "子流程删除").await;
            send_event(
                &main_event_tx,
                function_call_done(
                    "call_find_confirm",
                    "desktop_find_and_act",
                    r#"{"goal":"删除条目","max_steps":3}"#,
                    Some("resp_main_1"),
                ),
            )
            .await;
            send_event(&main_event_tx, response_done("resp_main_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut main_cmd_rx).await;
            assert_eq!(call_id, "call_find_confirm");
            if allow {
                assert!(trigger);
                assert!(options.is_none());
                assert_eq!(output["ok"], true);
                assert!(output["summary"]
                    .as_str()
                    .is_some_and(|summary| summary.contains("已删除")));
                send_event(&main_event_tx, response_done("resp_main_2")).await;
            } else {
                assert!(!trigger);
                assert!(options.is_none());
                assert_eq!(output["ok"], false);
                assert_eq!(output["stopped_reason"], "user_rejected");
                assert_eq!(output["code"], "user_rejected");
            }
        });
        let sub_server = tokio::spawn(async move {
            loop {
                match recv_command(&mut sub_cmd_rx).await {
                    RealtimeCommand::SendText { .. } => break,
                    RealtimeCommand::SendImageJpeg(_)
                    | RealtimeCommand::SetNextRequestOptions(_) => {}
                    other => panic!("unexpected sub command before SendText: {other:?}"),
                }
            }
            send_event(
                &sub_event_tx,
                function_call_done(
                    "sub_delete_click",
                    "desktop_click",
                    r#"{"target":"删除"}"#,
                    Some("sub_resp_1"),
                ),
            )
            .await;
            if allow {
                let (call_id, output, trigger, _) =
                    expect_function_output_with_options(&mut sub_cmd_rx).await;
                assert_eq!(call_id, "sub_delete_click");
                assert!(trigger);
                assert_eq!(output["ok"], true);
                assert_eq!(output["x"], 250);
                assert_eq!(output["y"], 320);
                send_event(&sub_event_tx, response_done("sub_resp_1")).await;
                send_event(
                    &sub_event_tx,
                    RealtimeEvent::TextDone {
                        text: "已删除".to_owned(),
                        response_id: Some("sub_resp_final".to_owned()),
                    },
                )
                .await;
                send_event(&sub_event_tx, response_done("sub_resp_final")).await;
            }
            loop {
                match recv_command(&mut sub_cmd_rx).await {
                    RealtimeCommand::Close => break,
                    RealtimeCommand::SendFunctionCallOutput { .. } if !allow => {
                        panic!("rejected subagent click must not emit output");
                    }
                    RealtimeCommand::SendFunctionCallOutput { .. }
                    | RealtimeCommand::SendImageJpeg(_)
                    | RealtimeCommand::SetNextRequestOptions(_) => {}
                    other => panic!("unexpected sub command before Close: {other:?}"),
                }
            }
        });
        tokio::time::timeout(
            Duration::from_secs(8),
            engine.handle_user_text("子流程删除"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), main_server)
            .await
            .expect("main server timed out")
            .expect("main server panicked");
        tokio::time::timeout(Duration::from_secs(5), sub_server)
            .await
            .expect("sub server timed out")
            .expect("sub server panicked");
        assert_eq!(confirmation_calls.lock().expect("calls").len(), 1);
        if allow {
            assert_eq!(
                tools.input_calls.lock().expect("input calls").as_slice(),
                &["click:250,320,Left".to_owned()]
            );
        } else {
            assert!(tools.input_calls.lock().expect("input calls").is_empty());
            assert!(overlay.commands().contains(&OverlayCommand::Clear));
        }
        assert_eq!(engine.state(), dive_core::SessionState::Listening);
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn desktop_find_and_act_guide_privacy_and_missing_provider_paths() {
    // Guide mode: guide_only, no sub connection.
    {
        let (provider, sessions, mut main_cmd_rx, main_event_tx, _sub_rx, _sub_tx) =
            make_scripted_provider(false);
        let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
        let uia = Arc::new(MockDeepUia {
            controls: Vec::new(),
            focused: None,
            popup_window_count: 0,
            options_log: Arc::new(Mutex::new(Vec::new())),
        });
        let (executor, _tools) =
            make_executor_with_uia_provider(uia, Some(manager), None, monitor());
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let mut engine = start_engine_with_dyn_provider(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Guide,
            EngineTestExtras::default(),
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut main_cmd_rx, "查找控件").await;
            send_event(
                &main_event_tx,
                function_call_done(
                    "call_find_guide",
                    "desktop_find_and_act",
                    r#"{"goal":"查找控件"}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&main_event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut main_cmd_rx).await;
            assert_eq!(call_id, "call_find_guide");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["guide_only"], true);
            send_event(&main_event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("查找控件"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(sessions.lock().expect("sessions").len(), 1);
        engine.shutdown().await.expect("shutdown");
    }

    // Privacy window: privacy_paused, no sub connection.
    {
        let (provider, sessions, mut main_cmd_rx, main_event_tx, _sub_rx, _sub_tx) =
            make_scripted_provider(false);
        let manager = Arc::new(MockWindowManager::with_foreground(
            "1Password - Vault",
            "1Password.exe",
        ));
        let uia = Arc::new(MockDeepUia {
            controls: Vec::new(),
            focused: None,
            popup_window_count: 0,
            options_log: Arc::new(Mutex::new(Vec::new())),
        });
        let (executor, _tools) =
            make_executor_with_uia_provider(uia, Some(manager), None, monitor());
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
        let mut engine = start_engine_with_dyn_provider(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            EngineTestExtras {
                privacy_filter: Some(filter),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut main_cmd_rx, "隐私定位").await;
            send_event(
                &main_event_tx,
                function_call_done(
                    "call_find_private",
                    "desktop_find_and_act",
                    r#"{"goal":"查找控件"}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&main_event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut main_cmd_rx).await;
            assert_eq!(call_id, "call_find_private");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "privacy_paused");
            send_event(&main_event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("隐私定位"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(sessions.lock().expect("sessions").len(), 1);
        engine.shutdown().await.expect("shutdown");
    }

    // Missing realtime_provider injection: graceful subagent_unavailable.
    {
        let (provider, mut main_cmd_rx, main_event_tx) = mock_provider();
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
        let server = tokio::spawn(async move {
            expect_send_text(&mut main_cmd_rx, "无Provider定位").await;
            send_event(
                &main_event_tx,
                function_call_done(
                    "call_find_unavailable",
                    "desktop_find_and_act",
                    r#"{"goal":"查找控件"}"#,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&main_event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut main_cmd_rx).await;
            assert_eq!(call_id, "call_find_unavailable");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "subagent_unavailable");
            assert_eq!(
                output["message"],
                "未配置子流程 Provider，请直接使用 desktop_inspect_ui / desktop_zoom_region 完成定位。"
            );
            send_event(&main_event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("无Provider定位"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn parallel_zoom_and_task_plan_keep_extra_images_sticky_until_response_done() {
    let monitor_rect = MonitorRect {
        origin_x: 0,
        origin_y: 0,
        width: 640,
        height: 400,
    };
    let uia = Arc::new(MockDeepUia {
        controls: vec![deep_control(
            "红色色块",
            "redSwatch",
            "DataItem",
            150,
            150,
            40,
            40,
        )],
        focused: None,
        popup_window_count: 0,
        options_log: Arc::new(Mutex::new(Vec::new())),
    });
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) =
        make_executor_with_uia_provider(uia, Some(manager), None, monitor_rect);
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "并行放大").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_zoom_parallel",
                "desktop_zoom_region",
                r#"{"region_image_xy":[100,100,400,300],"max_marks":5}"#,
                Some("resp_parallel"),
            ),
        )
        .await;
        send_event(
            &event_tx,
            function_call_done(
                "call_plan_parallel",
                "task_update_plan",
                r#"{"goal":"并行覆盖测试","steps":[{"title":"查看色块","status":"in_progress"}]}"#,
                Some("resp_parallel"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_parallel")).await;

        let (zoom_id, zoom_output, zoom_trigger, zoom_options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(zoom_id, "call_zoom_parallel");
        assert!(zoom_trigger);
        assert_eq!(zoom_output["ok"], true);
        let zoom_options = zoom_options.expect("zoom options");
        assert_eq!(zoom_options.extra_images.len(), 1);

        let (plan_id, plan_output, plan_trigger, plan_options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(plan_id, "call_plan_parallel");
        assert!(plan_trigger);
        assert_eq!(plan_output["ok"], true);
        let plan_options = plan_options.expect("parallel plan options");
        assert_eq!(
            plan_options.extra_images.len(),
            1,
            "parallel sibling must not overwrite/drop sticky zoom extra_images"
        );
        assert!(plan_options
            .observation_note
            .as_deref()
            .is_some_and(|note| note.contains("[当前任务进度]")));

        send_event(
            &event_tx,
            function_call_done(
                "call_after_parallel",
                "desktop_inspect_ui",
                "{}",
                Some("resp_after"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_after")).await;
        let (after_id, after_output, after_trigger, after_options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(after_id, "call_after_parallel");
        assert!(after_trigger);
        assert_eq!(after_output["ok"], true);
        let after_options = after_options.expect("plan note still present");
        assert!(
            after_options.extra_images.is_empty(),
            "extra_images must clear after ResponseDone, got {:?}",
            after_options.extra_images
        );
        send_event(&event_tx, response_done("resp_final")).await;
    });

    tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("并行放大"))
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[test]
fn apply_batch_drift_guard_ignores_own_process_and_expires_openapp_grace() {
    let mut expected_hwnd = Some(0x100);
    let mut expected_pid = Some(500);
    let mut seen: std::collections::HashSet<isize> = std::collections::HashSet::from([0x100]);
    let mut expect_window_change = false;
    let mut until: Option<Instant> = None;
    let own_process_window = WindowInfo {
        hwnd: 0x999,
        pid: std::process::id(),
        title: "ClawerDive".to_owned(),
        process_name: "clawerdive.exe".to_owned(),
        bounds: monitor(),
        is_visible: true,
        is_minimized: false,
        is_foreground: true,
    };
    let drift = super::engine::apply_batch_drift_guard(
        &mut expected_hwnd,
        &mut expected_pid,
        &mut seen,
        &mut expect_window_change,
        &mut until,
        Some(&own_process_window),
        false,
    );
    assert!(drift.is_none());
    assert_eq!(expected_hwnd, Some(0x100));
    assert_eq!(expected_pid, Some(500));
    assert!(!seen.contains(&0x999));
    assert!(seen.contains(&0x100));

    let other_process_window = WindowInfo {
        hwnd: 0x888,
        pid: 600,
        title: "Chrome".to_owned(),
        process_name: "chrome.exe".to_owned(),
        bounds: monitor(),
        is_visible: true,
        is_minimized: false,
        is_foreground: true,
    };
    // Expired OpenApp grace: cross-process focus steal must hard stop.
    expect_window_change = true;
    until = Some(Instant::now() - Duration::from_millis(1));
    let drift = super::engine::apply_batch_drift_guard(
        &mut expected_hwnd,
        &mut expected_pid,
        &mut seen,
        &mut expect_window_change,
        &mut until,
        Some(&other_process_window),
        false,
    );
    assert_eq!(drift, Some(false));
    assert_eq!(expected_hwnd, Some(0x100));
    assert_eq!(expected_pid, Some(500));

    // Active grace still rebaselines to the OpenApp target window.
    expect_window_change = true;
    until = Some(Instant::now() + Duration::from_secs(1));
    let drift = super::engine::apply_batch_drift_guard(
        &mut expected_hwnd,
        &mut expected_pid,
        &mut seen,
        &mut expect_window_change,
        &mut until,
        Some(&other_process_window),
        false,
    );
    assert!(drift.is_none());
    assert_eq!(expected_hwnd, Some(0x888));
    assert_eq!(expected_pid, Some(600));
    assert!(!expect_window_change);
}

#[tokio::test]
async fn localize_with_uia_skips_global_deep_query_after_slow_local_region() {
    struct SlowLocalDeepUia {
        calls: Arc<AtomicUsize>,
    }
    impl UiaProvider for SlowLocalDeepUia {
        fn foreground_tree(&self, _limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
            Ok(UiaTreeSnapshot {
                controls: Vec::new(),
                elapsed_ms: 1.0,
                visited_nodes: 0,
                truncated: false,
                timed_out: false,
            })
        }
        fn inspect_with_options(
            &self,
            options: &UiaQueryOptions,
        ) -> Result<dive_windows::UiaInspectResult, WindowsError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if options.region.is_some() {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(dive_windows::UiaInspectResult {
                tree: UiaTreeSnapshot {
                    controls: Vec::new(),
                    elapsed_ms: 250.0,
                    visited_nodes: 0,
                    truncated: false,
                    timed_out: false,
                },
                focused: None,
                popup_window_count: 0,
            })
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let uia = Arc::new(SlowLocalDeepUia {
        calls: Arc::clone(&calls),
    });
    let (executor, _tools) = make_executor_with_uia_provider(uia, None, None, monitor());
    let started = Instant::now();
    let attempt = executor
        .localize_with_uia("自绘目标", Some(NormalizedPoint { x: 500.0, y: 500.0 }))
        .await;
    assert!(matches!(attempt, LocalizationAttempt::NeedsGrounding(_)));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "slow local region query must skip the second global deep scan"
    );
    assert!(started.elapsed() < Duration::from_millis(450));
}

struct PrivacySwitchingProvider {
    connections: Mutex<VecDeque<RealtimeConnection>>,
    sessions: Arc<Mutex<Vec<RealtimeSessionConfig>>>,
    manager: Arc<MockWindowManager>,
}

impl RealtimeProvider for PrivacySwitchingProvider {
    fn provider_name(&self) -> &str {
        "privacy-switching-provider"
    }

    fn model_name(&self) -> &str {
        "privacy-switching-model"
    }

    fn connect(
        &self,
        session: RealtimeSessionConfig,
    ) -> BoxFuture<'_, Result<RealtimeConnection, ProviderError>> {
        let index = if let Ok(mut sessions) = self.sessions.lock() {
            let index = sessions.len();
            sessions.push(session);
            index
        } else {
            0
        };
        if index == 1 {
            set_mock_foreground_pid(
                &self.manager,
                0x444,
                600,
                "1Password - Vault",
                "1Password.exe",
            );
        }
        let connection = self
            .connections
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front());
        Box::pin(async move {
            connection.ok_or_else(|| {
                ProviderError::Connection("privacy provider has no connection".to_owned())
            })
        })
    }
}

struct PrivacyAfterClickInput {
    manager: Arc<MockWindowManager>,
}

impl InputController for PrivacyAfterClickInput {
    fn move_cursor(&mut self, _point: PhysicalPoint) -> Result<(), WindowsError> {
        Ok(())
    }
    fn click(&mut self, _point: PhysicalPoint, _button: MouseButton) -> Result<(), WindowsError> {
        set_mock_foreground_pid(
            &self.manager,
            0x444,
            600,
            "1Password - Vault",
            "1Password.exe",
        );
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

#[tokio::test]
async fn subagent_privacy_switch_after_connect_blocks_before_any_image_upload() {
    let (main_cmd_tx, mut main_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (main_event_tx, main_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let main_connection = RealtimeConnection::from_channels(main_cmd_tx, main_event_rx);
    let (sub_cmd_tx, mut sub_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (sub_event_tx, sub_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let _sub_event_tx = sub_event_tx;
    let sub_connection = RealtimeConnection::from_channels(sub_cmd_tx, sub_event_rx);
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    set_mock_foreground_pid(&manager, 0x100, 500, "QQ Main", "QQ.exe");
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn RealtimeProvider> = Arc::new(PrivacySwitchingProvider {
        connections: Mutex::new(VecDeque::from([main_connection, sub_connection])),
        sessions: Arc::clone(&sessions),
        manager: Arc::clone(&manager),
    });
    let uia = Arc::new(MockDeepUia {
        controls: Vec::new(),
        focused: None,
        popup_window_count: 0,
        options_log: Arc::new(Mutex::new(Vec::new())),
    });
    let (executor, _tools) =
        make_executor_with_uia_provider(uia, Some(Arc::clone(&manager)), None, monitor());
    let (high_res, _high_res_calls) = mock_high_res_with_raw(raw_bgra_frame(640, 400));
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
    let mut engine = start_engine_with_dyn_provider(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        EngineTestExtras {
            high_res_frame: Some(high_res),
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let main_server = tokio::spawn(async move {
        expect_send_text(&mut main_cmd_rx, "隐私切换定位").await;
        send_event(
            &main_event_tx,
            function_call_done(
                "call_find_privacy_connect",
                "desktop_find_and_act",
                r#"{"goal":"找按钮"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&main_event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut main_cmd_rx).await;
        assert_eq!(call_id, "call_find_privacy_connect");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "privacy_paused");
        assert_eq!(output["stopped_reason"], "privacy_paused");
        send_event(&main_event_tx, response_done("resp_2")).await;
    });
    let sub_server = tokio::spawn(async move {
        match recv_command(&mut sub_cmd_rx).await {
            RealtimeCommand::Close => {}
            RealtimeCommand::SendImageJpeg(_) => {
                panic!("privacy window must not upload initial image to sub")
            }
            RealtimeCommand::SendText { .. } | RealtimeCommand::SendFunctionCallOutput { .. } => {
                panic!("privacy switch after connect must early-exit before sub loop")
            }
            RealtimeCommand::SetNextRequestOptions(_) => {
                panic!("privacy switch after connect must not attach sub options")
            }
            other => panic!("unexpected sub command: {other:?}"),
        }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("隐私切换定位"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), main_server)
        .await
        .expect("main server timed out")
        .expect("main server panicked");
    tokio::time::timeout(Duration::from_secs(5), sub_server)
        .await
        .expect("sub server timed out")
        .expect("sub server panicked");
    assert_eq!(sessions.lock().expect("sessions").len(), 2);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn subagent_privacy_switch_after_write_blocks_verification_upload_and_stops() {
    let (main_cmd_tx, mut main_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (main_event_tx, main_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let main_connection = RealtimeConnection::from_channels(main_cmd_tx, main_event_rx);
    let (sub_cmd_tx, mut sub_cmd_rx) = mpsc::channel::<RealtimeCommand>(64);
    let (sub_event_tx, sub_event_rx) = mpsc::channel::<RealtimeEvent>(64);
    let sub_connection = RealtimeConnection::from_channels(sub_cmd_tx, sub_event_rx);
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    set_mock_foreground_pid(&manager, 0x100, 500, "QQ Main", "QQ.exe");
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn RealtimeProvider> = Arc::new(ScriptedSubagentProvider {
        connections: Mutex::new(VecDeque::from([main_connection, sub_connection])),
        sessions: Arc::clone(&sessions),
    });
    let uia = Arc::new(MockDeepUia {
        controls: vec![deep_control("保存", "btn_save", "Button", 100, 200, 80, 30)],
        focused: None,
        popup_window_count: 0,
        options_log: Arc::new(Mutex::new(Vec::new())),
    });
    let clipboard = MockClipboard {
        state: Arc::new(Mutex::new(Some("original".to_owned()))),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let system = MockSystem {
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let executor = Arc::new(
        DesktopToolExecutor::new(
            Box::new(PrivacyAfterClickInput {
                manager: Arc::clone(&manager),
            }),
            uia,
            Arc::new(clipboard),
            Arc::new(system),
            monitor(),
            false,
        )
        .with_window_manager(manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
    let mut engine = start_engine_with_dyn_provider(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        EngineTestExtras {
            privacy_filter: Some(filter),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let main_server = tokio::spawn(async move {
        expect_send_text(&mut main_cmd_rx, "隐私写操作").await;
        send_event(
            &main_event_tx,
            function_call_done(
                "call_find_privacy_write",
                "desktop_find_and_act",
                r#"{"goal":"点击保存并触发隐私"}"#,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&main_event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut main_cmd_rx).await;
        assert_eq!(call_id, "call_find_privacy_write");
        assert!(trigger);
        assert_eq!(
            options
                .expect("failure should enable thinking")
                .thinking
                .as_deref(),
            Some("enabled")
        );
        assert_eq!(output["ok"], false);
        assert_eq!(output["stopped_reason"], "privacy_paused");
        send_event(&main_event_tx, response_done("resp_2")).await;
    });
    let sub_server = tokio::spawn(async move {
        loop {
            match recv_command(&mut sub_cmd_rx).await {
                RealtimeCommand::SendText { .. } => break,
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                other => panic!("unexpected sub command before SendText: {other:?}"),
            }
        }
        send_event(
            &sub_event_tx,
            function_call_done(
                "sub_privacy_click",
                "desktop_click",
                r#"{"target":"保存"}"#,
                Some("sub_resp_1"),
            ),
        )
        .await;
        match recv_command(&mut sub_cmd_rx).await {
            RealtimeCommand::Close => {}
            RealtimeCommand::SendImageJpeg(_) => {
                panic!("privacy switch after write must not send verification image to sub")
            }
            RealtimeCommand::SendFunctionCallOutput { output, .. } => {
                panic!(
                    "privacy switch after write must stop before forwarding output: {}",
                    output.output
                )
            }
            RealtimeCommand::SetNextRequestOptions(_) => {
                panic!("privacy switch after write must not attach further options")
            }
            other => panic!("unexpected sub command after click: {other:?}"),
        }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("隐私写操作"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), main_server)
        .await
        .expect("main server timed out")
        .expect("main server panicked");
    tokio::time::timeout(Duration::from_secs(5), sub_server)
        .await
        .expect("sub server timed out")
        .expect("sub server panicked");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ppt_inspect_slide_returns_tree_guide_privacy_and_unavailable_errors() {
    // Drive: read-only object tree via live bridge, no verification frame.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot(
            "Deck",
            2,
            "封面标题",
        )));
        let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
        let (executor, _tools) = make_executor_with_ppt(
            Arc::clone(&bridge) as Arc<dyn PptBridge>,
            false,
            Some(manager),
        );
        let metrics = Arc::new(MetricsRegistry::new());
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            Some(Arc::clone(&metrics)),
            None,
            None,
            None,
            0,
            EngineTestExtras::default(),
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "检查幻灯片").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_inspect",
                    "ppt_inspect_slide",
                    r##"{"slide_index":2}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_inspect");
            assert!(trigger);
            assert!(
                options.is_none(),
                "read-only inspect must not attach options/images"
            );
            assert_eq!(output["ok"], true);
            assert_eq!(output["slide"]["presentation_name"], "Deck");
            assert_eq!(output["slide"]["slide_index"], 2);
            assert_eq!(output["slide"]["shapes"][0]["shape_id"], 2);
            assert_eq!(output["slide"]["shapes"][0]["text"], "封面标题");
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("检查幻灯片"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.inspect_calls(), 1);
        assert_eq!(bridge.inspect_args(), vec![Some(2)]);
        assert_eq!(bridge.edit_calls(), 0);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.tool.tools["ppt_inspect_slide"].calls, 1);
        assert_eq!(snapshot.tool.tools["ppt_inspect_slide"].successes, 1);
        engine.shutdown().await.expect("shutdown");
    }

    // Guide: guide_only without touching the bridge.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
        let (executor, _tools) =
            make_executor_with_ppt(Arc::clone(&bridge) as Arc<dyn PptBridge>, false, None);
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
            ExecutionMode::Guide,
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "引导看页").await;
            send_event(
                &event_tx,
                function_call_done("call_ppt_guide", "ppt_inspect_slide", "{}", Some("resp_1")),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_guide");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["guide_only"], true);
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("引导看页"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.inspect_calls(), 0);
        engine.shutdown().await.expect("shutdown");
    }

    // Privacy initial foreground block: never inspect or leak slide content.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot(
            "SECRET_DECK",
            1,
            "TOP_SECRET_TITLE",
        )));
        let manager = Arc::new(MockWindowManager::with_foreground(
            "1Password - Vault",
            "1Password.exe",
        ));
        let (executor, _tools) = make_executor_with_ppt(
            Arc::clone(&bridge) as Arc<dyn PptBridge>,
            false,
            Some(manager),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            None,
            None,
            None,
            None,
            0,
            EngineTestExtras {
                privacy_filter: Some(filter),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "隐私检查").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_private",
                    "ppt_inspect_slide",
                    "{}",
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_private");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "privacy_paused");
            let rendered = output.to_string();
            assert!(!rendered.contains("SECRET_DECK"));
            assert!(!rendered.contains("TOP_SECRET_TITLE"));
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("隐私检查"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.inspect_calls(), 0);
        engine.shutdown().await.expect("shutdown");
    }

    // Double privacy gate: window becomes private during inspect; snapshot must be discarded.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot(
            "SECRET_DECK",
            1,
            "TOP_SECRET_TITLE",
        )));
        let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
        let manager_cb = Arc::clone(&manager);
        bridge.set_after_inspect(Some(Arc::new(move || {
            manager_cb.set_foreground("1Password - Vault", "1Password.exe");
        })));
        let (executor, _tools) = make_executor_with_ppt(
            Arc::clone(&bridge) as Arc<dyn PptBridge>,
            false,
            Some(manager),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            None,
            None,
            None,
            None,
            0,
            EngineTestExtras {
                privacy_filter: Some(filter),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "隐私二次检查").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_private_after",
                    "ppt_inspect_slide",
                    "{}",
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_private_after");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "privacy_paused");
            assert!(!output.to_string().contains("TOP_SECRET_TITLE"));
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("隐私二次检查"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.inspect_calls(), 1);
        engine.shutdown().await.expect("shutdown");
    }

    // Bridge unsupported -> structured ppt_unavailable error.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
        bridge.set_inspect_error(MockPptError::Unsupported(
            "PowerPoint COM bridge is only supported on Windows".to_owned(),
        ));
        let (executor, _tools) =
            make_executor_with_ppt(Arc::clone(&bridge) as Arc<dyn PptBridge>, false, None);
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
            expect_send_text(&mut cmd_rx, "不可用检查").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_unavailable",
                    "ppt_inspect_slide",
                    "{}",
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_unavailable");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "ppt_unavailable");
            assert!(output["message"]
                .as_str()
                .is_some_and(|message| message.contains("PowerPoint COM bridge")));
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("不可用检查"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.inspect_calls(), 1);
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn ppt_edit_slide_drive_applies_batch_pushes_verification_frame_and_returns_tree_hint() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let bridge = Arc::new(MockPptBridge::with_edit_report(
        sample_ppt_snapshot("Deck", 1, "旧标题"),
        PptEditReport {
            applied_ops: 2,
            results: vec![
                PptEditOpResult {
                    op: "set_background".to_owned(),
                    ok: true,
                    shape_id: None,
                    message: None,
                },
                PptEditOpResult {
                    op: "add_textbox".to_owned(),
                    ok: true,
                    shape_id: Some(7),
                    message: None,
                },
            ],
            slide: sample_ppt_snapshot("Deck", 1, "设计师级封面"),
        },
    ));
    let manager = Arc::new(MockWindowManager::with_foreground(
        "封面.pptx - PowerPoint",
        "POWERPNT.EXE",
    ));
    let (executor, _tools) = make_executor_with_ppt(
        Arc::clone(&bridge) as Arc<dyn PptBridge>,
        false,
        Some(manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let signals = CaptureSignals::default();
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let watcher_signals = signals.clone();
    let watcher_tx = frame_tx.clone();
    let watcher_force = Arc::clone(&force_encode);
    let frame_watcher = tokio::spawn(async move {
        let mut initial_done = false;
        let mut edited_done = false;
        loop {
            if !initial_done && watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish_with_tag(test_jpeg_frame(b"TURN_START_FRAME"), 0);
                initial_done = true;
            }
            if !edited_done {
                let seq = watcher_signals.action_seq.load(Ordering::Acquire);
                if seq >= 1 {
                    watcher_tx.publish_with_tag(test_jpeg_frame(b"PPT_EDITED_FRAME"), seq);
                    edited_done = true;
                }
            }
            if initial_done && edited_done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        300,
        EngineTestExtras {
            capture_signals: Some(signals.clone()),
            ..EngineTestExtras::default()
        },
    )
    .await;

    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "制作设计师封面");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_ppt_edit",
                "ppt_edit_slide",
                r##"{
                    "slide_index": 1,
                    "operations": [
                        {"op":"set_background","gradient":{"style":"linear","angle_deg":45,"stops":[{"position":0,"color_hex":"#0B0D14"},{"position":1,"color_hex":"#6E1111"}]}},
                        {"op":"add_textbox","text":"设计师级封面","left_pt":120,"top_pt":140,"width_pt":720,"height_pt":150,"font_name":"微软雅黑","font_size_pt":60,"bold":true,"font_color_hex":"#FFD166","align":"center","fill_color_hex":"none","line_color_hex":"none"}
                    ]
                }"##,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let mut edited_frames = 0usize;
        let mut saw_options = None;
        let (call_id, output, trigger) = loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"PPT_EDITED_FRAME" {
                        edited_frames += 1;
                    }
                }
                RealtimeCommand::SetNextRequestOptions(options) => saw_options = Some(options),
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    assert!(
                        edited_frames >= 1,
                        "edited PowerPoint screen frame must precede function output"
                    );
                    let parsed: Value =
                        serde_json::from_str(&output.output).expect("function output JSON");
                    break (output.call_id, parsed, trigger_response);
                }
                other => {
                    panic!("unexpected command while awaiting ppt_edit_slide output: {other:?}")
                }
            }
        };
        assert_eq!(call_id, "call_ppt_edit");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["applied_ops"], 2);
        assert_eq!(output["results"].as_array().map(Vec::len), Some(2));
        assert_eq!(output["results"][1]["shape_id"], 7);
        assert_eq!(output["slide"]["presentation_name"], "Deck");
        assert_eq!(output["slide"]["shapes"][0]["text"], "设计师级封面");
        let hint = output["hint"].as_str().expect("hint");
        assert!(hint.contains("Ctrl+Z"));
        assert!(hint.contains("ppt_edit_slide"));
        assert!(hint.contains("截图"));
        let options = saw_options.expect("PowerPoint playbook options after edit");
        let note = options.observation_note.as_deref().unwrap_or("");
        assert!(note.contains("[应用操作提示: PowerPoint]"), "note={note}");
        assert!(note.contains("ppt_inspect_slide"));
        assert!(note.contains("ppt_edit_slide"));
        send_event(&event_tx, response_done("resp_2")).await;
    });

    tokio::time::timeout(
        Duration::from_secs(6),
        engine.handle_user_text("制作设计师封面"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), frame_watcher)
        .await
        .expect("frame watcher timed out")
        .expect("frame watcher panicked");
    assert_eq!(bridge.edit_calls(), 1);
    let requests = bridge.edit_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].slide_index, Some(1));
    assert_eq!(requests[0].operations.len(), 2);
    assert_eq!(requests[0].operations[0].op_name(), "set_background");
    assert_eq!(requests[0].operations[1].op_name(), "add_textbox");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].calls, 1);
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].successes, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ppt_edit_slide_ask_confirmation_approves_and_rejects_cleanly() {
    // Ask approve: confirmation before edit, arm_round again, then apply.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
        let manager = Arc::new(MockWindowManager::with_foreground(
            "演示文稿 - PowerPoint",
            "POWERPNT.EXE",
        ));
        let (executor, _tools) = make_executor_with_ppt(
            Arc::clone(&bridge) as Arc<dyn PptBridge>,
            false,
            Some(manager),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::clone(&confirmation_calls),
        });
        let overlay = Arc::new(MockOverlay::new(true));
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Ask,
            None,
            None,
            None,
            None,
            0,
            EngineTestExtras {
                overlay: Some(Arc::clone(&overlay) as Arc<dyn OverlayController>),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let mut events_rx = engine.subscribe_events();
        let server = tokio::spawn(async move {
            expect_send_text_with_options(&mut cmd_rx).await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_ask_ok",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"set_background","color_hex":"#0B0D14"}]}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, _options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_ask_ok");
            assert!(trigger);
            assert_eq!(output["ok"], true);
            assert_eq!(output["applied_ops"], 1);
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("精修标题"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        {
            let calls = confirmation_calls.lock().expect("confirmation calls");
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "ppt_edit_slide");
            assert!(calls[0].1.contains("ops=1"));
            assert!(calls[0].1.contains("set_background"));
        }
        assert_eq!(bridge.edit_calls(), 1);
        let events = drain_events(&mut events_rx);
        assert!(events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ConfirmationRequested { tool_name, .. } if tool_name == "ppt_edit_slide"
        )));
        assert!(overlay
            .commands()
            .iter()
            .any(|command| matches!(command, OverlayCommand::ShowTargetHighlight { .. })));
        assert_eq!(engine.state(), dive_core::SessionState::Listening);
        engine.shutdown().await.expect("shutdown");
    }

    // Ask reject: overlay cleared, no bridge call, TurnEnded -> Listening.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot(
            "SECRET_DECK",
            1,
            "TOP_SECRET",
        )));
        let manager = Arc::new(MockWindowManager::with_foreground(
            "演示文稿 - PowerPoint",
            "POWERPNT.EXE",
        ));
        let (executor, _tools) = make_executor_with_ppt(
            Arc::clone(&bridge) as Arc<dyn PptBridge>,
            false,
            Some(manager),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: false,
            calls: Arc::clone(&confirmation_calls),
        });
        let overlay = Arc::new(MockOverlay::new(true));
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Ask,
            None,
            None,
            None,
            None,
            0,
            EngineTestExtras {
                overlay: Some(Arc::clone(&overlay) as Arc<dyn OverlayController>),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text_with_options(&mut cmd_rx).await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_ask_no",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"delete_shape","shape_name":"Title 1"}]}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            let (call_id, output, trigger, _options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_ask_no");
            assert!(
                !trigger,
                "rejection ends the turn without triggering another response"
            );
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "user_rejected");
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("拒绝编辑"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(confirmation_calls.lock().expect("confirm calls").len(), 1);
        assert_eq!(bridge.edit_calls(), 0);
        assert!(overlay
            .commands()
            .iter()
            .any(|command| matches!(command, OverlayCommand::Clear)));
        assert_eq!(engine.state(), dive_core::SessionState::Listening);
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn ppt_edit_slide_dry_run_privacy_guide_and_bridge_error_flow() {
    // Dry-run: never touches the PowerPoint bridge.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
        let (executor, _tools) =
            make_executor_with_ppt(Arc::clone(&bridge) as Arc<dyn PptBridge>, true, None);
        let metrics = Arc::new(MetricsRegistry::new());
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            Some(Arc::clone(&metrics)),
            None,
            None,
            None,
            0,
            EngineTestExtras::default(),
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "演练编辑").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_dry",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"set_background","color_hex":"#0B0D14"},{"op":"add_slide"}]}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_dry");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], true);
            assert_eq!(output["dry_run"], true);
            assert_eq!(output["operation_count"], 2);
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("演练编辑"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.edit_calls(), 0);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.tool.tools["ppt_edit_slide"].calls, 1);
        assert_eq!(snapshot.tool.tools["ppt_edit_slide"].successes, 1);
        engine.shutdown().await.expect("shutdown");
    }

    // Guide mode: guide_only without bridge call.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
        let (executor, _tools) =
            make_executor_with_ppt(Arc::clone(&bridge) as Arc<dyn PptBridge>, false, None);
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
            ExecutionMode::Guide,
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "引导编辑").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_edit_guide",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"add_slide"}]}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_edit_guide");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["guide_only"], true);
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("引导编辑"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.edit_calls(), 0);
        engine.shutdown().await.expect("shutdown");
    }

    // Privacy window: block before touching the bridge or leaking slide data.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot(
            "SECRET_DECK",
            1,
            "TOP_SECRET",
        )));
        let manager = Arc::new(MockWindowManager::with_foreground(
            "1Password - Vault",
            "1Password.exe",
        ));
        let (executor, _tools) = make_executor_with_ppt(
            Arc::clone(&bridge) as Arc<dyn PptBridge>,
            false,
            Some(manager),
        );
        let factory = Arc::new(MockKillSwitchFactory::new());
        let confirmation = Arc::new(MockConfirmationHandler {
            allow: true,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let filter = Arc::new(PrivacyFilter::from_patterns(&["(?i)1password"]).expect("filter"));
        let mut engine = start_engine_extended(
            &provider,
            executor,
            confirmation,
            factory,
            ExecutionMode::Drive,
            None,
            None,
            None,
            None,
            0,
            EngineTestExtras {
                privacy_filter: Some(filter),
                ..EngineTestExtras::default()
            },
        )
        .await;
        let server = tokio::spawn(async move {
            expect_send_text(&mut cmd_rx, "隐私编辑").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_edit_private",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"add_slide"}]}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_edit_private");
            assert!(trigger);
            assert!(options.is_none());
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "privacy_paused");
            assert!(!output.to_string().contains("SECRET_DECK"));
            send_event(&event_tx, response_done("resp_2")).await;
        });
        tokio::time::timeout(Duration::from_secs(5), engine.handle_user_text("隐私编辑"))
            .await
            .expect("turn timed out")
            .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.edit_calls(), 0);
        engine.shutdown().await.expect("shutdown");
    }

    // Bridge errors: structured ppt_error, failure counter triggers thinking on second failure.
    {
        let (provider, mut cmd_rx, event_tx) = mock_provider();
        let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
        bridge.set_edit_error(MockPptError::Platform("COM boom".to_owned()));
        let (executor, _tools) =
            make_executor_with_ppt(Arc::clone(&bridge) as Arc<dyn PptBridge>, false, None);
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
            expect_send_text(&mut cmd_rx, "连续编辑失败").await;
            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_err_1",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"add_slide"}]}"##,
                    Some("resp_1"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_1")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_err_1");
            assert!(trigger);
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "ppt_error");
            assert!(output["message"]
                .as_str()
                .is_some_and(|message| message.contains("COM boom")));
            assert!(
                options.and_then(|options| options.thinking).is_none(),
                "first failure must not enable thinking yet"
            );

            send_event(
                &event_tx,
                function_call_done(
                    "call_ppt_err_2",
                    "ppt_edit_slide",
                    r##"{"operations":[{"op":"delete_shape","shape_name":"Title 1"}]}"##,
                    Some("resp_2"),
                ),
            )
            .await;
            send_event(&event_tx, response_done("resp_2")).await;
            let (call_id, output, trigger, options) =
                expect_function_output_with_options(&mut cmd_rx).await;
            assert_eq!(call_id, "call_ppt_err_2");
            assert!(trigger);
            assert_eq!(output["ok"], false);
            assert_eq!(output["code"], "ppt_error");
            assert_eq!(
                options
                    .expect("second failure should enable thinking")
                    .thinking
                    .as_deref(),
                Some("enabled")
            );
            send_event(&event_tx, response_done("resp_3")).await;
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            engine.handle_user_text("连续编辑失败"),
        )
        .await
        .expect("turn timed out")
        .expect("turn succeeded");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server timed out")
            .expect("server panicked");
        assert_eq!(bridge.edit_calls(), 2);
        engine.shutdown().await.expect("shutdown");
    }
}

struct SwitchForegroundConfirmation {
    manager: Arc<MockWindowManager>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl ConfirmationHandler for SwitchForegroundConfirmation {
    fn confirm<'a>(&'a self, tool_name: &'a str, summary: &'a str) -> BoxFuture<'a, bool> {
        let tool_name = tool_name.to_owned();
        let summary = summary.to_owned();
        let calls = Arc::clone(&self.calls);
        set_mock_foreground_pid(
            &self.manager,
            0x900,
            std::process::id(),
            "ClawerDive",
            "clawerdive.exe",
        );
        Box::pin(async move {
            if let Ok(mut calls) = calls.lock() {
                calls.push((tool_name, summary));
            }
            true
        })
    }
}

#[tokio::test]
async fn ppt_edit_slide_all_ops_failed_returns_error_without_verification_frame() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let initial = sample_ppt_snapshot("Deck", 1, "旧标题");
    let bridge = Arc::new(MockPptBridge::with_edit_report(
        initial.clone(),
        PptEditReport {
            applied_ops: 0,
            results: vec![
                PptEditOpResult {
                    op: "set_background".to_owned(),
                    ok: false,
                    shape_id: None,
                    message: Some("background failed".to_owned()),
                },
                PptEditOpResult {
                    op: "update_shape".to_owned(),
                    ok: false,
                    shape_id: None,
                    message: Some("shape not found".to_owned()),
                },
            ],
            slide: initial,
        },
    ));
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) = make_executor_with_ppt(
        Arc::clone(&bridge) as Arc<dyn PptBridge>,
        false,
        Some(manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let signals = CaptureSignals::default();
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let watcher_tx = frame_tx.clone();
    let watcher_force = Arc::clone(&force_encode);
    let frame_watcher = tokio::spawn(async move {
        loop {
            if watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish_with_tag(test_jpeg_frame(b"TURN_START_FRAME"), 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        300,
        EngineTestExtras {
            capture_signals: Some(signals),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "全失败编辑");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        let started = Instant::now();
        send_event(
            &event_tx,
            function_call_done(
                "call_ppt_all_failed",
                "ppt_edit_slide",
                r##"{"operations":[
                    {"op":"set_background","color_hex":"#0B0D14"},
                    {"op":"update_shape","shape_name":"Missing","text":"x"}
                ]}"##,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger) = loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) => {}
                RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    let elapsed = started.elapsed();
                    assert!(
                        elapsed < Duration::from_millis(300),
                        "all-failed edit must not wait for verification frame, elapsed={elapsed:?}"
                    );
                    let parsed: Value =
                        serde_json::from_str(&output.output).expect("function output JSON");
                    break (output.call_id, parsed, trigger_response);
                }
                other => panic!("unexpected command while waiting all-failed output: {other:?}"),
            }
        };
        assert_eq!(call_id, "call_ppt_all_failed");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], false);
        assert_eq!(output["applied_ops"], 0);
        assert_eq!(output["failed_ops"], 2);
        assert_eq!(output["results"].as_array().map(Vec::len), Some(2));
        assert_eq!(output["results"][0]["ok"], false);
        assert_eq!(output["results"][1]["ok"], false);
        assert_eq!(output["slide"]["shapes"][0]["text"], "旧标题");
        let hint = output["hint"].as_str().expect("hint");
        assert!(hint.contains("results"));
        assert!(hint.contains("slide"));
        assert!(hint.contains("错误信息"));
        assert!(hint.contains("修正参数"));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("全失败编辑"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), frame_watcher)
        .await
        .expect("frame watcher timed out")
        .expect("frame watcher panicked");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].calls, 1);
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].successes, 0);
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].failures, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ppt_edit_slide_partial_failure_refreshes_frame_and_reports_partial() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let initial = sample_ppt_snapshot("Deck", 1, "旧标题");
    let mut updated = sample_ppt_snapshot("Deck", 1, "部分成功标题");
    updated.slide_index = 1;
    let bridge = Arc::new(MockPptBridge::with_edit_report(
        initial,
        PptEditReport {
            applied_ops: 1,
            results: vec![
                PptEditOpResult {
                    op: "update_shape".to_owned(),
                    ok: true,
                    shape_id: Some(2),
                    message: None,
                },
                PptEditOpResult {
                    op: "add_textbox".to_owned(),
                    ok: false,
                    shape_id: None,
                    message: Some("textbox failed".to_owned()),
                },
            ],
            slide: updated,
        },
    ));
    let manager = Arc::new(MockWindowManager::with_foreground("QQ Main", "QQ.exe"));
    let (executor, _tools) = make_executor_with_ppt(
        Arc::clone(&bridge) as Arc<dyn PptBridge>,
        false,
        Some(manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let metrics = Arc::new(MetricsRegistry::new());
    let signals = CaptureSignals::default();
    let (frame_tx, frame_rx) = LatestFrameChannel::new();
    let force_encode = Arc::new(AtomicBool::new(false));
    let watcher_signals = signals.clone();
    let watcher_tx = frame_tx.clone();
    let watcher_force = Arc::clone(&force_encode);
    let frame_watcher = tokio::spawn(async move {
        let mut initial_done = false;
        let mut edited_done = false;
        loop {
            if !initial_done && watcher_force.swap(false, Ordering::AcqRel) {
                watcher_tx.publish_with_tag(test_jpeg_frame(b"TURN_START_FRAME"), 0);
                initial_done = true;
            }
            if !edited_done {
                let seq = watcher_signals.action_seq.load(Ordering::Acquire);
                if seq >= 1 {
                    watcher_tx.publish_with_tag(test_jpeg_frame(b"PPT_PARTIAL_FRAME"), seq);
                    edited_done = true;
                }
            }
            if initial_done && edited_done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        Some(Arc::clone(&metrics)),
        None,
        Some(frame_rx),
        Some(Arc::clone(&force_encode)),
        300,
        EngineTestExtras {
            capture_signals: Some(signals),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(_) | RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendText { text, .. } => {
                    assert_eq!(text, "部分失败编辑");
                    break;
                }
                other => panic!("unexpected command before SendText: {other:?}"),
            }
        }
        send_event(
            &event_tx,
            function_call_done(
                "call_ppt_partial",
                "ppt_edit_slide",
                r##"{"operations":[
                    {"op":"update_shape","shape_id":2,"text":"部分成功标题"},
                    {"op":"add_textbox","text":"New","left_pt":10,"top_pt":10,"width_pt":100,"height_pt":40}
                ]}"##,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let mut edited_frames = 0usize;
        let (call_id, output, trigger) = loop {
            match recv_command(&mut cmd_rx).await {
                RealtimeCommand::SendImageJpeg(bytes) => {
                    if bytes == b"PPT_PARTIAL_FRAME" {
                        edited_frames += 1;
                    }
                }
                RealtimeCommand::SetNextRequestOptions(_) => {}
                RealtimeCommand::SendFunctionCallOutput {
                    output,
                    trigger_response,
                } => {
                    assert!(
                        edited_frames >= 1,
                        "partial failure with applied_ops > 0 must refresh one verification frame"
                    );
                    let parsed: Value =
                        serde_json::from_str(&output.output).expect("function output JSON");
                    break (output.call_id, parsed, trigger_response);
                }
                other => panic!("unexpected command while waiting partial output: {other:?}"),
            }
        };
        assert_eq!(call_id, "call_ppt_partial");
        assert!(trigger);
        assert_eq!(output["ok"], false);
        assert_eq!(output["partial"], true);
        assert_eq!(output["applied_ops"], 1);
        assert_eq!(output["failed_ops"], 1);
        assert_eq!(output["results"].as_array().map(Vec::len), Some(2));
        assert_eq!(output["results"][0]["ok"], true);
        assert_eq!(output["results"][1]["ok"], false);
        assert_eq!(output["results"][1]["message"], "textbox failed");
        assert_eq!(output["slide"]["shapes"][0]["text"], "部分成功标题");
        let hint = output["hint"].as_str().expect("hint");
        assert!(hint.contains("Ctrl+Z"));
        assert!(hint.contains("ppt_edit_slide"));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("部分失败编辑"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    tokio::time::timeout(Duration::from_secs(2), frame_watcher)
        .await
        .expect("frame watcher timed out")
        .expect("frame watcher panicked");
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].calls, 1);
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].successes, 0);
    assert_eq!(snapshot.tool.tools["ppt_edit_slide"].failures, 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ppt_platform_not_running_and_no_active_presentation_maps_to_unavailable() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
    bridge.set_inspect_error(MockPptError::Platform(
        "PowerPoint is not running or has no active presentation".to_owned(),
    ));
    let (executor, _tools) =
        make_executor_with_ppt(Arc::clone(&bridge) as Arc<dyn PptBridge>, false, None);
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
        expect_send_text(&mut cmd_rx, "检查未打开").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_ppt_not_running",
                "ppt_inspect_slide",
                "{}",
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_ppt_not_running");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "ppt_unavailable");
        assert!(output["message"]
            .as_str()
            .is_some_and(|message| message.contains("PowerPoint is not running")));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("检查未打开"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(bridge.inspect_calls(), 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ppt_edit_ask_confirmation_self_process_foreground_keeps_powerpoint_playbook() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot("Deck", 1, "标题")));
    let manager = Arc::new(MockWindowManager::with_foreground(
        "演示文稿 - PowerPoint",
        "POWERPNT.EXE",
    ));
    let (executor, _tools) = make_executor_with_ppt(
        Arc::clone(&bridge) as Arc<dyn PptBridge>,
        false,
        Some(Arc::clone(&manager)),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation_calls = Arc::new(Mutex::new(Vec::new()));
    let confirmation = Arc::new(SwitchForegroundConfirmation {
        manager: Arc::clone(&manager),
        calls: Arc::clone(&confirmation_calls),
    });
    let mut engine = start_engine(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Ask,
    )
    .await;
    let server = tokio::spawn(async move {
        let (text, trigger, initial_options) = expect_send_text_with_options(&mut cmd_rx).await;
        assert_eq!(text, "确认后保持提示词");
        assert!(trigger);
        let initial_note = initial_options
            .and_then(|options| options.observation_note)
            .unwrap_or_default();
        assert!(
            initial_note.contains("[应用操作提示: PowerPoint]"),
            "initial note={initial_note}"
        );
        send_event(
            &event_tx,
            function_call_done(
                "call_ppt_self_pid",
                "ppt_edit_slide",
                r##"{"operations":[{"op":"set_background","color_hex":"#0B0D14"}]}"##,
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_ppt_self_pid");
        assert!(trigger);
        assert_eq!(output["ok"], true);
        assert_eq!(output["partial"], false);
        assert_eq!(output["applied_ops"], 1);
        assert_eq!(output["failed_ops"], 0);
        let options = options.expect("next round options should include PowerPoint playbook");
        let note = options.observation_note.as_deref().unwrap_or("");
        assert!(
            note.contains("[应用操作提示: PowerPoint]"),
            "self-process foreground must not overwrite POWERPNT playbook, note={note}"
        );
        assert!(note.contains("ppt_inspect_slide"));
        assert!(note.contains("ppt_edit_slide"));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("确认后保持提示词"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(confirmation_calls.lock().expect("calls").len(), 1);
    assert_eq!(bridge.edit_calls(), 1);
    let foreground = manager
        .foreground_window()
        .expect("foreground")
        .expect("window");
    assert_eq!(foreground.pid, std::process::id());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ppt_inspect_blocks_when_privacy_flag_set_even_if_own_process_is_foreground() {
    let (provider, mut cmd_rx, event_tx) = mock_provider();
    let bridge = Arc::new(MockPptBridge::new(sample_ppt_snapshot(
        "SECRET_DECK",
        1,
        "TOP_SECRET",
    )));
    let manager = Arc::new(MockWindowManager::default());
    set_mock_foreground_pid(
        &manager,
        0x901,
        std::process::id(),
        "ClawerDive",
        "clawerdive.exe",
    );
    let (executor, _tools) = make_executor_with_ppt(
        Arc::clone(&bridge) as Arc<dyn PptBridge>,
        false,
        Some(manager),
    );
    let factory = Arc::new(MockKillSwitchFactory::new());
    let confirmation = Arc::new(MockConfirmationHandler {
        allow: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let signals = CaptureSignals::default();
    signals.privacy_paused.store(true, Ordering::Release);
    let mut engine = start_engine_extended(
        &provider,
        executor,
        confirmation,
        factory,
        ExecutionMode::Drive,
        None,
        None,
        None,
        None,
        0,
        EngineTestExtras {
            capture_signals: Some(signals),
            ..EngineTestExtras::default()
        },
    )
    .await;
    let server = tokio::spawn(async move {
        expect_send_text(&mut cmd_rx, "隐私标志检查").await;
        send_event(
            &event_tx,
            function_call_done(
                "call_ppt_privacy_flag",
                "ppt_inspect_slide",
                "{}",
                Some("resp_1"),
            ),
        )
        .await;
        send_event(&event_tx, response_done("resp_1")).await;
        let (call_id, output, trigger, options) =
            expect_function_output_with_options(&mut cmd_rx).await;
        assert_eq!(call_id, "call_ppt_privacy_flag");
        assert!(trigger);
        assert!(options.is_none());
        assert_eq!(output["ok"], false);
        assert_eq!(output["code"], "privacy_paused");
        assert!(!output.to_string().contains("SECRET_DECK"));
        send_event(&event_tx, response_done("resp_2")).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.handle_user_text("隐私标志检查"),
    )
    .await
    .expect("turn timed out")
    .expect("turn succeeded");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server timed out")
        .expect("server panicked");
    assert_eq!(bridge.inspect_calls(), 0);
    engine.shutdown().await.expect("shutdown");
}
