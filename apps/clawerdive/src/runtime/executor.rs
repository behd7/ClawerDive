//! Platform-independent desktop primitive executor.
//!
//! All synchronous OS-facing calls (input, UIA, clipboard, system tools) are
//! executed through `tokio::task::spawn_blocking`; this module itself contains
//! no Win32 calls and is exercised with mocks in unit tests.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dive_core::metrics::LocalizationSource;
use dive_core::ActionId;
use dive_providers::BoxFuture;
use dive_windows::coords::normalized_to_physical;
use dive_windows::{
    clamp_point_to_monitor, match_uia_control, ClipboardProvider, InputController, MonitorRect,
    MouseButton, NormalizedPoint, OverlayColor, OverlayCommand, OverlayController, PhysicalPoint,
    PptBridge, PptEditReport, PptEditRequest, PptSlideSnapshot, UiaControlSnapshot,
    UiaInspectResult, UiaMatchKind, UiaProvider, UiaQueryOptions, UnsupportedPptBridge, VirtualKey,
    WindowInfo, WindowManager, WindowsError, DEFAULT_UIA_CONFIDENCE_THRESHOLD,
};
use serde_json::{json, Value};

use super::tools::{ClipboardAction, DesktopToolCall, WindowFocusAction};

const UIA_TARGET_LOOKUP_LIMIT: usize = 150;
const APPROX_COORD_SCALE: f64 = 1000.0;
const MAX_SHELL_OUTPUT_CHARS: usize = 4000;
/// Duration of one click ripple shown by the overlay.
const CLICK_RIPPLE_DURATION_MS: u64 = 700;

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

/// UIA lookup timing/truncation trace attached to localization results.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiaLocalizationTrace {
    pub elapsed_ms: Option<u64>,
    pub visited_nodes: Option<usize>,
    pub truncated: bool,
    pub timed_out: bool,
}

impl UiaLocalizationTrace {
    fn from_snapshot(snapshot: &dive_windows::UiaTreeSnapshot) -> Self {
        Self {
            elapsed_ms: Some(elapsed_f64_ms(snapshot.elapsed_ms)),
            visited_nodes: Some(snapshot.visited_nodes),
            truncated: snapshot.truncated,
            timed_out: snapshot.timed_out,
        }
    }
}

/// A resolved physical target point and how it was located.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTarget {
    pub point: PhysicalPoint,
    pub source: LocalizationSource,
    pub uia_trace: Option<UiaLocalizationTrace>,
}

/// Result of the L1 UIA localization pass.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalizationAttempt {
    Resolved(ResolvedTarget),
    NeedsGrounding(UiaLocalizationTrace),
    Failed {
        code: String,
        message: String,
        uia_trace: Option<UiaLocalizationTrace>,
    },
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

struct UnsupportedWindowManager;

impl WindowManager for UnsupportedWindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowsError> {
        Err(WindowsError::Unsupported(
            "window manager is not configured".to_owned(),
        ))
    }

    fn focus_window(&self, _hwnd: isize) -> Result<WindowInfo, WindowsError> {
        Err(WindowsError::Unsupported(
            "window manager is not configured".to_owned(),
        ))
    }

    fn focus_by_query(&self, _query: &str) -> Result<WindowInfo, WindowsError> {
        Err(WindowsError::Unsupported(
            "window manager is not configured".to_owned(),
        ))
    }
}

/// Executes `DesktopToolCall` values through injected trait implementations.
pub struct DesktopToolExecutor {
    input: Arc<Mutex<Box<dyn InputController + Send>>>,
    uia: Arc<dyn UiaProvider + Send + Sync>,
    clipboard: Arc<dyn ClipboardProvider + Send + Sync>,
    system: Arc<dyn SystemToolRunner + Send + Sync>,
    window_manager: Arc<dyn WindowManager>,
    overlay: Option<Arc<dyn OverlayController>>,
    ppt: Arc<dyn PptBridge>,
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
            window_manager: Arc::new(UnsupportedWindowManager),
            overlay: None,
            ppt: Arc::new(UnsupportedPptBridge),
            monitor,
            dry_run,
        }
    }

    /// Inject a platform-neutral native window manager.
    pub fn with_window_manager(mut self, window_manager: Arc<dyn WindowManager>) -> Self {
        self.window_manager = window_manager;
        self
    }

    /// Inject an optional Direct2D overlay controller for click ripples.
    pub fn with_overlay(mut self, overlay: Arc<dyn OverlayController>) -> Self {
        self.overlay = Some(overlay);
        self
    }

    /// Inject the live PowerPoint COM bridge (`Win32PptBridge` on Windows).
    pub fn with_ppt_bridge(mut self, ppt: Arc<dyn PptBridge>) -> Self {
        self.ppt = ppt;
        self
    }

    /// Send a non-blocking click ripple to the overlay; failures are logged at
    /// debug level and must never interrupt the desktop action.
    fn emit_click_ripple(&self, point: PhysicalPoint) {
        let Some(overlay) = &self.overlay else {
            return;
        };
        let command = OverlayCommand::ShowClickRipple {
            point,
            duration_ms: CLICK_RIPPLE_DURATION_MS,
            color: OverlayColor::CLICK_RIPPLE_CYAN,
        };
        if let Err(error) = overlay.send(command) {
            tracing::debug!(%error, "overlay click ripple command failed");
        }
    }

    /// Physical monitor rectangle used for coordinate conversion.
    pub fn monitor(&self) -> MonitorRect {
        self.monitor
    }

    /// Whether the executor is running in dry-run mode.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Build a structured failed outcome when localization failed before
    /// tool execution (for example UIPI elevation).
    pub async fn execute_localization_failure(
        &self,
        action_id: ActionId,
        call: &DesktopToolCall,
        code: &str,
        message: &str,
        uia_trace: Option<UiaLocalizationTrace>,
    ) -> ToolExecutionOutcome {
        let started = Instant::now();
        tracing::info!(
            action_id = %action_id,
            tool = call.tool_name(),
            code,
            "desktop tool localization failed"
        );
        let localization_source = if code == "target_not_found" {
            Some(LocalizationSource::TargetNotFound)
        } else {
            None
        };
        let (uia_elapsed_ms, uia_visited_nodes, uia_truncated, uia_timed_out) = match uia_trace {
            Some(trace) => (
                trace.elapsed_ms,
                trace.visited_nodes,
                trace.truncated,
                trace.timed_out,
            ),
            None => (None, None, false, false),
        };
        ToolExecutionOutcome {
            success: false,
            output: json!({
                "ok": false,
                "code": code,
                "message": message,
            }),
            elapsed_ms: elapsed_ms(started),
            localization_source,
            uia_elapsed_ms,
            uia_visited_nodes,
            uia_truncated,
            uia_timed_out,
            error_code: Some(code.to_owned()),
        }
    }

    /// Query the current foreground window title/process name without
    /// blocking the Tokio worker thread.
    pub async fn foreground_window_context(&self) -> Option<(String, String)> {
        self.foreground_window_info()
            .await
            .map(|window| (window.title, window.process_name))
    }

    /// Query the current foreground native window metadata without blocking
    /// the Tokio worker thread.
    pub async fn foreground_window_info(&self) -> Option<WindowInfo> {
        let manager = Arc::clone(&self.window_manager);
        let joined = tokio::task::spawn_blocking(move || manager.foreground_window()).await;
        joined.ok()?.ok()?
    }

    /// Deep UIA inspection with options (popups/region/query/focused).
    pub async fn inspect_ui_with_options(
        &self,
        options: UiaQueryOptions,
    ) -> Result<UiaInspectResult, WindowsError> {
        let uia = Arc::clone(&self.uia);
        tokio::task::spawn_blocking(move || uia.inspect_with_options(&options))
            .await
            .map_err(|error| {
                WindowsError::Platform(format!("blocking deep UIA task failed: {error}"))
            })?
    }

    /// Read-only live PowerPoint slide inspection off the Tokio worker thread.
    pub async fn inspect_ppt_slide(
        &self,
        slide_index: Option<u32>,
    ) -> Result<PptSlideSnapshot, WindowsError> {
        let ppt = Arc::clone(&self.ppt);
        tokio::task::spawn_blocking(move || ppt.inspect_slide(slide_index))
            .await
            .map_err(|error| {
                WindowsError::Platform(format!("blocking PowerPoint inspect task failed: {error}"))
            })?
    }

    /// Live PowerPoint slide edit off the Tokio worker thread.
    pub async fn edit_ppt_slide(
        &self,
        request: PptEditRequest,
    ) -> Result<PptEditReport, WindowsError> {
        let ppt = Arc::clone(&self.ppt);
        tokio::task::spawn_blocking(move || ppt.edit_slide(&request))
            .await
            .map_err(|error| {
                WindowsError::Platform(format!("blocking PowerPoint edit task failed: {error}"))
            })?
    }

    /// Run the L1 UIA pass for a semantic target: local approx-region first,
    /// then a global keyword-filtered deep query, then fall back to grounding.
    pub async fn localize_with_uia(
        &self,
        target: &str,
        approx_xy: Option<NormalizedPoint>,
    ) -> LocalizationAttempt {
        let target_text = target.trim();
        if target_text.is_empty() {
            return LocalizationAttempt::NeedsGrounding(UiaLocalizationTrace::default());
        }
        let mut last_trace: Option<UiaLocalizationTrace> = None;
        let mut local_elapsed: Option<Duration> = None;
        if let Some(approx) = approx_xy {
            if let Ok(point) = self.approx_to_point(approx) {
                if let Some(region) = local_uia_region_around(point, self.monitor) {
                    let local_started = Instant::now();
                    let options = UiaQueryOptions {
                        limit: UIA_TARGET_LOOKUP_LIMIT,
                        region: Some(region),
                        query: None,
                        include_same_process_popups: true,
                        include_focused: false,
                    };
                    match self.inspect_ui_with_options(options).await {
                        Ok(result) => {
                            let trace = UiaLocalizationTrace::from_snapshot(&result.tree);
                            if let Some(resolved) = match_tree_for_target(
                                &result.tree.controls,
                                target_text,
                                approx_xy,
                                self.monitor,
                                &trace,
                            ) {
                                return LocalizationAttempt::Resolved(resolved);
                            }
                            last_trace = Some(trace);
                        }
                        Err(WindowsError::ElevationRequired) => {
                            return LocalizationAttempt::Failed {
                                code: "elevation_required".to_owned(),
                                message:
                                    "target window runs at a higher integrity level (UIPI); cannot interact"
                                        .to_owned(),
                                uia_trace: None,
                            };
                        }
                        Err(_) => {}
                    }
                    local_elapsed = Some(local_started.elapsed());
                }
            }
        }
        if local_elapsed.is_some_and(|elapsed| elapsed >= Duration::from_millis(220)) {
            return LocalizationAttempt::NeedsGrounding(last_trace.unwrap_or_default());
        }
        let options = UiaQueryOptions {
            limit: UIA_TARGET_LOOKUP_LIMIT,
            region: None,
            query: Some(target_text.to_owned()),
            include_same_process_popups: true,
            include_focused: false,
        };
        match self.inspect_ui_with_options(options).await {
            Ok(result) => {
                let trace = UiaLocalizationTrace::from_snapshot(&result.tree);
                if let Some(resolved) = match_tree_for_target(
                    &result.tree.controls,
                    target_text,
                    approx_xy,
                    self.monitor,
                    &trace,
                ) {
                    return LocalizationAttempt::Resolved(resolved);
                }
                LocalizationAttempt::NeedsGrounding(last_trace.unwrap_or(trace))
            }
            Err(WindowsError::ElevationRequired) => LocalizationAttempt::Failed {
                code: "elevation_required".to_owned(),
                message: "target window runs at a higher integrity level (UIPI); cannot interact"
                    .to_owned(),
                uia_trace: None,
            },
            Err(_) => LocalizationAttempt::NeedsGrounding(last_trace.unwrap_or_default()),
        }
    }

    /// Convert normalized approximate coordinates into a clamped monitor point.
    pub fn resolve_approx_point(
        &self,
        point: NormalizedPoint,
    ) -> Result<PhysicalPoint, (String, String)> {
        self.approx_to_point(point)
    }

    /// Map direct screenshot pixel coordinates `[x, y]` into physical desktop
    /// pixels on the configured monitor. Missing image dimensions fall back to
    /// monitor dimensions.
    pub fn resolve_image_point(
        &self,
        point: NormalizedPoint,
        image_dims: (u32, u32),
    ) -> Result<PhysicalPoint, (String, String)> {
        let img_w = if image_dims.0 == 0 {
            self.monitor.width
        } else {
            image_dims.0
        };
        let img_h = if image_dims.1 == 0 {
            self.monitor.height
        } else {
            image_dims.1
        };
        if img_w == 0 || img_h == 0 || self.monitor.width == 0 || self.monitor.height == 0 {
            return Err((
                "invalid_coordinates".to_owned(),
                "image or monitor dimensions must be non-zero".to_owned(),
            ));
        }
        let x = point.x.clamp(0.0, f64::from(img_w));
        let y = point.y.clamp(0.0, f64::from(img_h));
        let mapped_x = f64::from(self.monitor.origin_x)
            + (x * f64::from(self.monitor.width) / f64::from(img_w)).round();
        let mapped_y = f64::from(self.monitor.origin_y)
            + (y * f64::from(self.monitor.height) / f64::from(img_h)).round();
        let raw = PhysicalPoint {
            x: mapped_x
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
            y: mapped_y
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
        };
        clamp_point_to_monitor(raw, self.monitor)
            .map_err(|error| map_windows_error("image_xy clamp failed", error))
    }

    /// Execute one tool call, returning structured JSON for the model.
    #[cfg(test)]
    pub async fn execute(
        &self,
        action_id: ActionId,
        call: &DesktopToolCall,
    ) -> ToolExecutionOutcome {
        self.execute_configured(action_id, call, None, true).await
    }

    /// Execute a tool call using a target already resolved by the L1/L2
    /// localization pipeline (no repeat UIA lookup).
    pub async fn execute_resolved(
        &self,
        action_id: ActionId,
        call: &DesktopToolCall,
        resolved_target: Option<ResolvedTarget>,
    ) -> ToolExecutionOutcome {
        self.execute_configured(action_id, call, resolved_target, false)
            .await
    }

    async fn execute_configured(
        &self,
        action_id: ActionId,
        call: &DesktopToolCall,
        resolved_target: Option<ResolvedTarget>,
        allow_internal_localization: bool,
    ) -> ToolExecutionOutcome {
        let started = Instant::now();
        let mut trace = ToolTrace::default();
        let result = self
            .execute_inner(
                call,
                &mut trace,
                resolved_target.as_ref(),
                allow_internal_localization,
            )
            .await;
        let (success, output) = match result {
            Ok(value) => {
                let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(true);
                if !ok {
                    if let Some(code) = value.get("code").and_then(Value::as_str) {
                        trace.error_code = Some(code.to_owned());
                    }
                }
                (ok, value)
            }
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
        resolved_target: Option<&ResolvedTarget>,
        allow_internal_localization: bool,
    ) -> Result<Value, (String, String)> {
        if self.dry_run && is_write_like(call) {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "tool": call.tool_name(),
            }));
        }

        match call {
            DesktopToolCall::DesktopInspectUi { limit, .. } => {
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
                image_xy,
            } => {
                let point = self
                    .resolve_call_point(
                        target.as_deref(),
                        *approx_xy,
                        *image_xy,
                        trace,
                        resolved_target,
                        allow_internal_localization,
                    )
                    .await?;
                let button = *button;
                self.emit_click_ripple(point);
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
                    Some(
                        self.resolve_call_point(
                            target.as_deref(),
                            None,
                            None,
                            trace,
                            resolved_target,
                            allow_internal_localization,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                if let Some(point) = point {
                    self.emit_click_ripple(point);
                }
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
                image_xy,
            } => {
                let point = if target.is_some() || image_xy.is_some() {
                    Some(
                        self.resolve_call_point(
                            target.as_deref(),
                            None,
                            *image_xy,
                            trace,
                            resolved_target,
                            allow_internal_localization,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                let direction = *direction;
                let amount = *amount;
                if let Some(point) = point {
                    self.emit_click_ripple(point);
                }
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
            DesktopToolCall::DesktopFocusWindow {
                action,
                query,
                hwnd,
            } => {
                let manager = Arc::clone(&self.window_manager);
                let action = *action;
                let query = query.clone();
                let hwnd = *hwnd;
                let result = tokio::task::spawn_blocking(move || -> Result<Value, WindowsError> {
                    match action {
                        WindowFocusAction::List => manager.list_windows().map(|windows| {
                            let items: Vec<Value> =
                                windows.iter().take(30).map(window_info_to_json).collect();
                            json!({"ok": true, "windows": items})
                        }),
                        WindowFocusAction::Focus => {
                            let focus_result = if let Some(handle) = hwnd {
                                manager.focus_window(handle)
                            } else {
                                manager.focus_by_query(query.as_deref().unwrap_or(""))
                            };
                            match focus_result {
                                Ok(window) => {
                                    Ok(json!({"ok": true, "window": window_info_to_json(&window)}))
                                }
                                Err(error) => {
                                    let query_miss = hwnd.is_none()
                                        && query
                                            .as_deref()
                                            .is_some_and(|value| !value.trim().is_empty())
                                        && matches!(error, WindowsError::InvalidInput(_));
                                    if query_miss {
                                        let open_windows = summarize_open_windows(manager.as_ref());
                                        Ok(json!({
                                            "ok": false,
                                            "code": "window_not_found",
                                            "message": format!(
                                                "no matching window found for `{}`",
                                                query.as_deref().unwrap_or("")
                                            ),
                                            "open_windows": open_windows,
                                            "hint": "未找到匹配窗口，说明该应用大概率尚未启动；请直接调用 system_open_app 打开，无需再调用 desktop_focus_window(list)。",
                                        }))
                                    } else {
                                        Err(error)
                                    }
                                }
                            }
                        }
                    }
                })
                .await
                .map_err(|error| {
                    (
                        "blocking_task_failed".to_owned(),
                        format!("blocking window task failed: {error}"),
                    )
                })?;
                result.map_err(|error| map_windows_error("desktop_focus_window failed", error))
            }
            DesktopToolCall::DiscoverMcpTools { .. } => Err((
                "unsupported".to_owned(),
                "discover_mcp_tools is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::DesktopReadScreenText { .. } => Err((
                "unsupported".to_owned(),
                "desktop_read_screen_text is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::DesktopBatch { .. } => Err((
                "unsupported".to_owned(),
                "desktop_batch is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::TaskUpdatePlan { .. } => Err((
                "unsupported".to_owned(),
                "task_update_plan is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::DesktopZoomRegion { .. } => Err((
                "unsupported".to_owned(),
                "desktop_zoom_region is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::DesktopFindAndAct { .. } => Err((
                "unsupported".to_owned(),
                "desktop_find_and_act is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::PptInspectSlide { .. } => Err((
                "unsupported".to_owned(),
                "ppt_inspect_slide is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
            DesktopToolCall::PptEditSlide(_) => Err((
                "unsupported".to_owned(),
                "ppt_edit_slide is handled by the session engine, not the desktop executor"
                    .to_owned(),
            )),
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

    #[allow(clippy::too_many_arguments)]
    async fn resolve_call_point(
        &self,
        target: Option<&str>,
        approx_xy: Option<NormalizedPoint>,
        image_xy: Option<NormalizedPoint>,
        trace: &mut ToolTrace,
        resolved_target: Option<&ResolvedTarget>,
        allow_internal_localization: bool,
    ) -> Result<PhysicalPoint, (String, String)> {
        if let Some(resolved) = resolved_target {
            trace.localization_source = Some(resolved.source);
            if let Some(uia) = &resolved.uia_trace {
                trace.uia_elapsed_ms = uia.elapsed_ms;
                trace.uia_visited_nodes = uia.visited_nodes;
                trace.uia_truncated = uia.truncated;
                trace.uia_timed_out = uia.timed_out;
            }
            return Ok(resolved.point);
        }
        if let Some(target_text) = target.map(str::trim).filter(|value| !value.is_empty()) {
            if allow_internal_localization {
                return self
                    .resolve_point_internal(target_text, approx_xy, image_xy, trace)
                    .await;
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
        if let Some(point) = image_xy {
            trace.localization_source = Some(LocalizationSource::ApproxXyFallback);
            return self.resolve_image_point(point, (0, 0));
        }
        if let Some(point) = approx_xy {
            trace.localization_source = Some(LocalizationSource::ApproxXyFallback);
            return self.approx_to_point(point);
        }
        Err((
            "target_required".to_owned(),
            "this action requires a semantic `target`, `image_xy`, or `approx_xy`".to_owned(),
        ))
    }

    async fn resolve_point_internal(
        &self,
        target_text: &str,
        approx_xy: Option<NormalizedPoint>,
        image_xy: Option<NormalizedPoint>,
        trace: &mut ToolTrace,
    ) -> Result<PhysicalPoint, (String, String)> {
        match self.inspect_ui(UIA_TARGET_LOOKUP_LIMIT).await {
            Ok(snapshot) => {
                let uia_trace = UiaLocalizationTrace::from_snapshot(&snapshot);
                trace.uia_elapsed_ms = uia_trace.elapsed_ms;
                trace.uia_visited_nodes = uia_trace.visited_nodes;
                trace.uia_truncated = uia_trace.truncated;
                trace.uia_timed_out = uia_trace.timed_out;
                if let Some(matched) =
                    match_uia_control(&snapshot.controls, target_text, approx_xy, self.monitor)
                {
                    if matched.confidence >= DEFAULT_UIA_CONFIDENCE_THRESHOLD {
                        trace.localization_source = Some(match matched.kind {
                            UiaMatchKind::ExactName | UiaMatchKind::ExactAutomationId => {
                                LocalizationSource::UiaExact
                            }
                            _ => LocalizationSource::UiaContains,
                        });
                        return Ok(matched.point);
                    }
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
        if let Some(point) = image_xy {
            trace.localization_source = Some(LocalizationSource::ApproxXyFallback);
            return self.resolve_image_point(point, (0, 0));
        }
        if let Some(point) = approx_xy {
            trace.localization_source = Some(LocalizationSource::ApproxXyFallback);
            return self.approx_to_point(point);
        }
        trace.localization_source = Some(LocalizationSource::TargetNotFound);
        Err((
            "target_not_found".to_owned(),
            format!(
                "target `{target_text}` was not found in the foreground UI tree; call desktop_inspect_ui first or provide approx_xy"
            ),
        ))
    }
}

pub fn is_write_like(call: &DesktopToolCall) -> bool {
    match call {
        DesktopToolCall::DesktopClick { .. }
        | DesktopToolCall::DesktopType { .. }
        | DesktopToolCall::DesktopHotkey { .. }
        | DesktopToolCall::DesktopScroll { .. }
        | DesktopToolCall::DesktopBatch { .. }
        | DesktopToolCall::SystemOpenApp { .. }
        | DesktopToolCall::SystemShell { .. } => true,
        DesktopToolCall::SystemClipboard { action, .. } => *action == ClipboardAction::Write,
        DesktopToolCall::PptEditSlide(_) => true,
        DesktopToolCall::DesktopInspectUi { .. }
        | DesktopToolCall::DesktopFocusWindow { .. }
        | DesktopToolCall::DiscoverMcpTools { .. }
        | DesktopToolCall::DesktopReadScreenText { .. }
        | DesktopToolCall::TaskUpdatePlan { .. }
        | DesktopToolCall::DesktopZoomRegion { .. }
        | DesktopToolCall::DesktopFindAndAct { .. }
        | DesktopToolCall::PptInspectSlide { .. } => false,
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

/// Convert direct screenshot pixel coordinates into normalized `[0, 1000]`
/// coordinates for UIA spatial disambiguation.
pub fn image_xy_to_normalized(point: NormalizedPoint, image_dims: (u32, u32)) -> NormalizedPoint {
    let width = f64::from(image_dims.0);
    let height = f64::from(image_dims.1);
    if width <= 0.0 || height <= 0.0 {
        return NormalizedPoint {
            x: point.x.clamp(0.0, 1000.0),
            y: point.y.clamp(0.0, 1000.0),
        };
    }
    NormalizedPoint {
        x: (point.x.clamp(0.0, width) * 1000.0 / width).clamp(0.0, 1000.0),
        y: (point.y.clamp(0.0, height) * 1000.0 / height).clamp(0.0, 1000.0),
    }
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

fn local_uia_region_around(point: PhysicalPoint, monitor: MonitorRect) -> Option<MonitorRect> {
    if monitor.width == 0 || monitor.height == 0 {
        return None;
    }
    let half = 320i64;
    let monitor_left = i64::from(monitor.origin_x);
    let monitor_top = i64::from(monitor.origin_y);
    let monitor_right = monitor_left + i64::from(monitor.width);
    let monitor_bottom = monitor_top + i64::from(monitor.height);
    let left = (i64::from(point.x) - half).max(monitor_left);
    let top = (i64::from(point.y) - half).max(monitor_top);
    let right = (i64::from(point.x) + half).min(monitor_right);
    let bottom = (i64::from(point.y) + half).min(monitor_bottom);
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

fn match_tree_for_target(
    controls: &[UiaControlSnapshot],
    target_text: &str,
    approx_xy: Option<NormalizedPoint>,
    monitor: MonitorRect,
    trace: &UiaLocalizationTrace,
) -> Option<ResolvedTarget> {
    let matched = match_uia_control(controls, target_text, approx_xy, monitor)?;
    if matched.confidence < DEFAULT_UIA_CONFIDENCE_THRESHOLD {
        return None;
    }
    let source = match matched.kind {
        UiaMatchKind::ExactName | UiaMatchKind::ExactAutomationId => LocalizationSource::UiaExact,
        _ => LocalizationSource::UiaContains,
    };
    Some(ResolvedTarget {
        point: matched.point,
        source,
        uia_trace: Some(trace.clone()),
    })
}

fn map_windows_error(context: &str, error: WindowsError) -> (String, String) {
    match error {
        WindowsError::ElevationRequired => (
            "elevation_required".to_owned(),
            "target window runs at a higher integrity level (UIPI); cannot send input or read it"
                .to_owned(),
        ),
        WindowsError::InvalidInput(message) => ("invalid_arguments".to_owned(), message),
        WindowsError::InvalidMonitorBounds(message)
        | WindowsError::InvalidNormalizedCoordinate(message) => {
            ("invalid_coordinates".to_owned(), message)
        }
        other => ("platform_error".to_owned(), format!("{context}: {other}")),
    }
}

/// Select the highest-confidence UIA match at/above the default threshold.
#[cfg(test)]
pub fn find_matching_control_point(
    controls: &[UiaControlSnapshot],
    target: &str,
    monitor: MonitorRect,
) -> Option<PhysicalPoint> {
    let matched = match_uia_control(controls, target, None, monitor)?;
    if matched.confidence >= DEFAULT_UIA_CONFIDENCE_THRESHOLD {
        Some(matched.point)
    } else {
        None
    }
}

const OPEN_WINDOWS_SUMMARY_LIMIT: usize = 12;
const OPEN_WINDOW_TITLE_MAX_CHARS: usize = 80;

fn compact_window_title(title: &str) -> String {
    let normalized = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(OPEN_WINDOW_TITLE_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn summarize_open_windows(manager: &dyn WindowManager) -> Vec<Value> {
    manager
        .list_windows()
        .map(|windows| {
            windows
                .into_iter()
                .filter(|window| {
                    window.is_visible && !window.is_minimized && !window.title.trim().is_empty()
                })
                .take(OPEN_WINDOWS_SUMMARY_LIMIT)
                .map(|window| {
                    json!({
                        "title": compact_window_title(&window.title),
                        "process_name": window.process_name,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn window_info_to_json(window: &WindowInfo) -> Value {
    json!({
        "hwnd": window.hwnd,
        "pid": window.pid,
        "title": window.title,
        "process_name": window.process_name,
        "bounds": {
            "origin_x": window.bounds.origin_x,
            "origin_y": window.bounds.origin_y,
            "width": window.bounds.width,
            "height": window.bounds.height,
        },
        "is_visible": window.is_visible,
        "is_minimized": window.is_minimized,
        "is_foreground": window.is_foreground,
    })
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
                    image_xy: None,
                },
            )
            .await;
        assert!(outcome.success);
        assert_eq!(outcome.output["dry_run"], true);

        let inspect = executor
            .execute(
                ActionId(2),
                &DesktopToolCall::DesktopInspectUi {
                    limit: 10,
                    query: None,
                    region_image_xy: None,
                    include_popups: true,
                    include_focused: true,
                },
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
                    image_xy: None,
                },
            )
            .await;
        assert!(!outcome.success);
        assert_eq!(outcome.output["ok"], false);
        assert_eq!(outcome.output["code"], "target_not_found");
    }

    #[test]
    fn image_xy_handles_negative_secondary_monitor_and_normalizes() {
        let negative_monitor = MonitorRect {
            origin_x: -2560,
            origin_y: -400,
            width: 2560,
            height: 1600,
        };
        let executor = DesktopToolExecutor::new(
            Box::new(EmptyInput),
            Arc::new(EmptyUia),
            Arc::new(NoopClipboard),
            Arc::new(NoopSystem),
            negative_monitor,
            false,
        );
        let point = executor
            .resolve_image_point(NormalizedPoint { x: 640.0, y: 400.0 }, (1280, 800))
            .expect("negative monitor mapping");
        assert_eq!(point, PhysicalPoint { x: -1280, y: 400 });
        let clamped = executor
            .resolve_image_point(NormalizedPoint { x: 2000.0, y: -5.0 }, (1280, 800))
            .expect("clamped mapping");
        assert_eq!(clamped, PhysicalPoint { x: -1, y: -400 });
        let normalized =
            image_xy_to_normalized(NormalizedPoint { x: 640.0, y: 400.0 }, (1280, 800));
        assert_eq!(normalized, NormalizedPoint { x: 500.0, y: 500.0 });
    }
}
