//! Platform-independent desktop primitive executor.
//!
//! All synchronous OS-facing calls (input, UIA, clipboard, system tools) are
//! executed through `tokio::task::spawn_blocking`; this module itself contains
//! no Win32 calls and is exercised with mocks in unit tests.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use dive_core::metrics::LocalizationSource;
use dive_core::ActionId;
use dive_providers::BoxFuture;
use dive_windows::coords::normalized_to_physical;
use dive_windows::{
    clamp_point_to_monitor, ClipboardProvider, InputController, MonitorRect, MouseButton,
    NormalizedPoint, PhysicalPoint, UiaControlSnapshot, UiaProvider, VirtualKey, WindowsError,
};
use serde_json::{json, Value};

use super::tools::{ClipboardAction, DesktopToolCall};

const UIA_TARGET_LOOKUP_LIMIT: usize = 150;
const APPROX_COORD_SCALE: f64 = 1000.0;
const MAX_SHELL_OUTPUT_CHARS: usize = 4000;

/// Output of a synchronous system tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Platform-independent abstraction over app launching and shell commands.
pub trait SystemToolRunner: Send + Sync {
    fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<(), WindowsError>;
    fn run_shell(&self, command: &str, cwd: Option<&str>) -> Result<ShellOutput, WindowsError>;
}

/// Async yes/no confirmation handler used for high-risk operations.
pub trait ConfirmationHandler: Send + Sync {
    fn confirm<'a>(&'a self, tool_name: &'a str, summary: &'a str) -> BoxFuture<'a, bool>;
}

/// Result of executing one `DesktopToolCall`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExecutionOutcome {
    pub success: bool,
    pub output: Value,
    pub elapsed_ms: u64,
    pub localization_source: Option<LocalizationSource>,
    pub uia_elapsed_ms: Option<u64>,
    pub uia_visited_nodes: Option<usize>,
    pub uia_truncated: bool,
    pub uia_timed_out: bool,
    pub error_code: Option<String>,
}

#[derive(Default)]
struct ToolTrace {
    localization_source: Option<LocalizationSource>,
    uia_elapsed_ms: Option<u64>,
    uia_visited_nodes: Option<usize>,
    uia_truncated: bool,
    uia_timed_out: bool,
    error_code: Option<String>,
}

/// Executes `DesktopToolCall` values through injected trait implementations.
pub struct DesktopToolExecutor {
    input: Arc<Mutex<Box<dyn InputController + Send>>>,
    uia: Arc<dyn UiaProvider + Send + Sync>,
    clipboard: Arc<dyn ClipboardProvider + Send + Sync>,
    system: Arc<dyn SystemToolRunner + Send + Sync>,
    monitor: MonitorRect,
    dry_run: bool,
}

impl DesktopToolExecutor {
    pub fn new(
        input: Box<dyn InputController + Send>,
        uia: Arc<dyn UiaProvider + Send + Sync>,
        clipboard: Arc<dyn ClipboardProvider + Send + Sync>,
        system: Arc<dyn SystemToolRunner + Send + Sync>,
        monitor: MonitorRect,
        dry_run: bool,
    ) -> Self {
        Self {
            input: Arc::new(Mutex::new(input)),
            uia,
            clipboard,
            system,
            monitor,
            dry_run,
        }
    }

    /// Execute one tool call, returning structured JSON for the model.
    pub async fn execute(
        &self,
        action_id: ActionId,
        call: &DesktopToolCall,
    ) -> ToolExecutionOutcome {
        let started = Instant::now();
        let mut trace = ToolTrace::default();
        let result = self.execute_inner(call, &mut trace).await;
        let (success, output) = match result {
            Ok(value) => (true, value),
            Err((mut code, message)) => {
                if call.tool_name() == "system_shell" && message.contains("timed out") {
                    code = "shell_timeout".to_owned();
                }
                trace.error_code = Some(code.clone());
                (
                    false,
                    json!({
                        "ok": false,
                        "code": code,
                        "message": message,
                    }),
                )
            }
        };
        let elapsed_ms = elapsed_ms(started);
        tracing::info!(
            action_id = %action_id,
            tool = call.tool_name(),
            success,
            elapsed_ms,
            "desktop tool execution finished"
        );
        ToolExecutionOutcome {
            success,
            output,
            elapsed_ms,
            localization_source: trace.localization_source,
            uia_elapsed_ms: trace.uia_elapsed_ms,
            uia_visited_nodes: trace.uia_visited_nodes,
            uia_truncated: trace.uia_truncated,
            uia_timed_out: trace.uia_timed_out,
            error_code: trace.error_code,
        }
    }

    async fn execute_inner(
        &self,
        call: &DesktopToolCall,
        trace: &mut ToolTrace,
    ) -> Result<Value, (String, String)> {
        if self.dry_run && is_write_like(call) {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "tool": call.tool_name(),
            }));
        }

        match call {
            DesktopToolCall::DesktopInspectUi { limit } => {
                let snapshot = self
                    .inspect_ui(*limit)
                    .await
                    .map_err(|error| map_windows_error("UIA snapshot failed", error))?;
                trace.uia_elapsed_ms = Some(elapsed_f64_ms(snapshot.elapsed_ms));
                trace.uia_visited_nodes = Some(snapshot.visited_nodes);
                trace.uia_truncated = snapshot.truncated;
                trace.uia_timed_out = snapshot.timed_out;
                let controls: Vec<Value> = snapshot.controls.iter().map(control_to_json).collect();
                Ok(json!({
                    "ok": true,
                    "controls": controls,
                    "elapsed_ms": snapshot.elapsed_ms,
                    "visited_nodes": snapshot.visited_nodes,
                    "truncated": snapshot.truncated,
                    "timed_out": snapshot.timed_out,
                }))
            }
            DesktopToolCall::DesktopClick {
                target,
                button,
                approx_xy,
            } => {
                let point = self
                    .resolve_point(target.as_deref(), *approx_xy, trace)
                    .await?;
                let button = *button;
                self.run_input(move |input| input.click(point, button))
                    .await
                    .map_err(|error| map_windows_error("desktop_click failed", error))?;
                Ok(json!({
                    "ok": true,
                    "x": point.x,
                    "y": point.y,
                    "button": button_name(button),
                }))
            }
            DesktopToolCall::DesktopType {
                text,
                target,
                press_enter,
                clear_first,
            } => {
                let point = if target.is_some() {
                    Some(self.resolve_point(target.as_deref(), None, trace).await?)
                } else {
                    None
                };
                let text_owned = text.clone();
                let press_enter = *press_enter;
                let clear_first = *clear_first;
                self.run_input(move |input| {
                    if let Some(point) = point {
                        input.click(point, MouseButton::Left)?;
                    }
                    if clear_first {
                        input.hotkey(&[VirtualKey::Ctrl, VirtualKey::Letter('A')])?;
                        input.hotkey(&[VirtualKey::Backspace])?;
                    }
                    input.type_text(&text_owned)?;
                    if press_enter {
                        input.hotkey(&[VirtualKey::Enter])?;
                    }
                    Ok(())
                })
                .await
                .map_err(|error| map_windows_error("desktop_type failed", error))?;
                Ok(json!({
                    "ok": true,
                    "typed_chars": text.chars().count(),
                    "focused_target": target.is_some(),
                }))
            }
            DesktopToolCall::DesktopHotkey { keys } => {
                let keys_owned = keys.clone();
                let stored_keys = keys.clone();
                self.run_input(move |input| input.hotkey(&keys_owned))
                    .await
                    .map_err(|error| map_windows_error("desktop_hotkey failed", error))?;
                Ok(json!({
                    "ok": true,
                    "key_count": stored_keys.len(),
                }))
            }
            DesktopToolCall::DesktopScroll {
                direction,
                amount,
                target,
            } => {
                let point = if target.is_some() {
                    Some(self.resolve_point(target.as_deref(), None, trace).await?)
                } else {
                    None
                };
                let direction = *direction;
                let amount = *amount;
                self.run_input(move |input| input.scroll(direction, amount, point))
                    .await
                    .map_err(|error| map_windows_error("desktop_scroll failed", error))?;
                Ok(json!({
                    "ok": true,
                    "amount": amount,
                }))
            }
            DesktopToolCall::SystemOpenApp { name_or_path, args } => {
                let system = Arc::clone(&self.system);
                let target = name_or_path.clone();
                let args_owned = args.clone();
                let result =
                    tokio::task::spawn_blocking(move || system.open_app(&target, &args_owned))
                        .await
                        .map_err(|error| {
                            (
                                "blocking_task_failed".to_owned(),
                                format!("blocking open_app task failed: {error}"),
                            )
                        })?;
                result.map_err(|error| map_windows_error("system_open_app failed", error))?;
                Ok(json!({
                    "ok": true,
                    "opened": name_or_path,
                }))
            }
            DesktopToolCall::SystemClipboard { action, text } => match action {
                ClipboardAction::Read => {
                    let clipboard = Arc::clone(&self.clipboard);
                    let result = tokio::task::spawn_blocking(move || clipboard.read_text())
                        .await
                        .map_err(|error| {
                            (
                                "blocking_task_failed".to_owned(),
                                format!("blocking clipboard read failed: {error}"),
                            )
                        })?;
                    let value = result.map_err(|error| {
                        map_windows_error("system_clipboard read failed", error)
                    })?;
                    Ok(json!({
                        "ok": true,
                        "text": value,
                    }))
                }
                ClipboardAction::Write => {
                    let text_value = text.clone().ok_or_else(|| {
                        (
                            "invalid_arguments".to_owned(),
                            "system_clipboard write requires text".to_owned(),
                        )
                    })?;
                    let byte_len = text_value.len();
                    let clipboard = Arc::clone(&self.clipboard);
                    let result =
                        tokio::task::spawn_blocking(move || clipboard.write_text(&text_value))
                            .await
                            .map_err(|error| {
                                (
                                    "blocking_task_failed".to_owned(),
                                    format!("blocking clipboard write failed: {error}"),
                                )
                            })?;
                    result.map_err(|error| {
                        map_windows_error("system_clipboard write failed", error)
                    })?;
                    Ok(json!({
                        "ok": true,
                        "bytes": byte_len,
                    }))
                }
            },
            DesktopToolCall::SystemShell { command, cwd } => {
                let system = Arc::clone(&self.system);
                let command_owned = command.clone();
                let cwd_owned = cwd.clone();
                let result = tokio::task::spawn_blocking(move || {
                    system.run_shell(&command_owned, cwd_owned.as_deref())
                })
                .await
                .map_err(|error| {
                    (
                        "blocking_task_failed".to_owned(),
                        format!("blocking shell task failed: {error}"),
                    )
                })?;
                let shell =
                    result.map_err(|error| map_windows_error("system_shell failed", error))?;
                Ok(json!({
                    "ok": true,
                    "exit_code": shell.exit_code,
                    "stdout": truncate_output(&shell.stdout),
                    "stderr": truncate_output(&shell.stderr),
                }))
            }
        }
    }

    async fn inspect_ui(
        &self,
        limit: usize,
    ) -> Result<dive_windows::UiaTreeSnapshot, WindowsError> {
        let uia = Arc::clone(&self.uia);
        tokio::task::spawn_blocking(move || uia.foreground_tree(limit))
            .await
            .map_err(|error| WindowsError::Platform(format!("blocking UIA task failed: {error}")))?
    }

    async fn run_input<F>(&self, action: F) -> Result<(), WindowsError>
    where
        F: FnOnce(&mut dyn InputController) -> Result<(), WindowsError> + Send + 'static,
    {
        let input = Arc::clone(&self.input);
        tokio::task::spawn_blocking(move || {
            let mut guard = input.lock().map_err(|_| {
                WindowsError::Platform("input controller lock was poisoned".to_owned())
            })?;
            action(guard.as_mut())
        })
        .await
        .map_err(|error| WindowsError::Platform(format!("blocking input task failed: {error}")))?
    }

    fn approx_to_point(&self, point: NormalizedPoint) -> Result<PhysicalPoint, (String, String)> {
        let physical = normalized_to_physical(point, self.monitor, APPROX_COORD_SCALE)
            .map_err(|error| map_windows_error("invalid approx_xy", error))?;
        clamp_point_to_monitor(physical, self.monitor)
            .map_err(|error| map_windows_error("approx_xy clamp failed", error))
    }

    async fn resolve_point(
        &self,
        target: Option<&str>,
        approx_xy: Option<NormalizedPoint>,
        trace: &mut ToolTrace,
    ) -> Result<PhysicalPoint, (String, String)> {
        if let Some(target_text) = target.map(str::trim).filter(|value| !value.is_empty()) {
            match self.inspect_ui(UIA_TARGET_LOOKUP_LIMIT).await {
                Ok(snapshot) => {
                    trace.uia_elapsed_ms = Some(elapsed_f64_ms(snapshot.elapsed_ms));
                    trace.uia_visited_nodes = Some(snapshot.visited_nodes);
                    trace.uia_truncated = snapshot.truncated;
                    trace.uia_timed_out = snapshot.timed_out;
                    if let Some(point) =
                        find_matching_control_point(&snapshot.controls, target_text, self.monitor)
                    {
                        let exact = snapshot.controls.iter().any(|control| {
                            control.name.eq_ignore_ascii_case(target_text)
                                || control.automation_id.eq_ignore_ascii_case(target_text)
                        });
                        trace.localization_source = Some(if exact {
                            LocalizationSource::UiaExact
                        } else {
                            LocalizationSource::UiaContains
                        });
                        return Ok(point);
                    }
                }
                Err(WindowsError::ElevationRequired) => {
                    return Err((
                        "elevation_required".to_owned(),
                        "target window runs at a higher integrity level (UIPI); cannot interact"
                            .to_owned(),
                    ));
                }
                Err(_) => {}
            }
            if let Some(point) = approx_xy {
                trace.localization_source = Some(LocalizationSource::ApproxXyFallback);
                return self.approx_to_point(point);
            }
            trace.localization_source = Some(LocalizationSource::TargetNotFound);
            return Err((
                "target_not_found".to_owned(),
                format!(
                    "target `{target_text}` was not found in the foreground UI tree; call desktop_inspect_ui first or provide approx_xy"
                ),
            ));
        }
        if let Some(point) = approx_xy {
            trace.localization_source = Some(LocalizationSource::ApproxXyFallback);
            return self.approx_to_point(point);
        }
        Err((
            "target_required".to_owned(),
            "this action requires a semantic `target` or `approx_xy`".to_owned(),
        ))
    }
}

fn is_write_like(call: &DesktopToolCall) -> bool {
    match call {
        DesktopToolCall::DesktopClick { .. }
        | DesktopToolCall::DesktopType { .. }
        | DesktopToolCall::DesktopHotkey { .. }
        | DesktopToolCall::DesktopScroll { .. }
        | DesktopToolCall::SystemOpenApp { .. }
        | DesktopToolCall::SystemShell { .. } => true,
        DesktopToolCall::SystemClipboard { action, .. } => *action == ClipboardAction::Write,
        DesktopToolCall::DesktopInspectUi { .. } => false,
    }
}

fn button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
        MouseButton::DoubleLeft => "double",
    }
}

fn control_to_json(control: &UiaControlSnapshot) -> Value {
    json!({
        "name": control.name,
        "automation_id": control.automation_id,
        "control_type": control.control_type,
        "bounds": {
            "origin_x": control.bounds.origin_x,
            "origin_y": control.bounds.origin_y,
            "width": control.bounds.width,
            "height": control.bounds.height,
        },
        "is_enabled": control.is_enabled,
        "is_offscreen": control.is_offscreen,
    })
}

fn elapsed_f64_ms(value: f64) -> u64 {
    u64::try_from(value.max(0.0).round() as u128).unwrap_or(u64::MAX)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn truncate_output(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(MAX_SHELL_OUTPUT_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}\n...[truncated]")
    } else {
        head
    }
}

fn map_windows_error(context: &str, error: WindowsError) -> (String, String) {
    match error {
        WindowsError::ElevationRequired => (
            "elevation_required".to_owned(),
            "target window runs at a higher integrity level (UIPI); cannot send input or read it"
                .to_owned(),
        ),
        WindowsError::InvalidMonitorBounds(message)
        | WindowsError::InvalidNormalizedCoordinate(message) => {
            ("invalid_coordinates".to_owned(), message)
        }
        other => ("platform_error".to_owned(), format!("{context}: {other}")),
    }
}

fn control_center(control: &UiaControlSnapshot) -> Option<PhysicalPoint> {
    let center_x = i64::from(control.bounds.origin_x) + i64::from(control.bounds.width / 2);
    let center_y = i64::from(control.bounds.origin_y) + i64::from(control.bounds.height / 2);
    Some(PhysicalPoint {
        x: i32::try_from(center_x).ok()?,
        y: i32::try_from(center_y).ok()?,
    })
}

/// Select the best matching control and return its clamped physical center.
///
/// Matching is case-insensitive on `name` and `automation_id`: exact match
/// beats substring match, and enabled controls are preferred over disabled
/// ones.
pub fn find_matching_control_point(
    controls: &[UiaControlSnapshot],
    target: &str,
    monitor: MonitorRect,
) -> Option<PhysicalPoint> {
    let needle = target.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let mut best: Option<((u8, u8), PhysicalPoint)> = None;
    for control in controls {
        if control.is_offscreen {
            continue;
        }
        let name = control.name.trim().to_ascii_lowercase();
        let automation_id = control.automation_id.trim().to_ascii_lowercase();
        let rank = if name == needle || automation_id == needle {
            0u8
        } else if name.contains(&needle) || automation_id.contains(&needle) {
            1u8
        } else {
            continue;
        };
        let enabled_rank = if control.is_enabled { 0u8 } else { 1u8 };
        let Some(center) = control_center(control) else {
            continue;
        };
        let Ok(point) = clamp_point_to_monitor(center, monitor) else {
            continue;
        };
        let key = (enabled_rank, rank);
        if best
            .as_ref()
            .map(|(best_key, _)| key < *best_key)
            .unwrap_or(true)
        {
            best = Some((key, point));
        }
    }
    best.map(|(_, point)| point)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_windows::{ScrollDirection, UiaTreeSnapshot};

    struct EmptyInput;
    impl InputController for EmptyInput {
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

    struct EmptyUia;
    impl UiaProvider for EmptyUia {
        fn foreground_tree(&self, _limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
            Ok(UiaTreeSnapshot {
                controls: Vec::new(),
                elapsed_ms: 0.1,
                visited_nodes: 0,
                truncated: false,
                timed_out: false,
            })
        }
    }

    struct NoopClipboard;
    impl ClipboardProvider for NoopClipboard {
        fn read_text(&self) -> Result<Option<String>, WindowsError> {
            Ok(None)
        }
        fn write_text(&self, _text: &str) -> Result<(), WindowsError> {
            Ok(())
        }
    }

    struct NoopSystem;
    impl SystemToolRunner for NoopSystem {
        fn open_app(&self, _name_or_path: &str, _args: &[String]) -> Result<(), WindowsError> {
            Ok(())
        }
        fn run_shell(
            &self,
            _command: &str,
            _cwd: Option<&str>,
        ) -> Result<ShellOutput, WindowsError> {
            Ok(ShellOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn monitor() -> MonitorRect {
        MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }
    }

    fn executor(dry_run: bool) -> DesktopToolExecutor {
        DesktopToolExecutor::new(
            Box::new(EmptyInput),
            Arc::new(EmptyUia),
            Arc::new(NoopClipboard),
            Arc::new(NoopSystem),
            monitor(),
            dry_run,
        )
    }

    fn control(
        name: &str,
        automation_id: &str,
        enabled: bool,
        x: i32,
        y: i32,
    ) -> UiaControlSnapshot {
        UiaControlSnapshot {
            name: name.to_owned(),
            automation_id: automation_id.to_owned(),
            control_type: "Button".to_owned(),
            bounds: MonitorRect {
                origin_x: x,
                origin_y: y,
                width: 80,
                height: 30,
            },
            is_enabled: enabled,
            is_offscreen: false,
        }
    }

    #[test]
    fn matching_prefers_enabled_exact_then_substring_and_clamps() {
        let controls = vec![
            control("保存", "", false, 500, 500),
            control("保存草稿", "", true, 100, 100),
            control("Save As", "", true, 300, 300),
            control("保存", "", true, 1900, 1070),
        ];
        let point = find_matching_control_point(&controls, "保存", monitor())
            .expect("enabled exact match should win");
        // (1900 + 40, 1070 + 15) clamped to (1919, 1079)
        assert_eq!(point, PhysicalPoint { x: 1919, y: 1079 });

        let draft_point = find_matching_control_point(&controls, "保存", monitor());
        assert!(draft_point.is_some());
        let substring = find_matching_control_point(&controls, "save", monitor())
            .expect("case-insensitive substring match");
        assert_eq!(substring, PhysicalPoint { x: 340, y: 315 });
        assert!(find_matching_control_point(&controls, "missing", monitor()).is_none());
    }

    #[tokio::test]
    async fn dry_run_skips_write_tools_but_reads_still_work() {
        let executor = executor(true);
        let outcome = executor
            .execute(
                ActionId(1),
                &DesktopToolCall::DesktopClick {
                    target: Some("保存".to_owned()),
                    button: MouseButton::Left,
                    approx_xy: None,
                },
            )
            .await;
        assert!(outcome.success);
        assert_eq!(outcome.output["dry_run"], true);

        let inspect = executor
            .execute(
                ActionId(2),
                &DesktopToolCall::DesktopInspectUi { limit: 10 },
            )
            .await;
        assert!(inspect.success);
        assert_eq!(inspect.output["controls"], json!([]));
    }

    #[tokio::test]
    async fn missing_target_without_coordinates_returns_structured_error() {
        let executor = executor(false);
        let outcome = executor
            .execute(
                ActionId(3),
                &DesktopToolCall::DesktopClick {
                    target: Some("不存在".to_owned()),
                    button: MouseButton::Left,
                    approx_xy: None,
                },
            )
            .await;
        assert!(!outcome.success);
        assert_eq!(outcome.output["ok"], false);
        assert_eq!(outcome.output["code"], "target_not_found");
    }
}
