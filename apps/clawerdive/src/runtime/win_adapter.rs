//! Windows runtime adapter assembling capture, Win32 tools and kill switch.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dive_capture::diff::FrameThumbnail;
use dive_capture::pipeline::{EncodeOptions, FrameProcessor};
use dive_capture::smart_fps::{SmartFpsConfig, SmartFpsScheduler};
use dive_capture::stream::{HighResFrameCache, LatestFrameChannel};
use dive_capture::windows_backend::{
    CaptureEvent, CaptureEventHandler, CaptureSession, CaptureStreamOptions, WindowsFrameSource,
};
use dive_capture::{CaptureError, EncodedFrame, RawFrame};
use dive_capture::{FrameSource, LatestFrameReceiver, LatestFrameSender};
use dive_core::config::AppConfig;
use dive_core::metrics::MetricsRegistry;
use dive_core::telemetry::now_epoch_ms;
use dive_windows::kill_switch::KillSwitchConfig;
use dive_windows::win32::clipboard::Win32Clipboard;
use dive_windows::win32::dpi::{try_enable_per_monitor_v2_dpi, virtual_desktop_rect};
use dive_windows::win32::hook::Win32KillSwitch;
use dive_windows::win32::input::Win32InputController;
use dive_windows::win32::uia::Win32UiaProvider;
use dive_windows::win32::window::Win32WindowManager;
use dive_windows::{
    InputController, MonitorRect, MouseButton, NoopOverlayController, OcrProvider,
    OverlayController, PhysicalPoint, ScrollDirection, VirtualKey, Win32OcrProvider, Win32Overlay,
    Win32PptBridge, WindowsError,
};
use tokio_util::sync::CancellationToken;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsWindow, IsWindowVisible, SetWindowDisplayAffinity, ShowWindow, SW_HIDE,
    SW_SHOWNOACTIVATE, SW_SHOWNORMAL, WDA_EXCLUDEFROMCAPTURE,
};

use super::engine::{
    CaptureSignals, HighResFrameSource, KillSwitch, KillSwitchAbortInfo, KillSwitchFactory,
};
use super::executor::{DesktopToolExecutor, ShellOutput, SystemToolRunner};

const SHELL_TIMEOUT: Duration = Duration::from_secs(15);
const SHELL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const POWERSHELL_UTF8_PREFIX: &str = "try { [Console]::InputEncoding = [System.Text.Encoding]::UTF8; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}; $OutputEncoding = [System.Text.Encoding]::UTF8; ";

/// Wrap a PowerShell command with UTF-8 console/output encoding setup.
pub(crate) fn wrap_powershell_utf8_command(command: &str) -> String {
    format!("{POWERSHELL_UTF8_PREFIX}{command}")
}

fn visible_capsule_rect(hwnd: isize) -> Option<RECT> {
    let raw = HWND(hwnd as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(raw)).as_bool() || !IsWindowVisible(raw).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(raw, &mut rect).ok()?;
        Some(rect)
    }
}

fn capsule_hwnd_covering_point(point: PhysicalPoint) -> Option<isize> {
    let hwnd = crate::ui::current_capsule_hwnd()?;
    let rect = visible_capsule_rect(hwnd)?;
    if point_inside_rect_with_margin(
        point,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        CAPSULE_AVOID_MARGIN_PX,
    ) {
        Some(hwnd)
    } else {
        None
    }
}

/// RAII guard that hides the capsule only for the duration of a click/scroll
/// that would otherwise hit it, then restores it without activating it and
/// re-applies `WDA_EXCLUDEFROMCAPTURE` (Win11 may drop it on hide/show).
struct CapsuleClickAvoidGuard {
    hwnd: isize,
}

impl CapsuleClickAvoidGuard {
    fn new(hwnd: isize, reason: &'static str) -> Self {
        tracing::debug!(
            hwnd,
            reason,
            "temporarily hiding ClawerDive capsule to avoid intercepting pointer input"
        );
        let raw = HWND(hwnd as *mut std::ffi::c_void);
        let _ = unsafe { ShowWindow(raw, SW_HIDE) };
        Self { hwnd }
    }
}

impl Drop for CapsuleClickAvoidGuard {
    fn drop(&mut self) {
        let raw = HWND(self.hwnd as *mut std::ffi::c_void);
        let _ = unsafe { ShowWindow(raw, SW_SHOWNOACTIVATE) };
        if let Err(error) = unsafe { SetWindowDisplayAffinity(raw, WDA_EXCLUDEFROMCAPTURE) } {
            tracing::warn!(
                %error,
                hwnd = self.hwnd,
                "failed to reapply capture exclusion after temporarily hiding capsule"
            );
        }
    }
}

/// Thin `InputController` wrapper that hides the ClawerDive capsule window
/// only when a synthesized click/scroll target lies inside its window rect.
pub struct CapsuleAwareInputController<I> {
    inner: I,
}

impl<I: InputController> CapsuleAwareInputController<I> {
    pub fn new(inner: I) -> Self {
        Self { inner }
    }

    fn run_with_capsule_avoid<R>(
        &mut self,
        point: PhysicalPoint,
        reason: &'static str,
        action: impl FnOnce(&mut I) -> R,
    ) -> R {
        if let Some(hwnd) = capsule_hwnd_covering_point(point) {
            let guard = CapsuleClickAvoidGuard::new(hwnd, reason);
            let result = action(&mut self.inner);
            std::thread::sleep(Duration::from_millis(CAPSULE_CLICK_AVOID_SETTLE_MS));
            drop(guard);
            result
        } else {
            action(&mut self.inner)
        }
    }
}

impl<I: InputController> InputController for CapsuleAwareInputController<I> {
    fn move_cursor(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        self.inner.move_cursor(point)
    }

    fn click(&mut self, point: PhysicalPoint, button: MouseButton) -> Result<(), WindowsError> {
        self.run_with_capsule_avoid(point, "click", |inner| inner.click(point, button))
    }

    fn double_click(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        self.inner.double_click(point)
    }

    fn scroll(
        &mut self,
        direction: ScrollDirection,
        amount: i32,
        at: Option<PhysicalPoint>,
    ) -> Result<(), WindowsError> {
        match at {
            Some(point) => self.run_with_capsule_avoid(point, "scroll", |inner| {
                inner.scroll(direction, amount, Some(point))
            }),
            None => self.inner.scroll(direction, amount, None),
        }
    }

    fn hotkey(&mut self, keys: &[VirtualKey]) -> Result<(), WindowsError> {
        self.inner.hotkey(keys)
    }

    fn type_text(&mut self, text: &str) -> Result<(), WindowsError> {
        self.inner.type_text(text)
    }
}

/// Windows-only real `SystemToolRunner` using `Command` and PowerShell.
#[derive(Debug, Default)]
pub struct Win32SystemRunner;

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Maximum directory depth scanned when searching local shortcut roots.
pub(crate) const MAX_SHORTCUT_SCAN_DEPTH: usize = 4;
/// Maximum number of shortcut files collected across all roots.
pub(crate) const MAX_SHORTCUT_FILES: usize = 600;
const SHORTCUT_EXTENSIONS: &[&str] = &[".lnk", ".url", ".appref-ms"];
const SHORTCUT_PENALTY_WORDS: &[&str] = &["卸载", "uninstall", "updater", "修复"];

const APP_SHORTCUT_ALIAS_GROUPS: &[&[&str]] = &[
    &["qq", "腾讯qq", "tim"],
    &["微信", "weixin", "wechat"],
    &["chrome", "google chrome", "谷歌浏览器", "浏览器"],
    &["edge", "microsoft edge", "msedge"],
    &["记事本", "notepad"],
    &["飞书", "feishu", "lark"],
    &["钉钉", "dingtalk"],
    &["vscode", "visual studio code", "vs code", "code"],
    &["网易云音乐", "cloudmusic", "netease cloud music"],
    &["wps", "wps office"],
    &["剪映", "jianying", "capcut"],
    &["计算器", "calc", "calculator"],
    &["资源管理器", "explorer"],
];

fn has_uri_scheme(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    let scheme = &value[..colon];
    if scheme.len() < 2 {
        return false;
    }
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

/// Whether a `system_open_app` target should go straight to `ShellExecuteW`
/// instead of being spawned through `Command::new` (which fails with os error
/// 193 on `.lnk`/URL/document paths).
pub(crate) fn should_use_shell_execute(name_or_path: &str) -> bool {
    let trimmed = name_or_path.trim().trim_matches('"');
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    if has_uri_scheme(trimmed) {
        return true;
    }
    if SHORTCUT_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
        || lower.ends_with(".msc")
    {
        return true;
    }
    if trimmed.ends_with('\\') || trimmed.ends_with('/') {
        return true;
    }
    Path::new(trimmed).is_dir()
}

fn normalize_shortcut_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return String::new();
    }
    let mut lower = trimmed.to_lowercase();
    for extension in [".appref-ms", ".lnk", ".url", ".exe"] {
        if lower.ends_with(extension) {
            let new_len = lower.len().saturating_sub(extension.len());
            lower.truncate(new_len);
            break;
        }
    }
    lower.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shortcut_query_variants(query: &str) -> Vec<String> {
    let normalized = normalize_shortcut_name(query);
    if normalized.is_empty() {
        return Vec::new();
    }
    let mut variants = vec![normalized.clone()];
    if let Some(group) = APP_SHORTCUT_ALIAS_GROUPS.iter().find(|group| {
        group
            .iter()
            .any(|alias| normalize_shortcut_name(alias) == normalized)
    }) {
        for alias in *group {
            let variant = normalize_shortcut_name(alias);
            if !variant.is_empty() && !variants.contains(&variant) {
                variants.push(variant);
            }
        }
    }
    variants
}

fn is_shortcut_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_lowercase();
    SHORTCUT_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
}

fn shortcut_file_stem_lower(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_lowercase();
    let mut stem = lower.as_str();
    for extension in SHORTCUT_EXTENSIONS {
        if let Some(stripped) = lower.strip_suffix(extension) {
            stem = stripped;
            break;
        }
    }
    let normalized = stem.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn score_shortcut_candidate(stem: &str, query: &str, variants: &[String]) -> Option<i64> {
    if stem.is_empty() || query.is_empty() {
        return None;
    }
    let query_has_penalty = SHORTCUT_PENALTY_WORDS
        .iter()
        .any(|word| query.contains(word));
    if !query_has_penalty
        && SHORTCUT_PENALTY_WORDS
            .iter()
            .any(|word| stem.contains(word))
    {
        return None;
    }
    let tier = if stem == query {
        4
    } else if variants.iter().any(|variant| stem == variant) {
        3
    } else if variants
        .iter()
        .any(|variant| stem.starts_with(variant.as_str()))
    {
        2
    } else if variants
        .iter()
        .any(|variant| stem.contains(variant.as_str()))
    {
        1
    } else {
        return None;
    };
    let base = match tier {
        4 => 10_000,
        3 => 8_000,
        2 => 6_000,
        _ => 4_000,
    };
    let len_penalty = i64::try_from(stem.chars().count())
        .unwrap_or(i64::MAX)
        .min(1_000);
    Some(base - len_penalty)
}

/// Default Windows shortcut roots in user + machine start menus and desktops.
pub(crate) fn default_shortcut_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(
            PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(programdata) = std::env::var_os("PROGRAMDATA") {
        roots.push(
            PathBuf::from(programdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(userprofile) = std::env::var_os("USERPROFILE") {
        roots.push(PathBuf::from(userprofile).join("Desktop"));
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        roots.push(PathBuf::from(public).join("Desktop"));
    }
    roots
}

/// Locate the best matching `.lnk`/`.url`/`.appref-ms` shortcut under `roots`
/// without PowerShell or COM. Pure std function so tests can use temp dirs.
pub(crate) fn resolve_app_shortcut(query: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let query_norm = normalize_shortcut_name(query);
    if query_norm.is_empty() || roots.is_empty() {
        return None;
    }
    let variants = shortcut_query_variants(&query_norm);
    let mut best: Option<(i64, usize, PathBuf)> = None;
    let mut scanned = 0usize;
    'roots: for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if file_type.is_dir() {
                    if depth < MAX_SHORTCUT_SCAN_DEPTH {
                        stack.push((path, depth + 1));
                    }
                    continue;
                }
                if !is_shortcut_path(&path) {
                    continue;
                }
                if scanned >= MAX_SHORTCUT_FILES {
                    break 'roots;
                }
                scanned += 1;
                let Some(stem) = shortcut_file_stem_lower(&path) else {
                    continue;
                };
                let Some(score) = score_shortcut_candidate(&stem, &query_norm, &variants) else {
                    continue;
                };
                let stem_len = stem.chars().count();
                let better = match &best {
                    None => true,
                    Some((best_score, best_len, best_path)) => {
                        score > *best_score
                            || (score == *best_score
                                && (stem_len < *best_len
                                    || (stem_len == *best_len
                                        && path.as_path() < best_path.as_path())))
                    }
                };
                if better {
                    best = Some((score, stem_len, path));
                }
            }
        }
    }
    best.map(|(_, _, path)| path)
}

/// Physical click-avoidance margin around the capsule window.
const CAPSULE_AVOID_MARGIN_PX: i32 = 6;
const CAPSULE_CLICK_AVOID_SETTLE_MS: u64 = 25;

/// Pure inclusive-point-in-rect collision test used for capsule avoidance.
/// Degenerate/empty rectangles never match; the margin expands all sides.
pub(crate) fn point_inside_rect_with_margin(
    point: PhysicalPoint,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    margin: i32,
) -> bool {
    if right <= left || bottom <= top {
        return false;
    }
    let margin = i64::from(margin.max(0));
    let px = i64::from(point.x);
    let py = i64::from(point.y);
    px >= i64::from(left) - margin
        && px <= i64::from(right) + margin
        && py >= i64::from(top) - margin
        && py <= i64::from(bottom) + margin
}

fn shell_execute_open(target: &str, args: &[String]) -> Result<(), WindowsError> {
    let operation = wide_null("open");
    let file = wide_null(target);
    let parameters = if args.is_empty() {
        None
    } else {
        Some(wide_null(&args.join(" ")))
    };
    let parameters_ptr = parameters
        .as_ref()
        .map_or(PCWSTR::null(), |value| PCWSTR::from_raw(value.as_ptr()));
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(operation.as_ptr()),
            PCWSTR::from_raw(file.as_ptr()),
            parameters_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code <= 32 {
        Err(WindowsError::Platform(format!(
            "ShellExecuteW failed to open `{target}` (code {code})"
        )))
    } else {
        Ok(())
    }
}

impl SystemToolRunner for Win32SystemRunner {
    fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<(), WindowsError> {
        let target = name_or_path.trim();
        if target.is_empty() {
            return Err(WindowsError::Platform(
                "failed to open app: empty name_or_path".to_owned(),
            ));
        }
        if should_use_shell_execute(target) {
            return shell_execute_open(target, args);
        }
        match Command::new(target).args(args).stdin(Stdio::null()).spawn() {
            Ok(_) => Ok(()),
            Err(error) => {
                let absolute_permission_denied =
                    Path::new(target).is_absolute() && error.kind() == ErrorKind::PermissionDenied;
                if absolute_permission_denied {
                    return Err(WindowsError::Platform(format!(
                        "failed to open `{target}`: {error}"
                    )));
                }
                let shell_error = match shell_execute_open(target, args) {
                    Ok(()) => return Ok(()),
                    Err(error) => error,
                };
                let roots = default_shortcut_roots();
                if let Some(shortcut) = resolve_app_shortcut(target, &roots) {
                    let shortcut_target = shortcut.to_string_lossy();
                    match shell_execute_open(shortcut_target.as_ref(), args) {
                        Ok(()) => return Ok(()),
                        Err(shortcut_error) => {
                            return Err(WindowsError::Platform(format!(
                                "failed to open `{target}`: {error}; ShellExecuteW failed: {shell_error}; shortcut `{}` failed: {shortcut_error}",
                                shortcut.display()
                            )));
                        }
                    }
                }
                Err(WindowsError::Platform(format!(
                    "failed to open `{target}`: {error}; ShellExecuteW failed: {shell_error}"
                )))
            }
        }
    }

    fn run_shell(&self, command: &str, cwd: Option<&str>) -> Result<ShellOutput, WindowsError> {
        let wrapped_command = wrap_powershell_utf8_command(command);
        let mut child_command = Command::new("powershell.exe");
        child_command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &wrapped_command,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            child_command.current_dir(dir);
        }

        let mut child = child_command.spawn().map_err(|error| {
            WindowsError::Platform(format!("failed to spawn powershell.exe: {error}"))
        })?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buffer);
            }
            buffer
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buffer);
            }
            buffer
        });

        let deadline = Instant::now() + SHELL_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(SHELL_POLL_INTERVAL);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let Some(status) = status else {
            return Err(WindowsError::Platform(format!(
                "PowerShell command timed out after {}s",
                SHELL_TIMEOUT.as_secs()
            )));
        };
        Ok(ShellOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

struct Win32KillSwitchHandle {
    token: CancellationToken,
    switch: Mutex<Option<Win32KillSwitch>>,
}

impl Win32KillSwitchHandle {
    fn new(token: CancellationToken, switch: Win32KillSwitch) -> Self {
        Self {
            token,
            switch: Mutex::new(Some(switch)),
        }
    }
}

impl KillSwitch for Win32KillSwitchHandle {
    fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn arm(&self) {
        if let Ok(guard) = self.switch.lock() {
            if let Some(switch) = guard.as_ref() {
                switch.arm();
            }
        }
    }

    fn disarm(&self) {
        if let Ok(guard) = self.switch.lock() {
            if let Some(switch) = guard.as_ref() {
                switch.disarm();
            }
        }
    }

    fn stop(&self) {
        if let Ok(mut guard) = self.switch.lock() {
            if let Some(switch) = guard.take() {
                let _ = switch.stop();
            }
        }
    }

    fn abort_info(&self) -> Option<KillSwitchAbortInfo> {
        let guard = self.switch.lock().ok()?;
        let switch = guard.as_ref()?;
        let reason = switch.abort_reason()?;
        Some(KillSwitchAbortInfo {
            source: reason.as_str().to_owned(),
            triggered_at_ms: switch.triggered_at_ms(),
        })
    }
}

impl Drop for Win32KillSwitchHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Factory creating fresh `Win32KillSwitch` instances with new tokens.
#[derive(Debug, Clone)]
pub struct Win32KillSwitchFactory {
    config: KillSwitchConfig,
}

impl Win32KillSwitchFactory {
    pub fn new(config: KillSwitchConfig) -> Self {
        Self { config }
    }
}

impl KillSwitchFactory for Win32KillSwitchFactory {
    fn create(&self) -> Result<Box<dyn KillSwitch>, String> {
        let token = CancellationToken::new();
        let switch = Win32KillSwitch::start(self.config, token.clone())
            .map_err(|error| error.to_string())?;
        Ok(Box::new(Win32KillSwitchHandle::new(token, switch)))
    }
}

/// Guard that stops the capture session/thread on drop.
pub struct WindowsCaptureGuard {
    session: Option<CaptureSession>,
}

impl WindowsCaptureGuard {
    /// Stop capture and join the capture worker thread.
    pub fn stop(&mut self) -> Result<(), String> {
        if let Some(session) = self.session.take() {
            session.stop().map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

impl Drop for WindowsCaptureGuard {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct CaptureEncodeHandler {
    processor: FrameProcessor,
    options: EncodeOptions,
    sender: LatestFrameSender,
    scheduler: SmartFpsScheduler,
    last_action_epoch_ms: u64,
    last_action_seq: u64,
    signals: CaptureSignals,
    high_res_cache: HighResFrameCache,
    force_encode: Arc<AtomicBool>,
    metrics: Arc<MetricsRegistry>,
}

impl CaptureEncodeHandler {
    fn sync_signals(&mut self) {
        // Engine publishes action_epoch_ms before action_seq; read the
        // sequence first and only load the epoch when the sequence advanced.
        let action_seq = self.signals.action_seq.load(Ordering::Acquire);
        if action_seq != 0 && action_seq != self.last_action_seq {
            let action_epoch = self.signals.action_epoch_ms.load(Ordering::Acquire);
            self.scheduler
                .notify_action_with_seq(action_epoch, action_seq);
            self.last_action_seq = action_seq;
            self.last_action_epoch_ms = action_epoch;
        } else if action_seq == 0 {
            let action_epoch = self.signals.action_epoch_ms.load(Ordering::Acquire);
            if action_epoch != 0 && action_epoch != self.last_action_epoch_ms {
                self.scheduler.notify_action(action_epoch);
                self.last_action_epoch_ms = action_epoch;
            }
        }
        self.scheduler
            .set_active(self.signals.session_active.load(Ordering::Acquire));
    }
}

impl CaptureEventHandler for CaptureEncodeHandler {
    fn on_capture_event(&mut self, event: CaptureEvent<'_>) {
        self.metrics.record_capture_raw();
        if self.signals.privacy_paused.load(Ordering::Acquire) {
            return;
        }
        self.sync_signals();
        let now_ms = now_epoch_ms();
        let current_seq = self.signals.action_seq.load(Ordering::Acquire);
        let mut high_res_updated = false;
        if event.is_new_frame
            && current_seq > 0
            && now_ms <= self.last_action_epoch_ms.saturating_add(2000)
        {
            let _ = self.high_res_cache.try_update(event.frame.clone());
            high_res_updated = true;
            if self.signals.last_effect_action_seq.load(Ordering::Acquire) != current_seq {
                self.signals
                    .first_effect_ms
                    .store(now_ms, Ordering::Release);
            }
            self.signals.last_effect_ms.store(now_ms, Ordering::Release);
            self.signals
                .last_effect_action_seq
                .store(current_seq, Ordering::Release);
        }
        let thumbnail = match FrameThumbnail::from_raw_frame(event.frame) {
            Ok(thumbnail) => thumbnail,
            Err(error) => {
                self.metrics.record_capture_dropped();
                tracing::warn!(%error, "thumbnail sampling failed");
                return;
            }
        };
        let forced = self.force_encode.swap(false, Ordering::AcqRel);
        let decision = self.scheduler.evaluate(now_ms, thumbnail, forced);
        let force_high_res = self.signals.force_high_res.swap(false, Ordering::AcqRel);
        if !decision.should_encode && !force_high_res {
            return;
        }
        // Copy the full raw frame only for an actual encode or an explicit
        // high-res grounding request, never for every 165Hz callback.
        if !high_res_updated {
            let _ = self.high_res_cache.try_update(event.frame.clone());
        }
        if !decision.should_encode {
            return;
        }
        let copy_us = u64::try_from(event.copy_time.as_micros()).unwrap_or(u64::MAX);
        match self.processor.process_to_jpeg(event.frame, self.options) {
            Ok(encoded) => {
                let total_us = copy_us
                    .saturating_add(encoded.resize_us)
                    .saturating_add(encoded.encode_us);
                self.metrics.record_capture_encoded(
                    encoded.resize_us,
                    encoded.encode_us,
                    total_us,
                    u64::try_from(encoded.frame.data.len()).unwrap_or(u64::MAX),
                    forced,
                );
                self.sender.publish_with_tag(encoded.frame, current_seq);
                self.metrics
                    .set_capture_channel_dropped(self.sender.dropped_frames());
            }
            Err(error) => {
                self.metrics.record_capture_dropped();
                tracing::warn!(%error, "capture frame encode failed");
            }
        }
    }
}

struct HighResCaptureSource {
    cache: HighResFrameCache,
    processor: Mutex<FrameProcessor>,
}

impl HighResFrameSource for HighResCaptureSource {
    fn encode_latest(&self, options: EncodeOptions) -> Result<Option<EncodedFrame>, CaptureError> {
        let mut processor = self.processor.lock().map_err(|_| {
            CaptureError::InvalidArgument("grounding frame processor lock poisoned".to_owned())
        })?;
        self.cache.encode_latest(&mut processor, options)
    }

    fn clear(&self) {
        self.cache.clear();
    }

    fn latest_raw_frame(&self) -> Option<Arc<RawFrame>> {
        self.cache.latest_frame()
    }
}

/// Assembled Windows runtime pieces for the CLI session engine.
pub struct WindowsRuntimeParts {
    pub executor: Arc<DesktopToolExecutor>,
    pub kill_switch_factory: Arc<dyn KillSwitchFactory>,
    pub frames: Option<LatestFrameReceiver>,
    pub capture_guard: Option<WindowsCaptureGuard>,
    pub force_encode: Option<Arc<AtomicBool>>,
    pub capture_signals: Option<CaptureSignals>,
    pub high_res_frame: Option<Arc<dyn HighResFrameSource>>,
    /// Overlay controller (Direct2D overlay when available, otherwise a no-op).
    pub overlay: Option<Arc<dyn OverlayController>>,
    /// Optional Windows local OCR engine for L1.5/local text reading.
    pub ocr: Option<Arc<dyn OcrProvider>>,
}

/// Try to start the Direct2D overlay; fall back to a no-op controller when no
/// desktop session is available or capture exclusion cannot be guaranteed.
fn start_overlay_controller() -> Arc<dyn OverlayController> {
    match Win32Overlay::start() {
        Ok(overlay) => {
            if overlay.is_capture_excluded() {
                Arc::new(overlay)
            } else {
                tracing::warn!(
                    "Direct2D overlay is not capture-excluded; falling back to no-op overlay"
                );
                overlay.shutdown();
                Arc::new(NoopOverlayController)
            }
        }
        Err(error) => {
            tracing::warn!(%error, "Direct2D overlay unavailable; falling back to no-op overlay");
            Arc::new(NoopOverlayController)
        }
    }
}

/// Fallback secret lookup backed by the Windows DPAPI vault at
/// `%APPDATA%\ClawerDive\secrets.json`. Missing vault files or unreadable
/// entries quietly resolve to `None` so `.env` loading keeps working.
pub fn dpapi_secret_lookup() -> impl Fn(&str) -> Option<String> + Send + Sync {
    use dive_windows::dpapi::EncryptedSecretVault;
    use dive_windows::Win32DpapiProtector;
    let vault = EncryptedSecretVault::default_vault_path()
        .filter(|path| path.is_file())
        .map(|path| EncryptedSecretVault::new(path, Arc::new(Win32DpapiProtector::new())));
    move |name: &str| match vault.as_ref() {
        Some(vault) => match vault.get(name) {
            Ok(secret) => secret,
            Err(error) => {
                tracing::debug!(%error, "DPAPI secret lookup failed; ignoring entry");
                None
            }
        },
        None => None,
    }
}

type CapturePipelineParts = (
    LatestFrameReceiver,
    WindowsCaptureGuard,
    Arc<AtomicBool>,
    CaptureSignals,
    Arc<dyn HighResFrameSource>,
);

fn start_capture_pipeline(
    config: &AppConfig,
    metrics: &Arc<MetricsRegistry>,
) -> Result<CapturePipelineParts, String> {
    let (sender, receiver) = LatestFrameChannel::new();
    let options = EncodeOptions {
        max_width: config.capture.stream_max_width,
        jpeg_quality: config.capture.jpeg_quality,
    };
    let smart_config = SmartFpsConfig {
        idle_fps: config.capture.idle_fps,
        active_fps: config.capture.active_fps,
        verify_delays_ms: config.capture.verify_delays_ms.clone(),
        ..SmartFpsConfig::default()
    };
    let force_encode = Arc::new(AtomicBool::new(false));
    let signals = CaptureSignals::default();
    let high_res_cache = HighResFrameCache::default();
    let handler = CaptureEncodeHandler {
        processor: FrameProcessor::new(),
        options,
        sender,
        scheduler: SmartFpsScheduler::new(smart_config),
        last_action_epoch_ms: 0,
        last_action_seq: 0,
        signals: signals.clone(),
        high_res_cache: high_res_cache.clone(),
        force_encode: Arc::clone(&force_encode),
        metrics: Arc::clone(metrics),
    };
    let stream_options = CaptureStreamOptions {
        warmup_frames: 2,
        max_frames: None,
        poll_timeout_ms: 16,
        emit_cached_on_timeout: true,
    };
    let session = CaptureSession::start(0, stream_options, handler)
        .map_err(|error| format!("failed to start screen capture: {error}"))?;
    let selection = session.backend();
    metrics.set_capture_backend(
        selection.active.as_str(),
        selection.fallback_reason.as_deref(),
    );
    let high_res_source: Arc<dyn HighResFrameSource> = Arc::new(HighResCaptureSource {
        cache: high_res_cache,
        processor: Mutex::new(FrameProcessor::new()),
    });
    Ok((
        receiver,
        WindowsCaptureGuard {
            session: Some(session),
        },
        force_encode,
        signals,
        high_res_source,
    ))
}

/// Build Windows tools, kill-switch factory and optional latest-frame capture.
pub fn build_runtime_parts(
    config: &AppConfig,
    dry_run: bool,
    no_capture: bool,
    metrics: Arc<MetricsRegistry>,
) -> Result<WindowsRuntimeParts, String> {
    try_enable_per_monitor_v2_dpi().map_err(|error| error.to_string())?;
    let source = WindowsFrameSource::new();
    let monitor = match source.list_monitors() {
        Ok(monitors) if !monitors.is_empty() => {
            let first = monitors[0];
            MonitorRect {
                origin_x: first.origin_x,
                origin_y: first.origin_y,
                width: first.width,
                height: first.height,
            }
        }
        _ => {
            let desktop = virtual_desktop_rect().map_err(|error| error.to_string())?;
            MonitorRect {
                origin_x: desktop.left,
                origin_y: desktop.top,
                width: desktop.width,
                height: desktop.height,
            }
        }
    };
    let overlay_controller = start_overlay_controller();
    let ocr: Option<Arc<dyn OcrProvider>> = match Win32OcrProvider::new() {
        Ok(provider) => Some(Arc::new(provider)),
        Err(error) => {
            tracing::warn!(%error, "Windows local OCR unavailable; L1.5/local text reading disabled");
            None
        }
    };
    let executor = Arc::new(
        DesktopToolExecutor::new(
            Box::new(CapsuleAwareInputController::new(Win32InputController::new())),
            Arc::new(Win32UiaProvider),
            Arc::new(Win32Clipboard),
            Arc::new(Win32SystemRunner),
            monitor,
            dry_run,
        )
        .with_window_manager(Arc::new(Win32WindowManager))
        .with_overlay(Arc::clone(&overlay_controller))
        .with_ppt_bridge(Arc::new(Win32PptBridge)),
    );
    let kill_config = KillSwitchConfig {
        mouse_override_px: config.safety.mouse_override_px,
        double_esc_abort: config.safety.double_esc_abort,
        double_esc_window_ms: 1000,
    };
    let kill_switch_factory: Arc<dyn KillSwitchFactory> =
        Arc::new(Win32KillSwitchFactory::new(kill_config));
    let (frames, capture_guard, force_encode, capture_signals, high_res_frame) = if no_capture {
        (None, None, None, None, None)
    } else {
        let (receiver, guard, force, signals, high_res) = start_capture_pipeline(config, &metrics)?;
        (
            Some(receiver),
            Some(guard),
            Some(force),
            Some(signals),
            Some(high_res),
        )
    };
    Ok(WindowsRuntimeParts {
        executor,
        kill_switch_factory,
        frames,
        capture_guard,
        force_encode,
        capture_signals,
        high_res_frame,
        overlay: Some(overlay_controller),
        ocr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_command_wrapper_sets_utf8_and_preserves_original() {
        let command = "Get-ChildItem | Select-Object -ExpandProperty Name";
        let wrapped = wrap_powershell_utf8_command(command);
        assert!(wrapped.starts_with(POWERSHELL_UTF8_PREFIX));
        assert!(wrapped.contains("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(wrapped.contains("[Console]::InputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(wrapped.contains("$OutputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(wrapped.ends_with(command));
        assert_eq!(wrap_powershell_utf8_command(""), POWERSHELL_UTF8_PREFIX);
    }

    fn temp_shortcut_root(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "clawerdive-shortcut-test-{}-{label}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp shortcut root");
        path
    }

    #[test]
    fn resolve_app_shortcut_prefers_exact_shortcut_alias_and_depth_limit() {
        let root = temp_shortcut_root("resolve");
        for name in ["QQ.lnk", "QQ音乐.lnk", "卸载QQ.lnk", "WeChat.lnk"] {
            std::fs::write(root.join(name), b"fake shortcut").expect("write shortcut");
        }
        let depth4 = root.join("a").join("b").join("c").join("d");
        std::fs::create_dir_all(&depth4).expect("create nested depth4");
        std::fs::write(depth4.join("DeepNested.lnk"), b"fake").expect("write depth4 shortcut");
        let depth5 = depth4.join("e");
        std::fs::create_dir_all(&depth5).expect("create nested depth5");
        std::fs::write(depth5.join("TooDeep.lnk"), b"fake").expect("write depth5 shortcut");

        let roots = vec![root.clone()];
        assert_eq!(
            resolve_app_shortcut("QQ", &roots),
            Some(root.join("QQ.lnk"))
        );
        assert_eq!(
            resolve_app_shortcut("微信", &roots),
            Some(root.join("WeChat.lnk"))
        );
        assert_eq!(
            resolve_app_shortcut("DeepNested", &roots),
            Some(depth4.join("DeepNested.lnk"))
        );
        assert_eq!(resolve_app_shortcut("TooDeep", &roots), None);
        assert_eq!(resolve_app_shortcut("   ", &roots), None);
        assert_eq!(resolve_app_shortcut("NoSuchApp", &roots), None);
        assert_eq!(
            resolve_app_shortcut("QQ", &[root.join("missing-root")]),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn should_use_shell_execute_covers_urls_shortcuts_and_exe() {
        assert!(should_use_shell_execute(r"C:\Users\Public\Desktop\QQ.lnk"));
        assert!(should_use_shell_execute(r"C:\Shortcuts\site.url"));
        assert!(should_use_shell_execute(r"C:\Apps\demo.appref-ms"));
        assert!(should_use_shell_execute(r"C:\Windows\System32\app.msc"));
        assert!(should_use_shell_execute("https://www.bilibili.com"));
        assert!(should_use_shell_execute("http://example.com"));
        assert!(should_use_shell_execute("ms-settings:display"));
        assert!(should_use_shell_execute("mailto:test@example.com"));
        assert!(should_use_shell_execute(
            std::env::temp_dir().to_string_lossy().as_ref()
        ));
        assert!(!should_use_shell_execute(r"C:\Tools\app.exe"));
        assert!(!should_use_shell_execute("notepad.exe"));
        assert!(!should_use_shell_execute("QQ"));
    }

    #[test]
    fn point_inside_rect_with_margin_handles_inside_edges_outside_and_degenerate() {
        let center = PhysicalPoint { x: 150, y: 150 };
        assert!(point_inside_rect_with_margin(center, 100, 100, 200, 200, 6));
        // Exactly on the 6px safety edge and just inside it.
        assert!(point_inside_rect_with_margin(
            PhysicalPoint { x: 94, y: 100 },
            100,
            100,
            200,
            200,
            6
        ));
        assert!(point_inside_rect_with_margin(
            PhysicalPoint { x: 103, y: 104 },
            100,
            100,
            200,
            200,
            6
        ));
        assert!(point_inside_rect_with_margin(
            PhysicalPoint { x: 206, y: 206 },
            100,
            100,
            200,
            200,
            6
        ));
        // One pixel beyond the margin must not trigger avoidance.
        assert!(!point_inside_rect_with_margin(
            PhysicalPoint { x: 93, y: 100 },
            100,
            100,
            200,
            200,
            6
        ));
        assert!(!point_inside_rect_with_margin(
            PhysicalPoint { x: 207, y: 150 },
            100,
            100,
            200,
            200,
            6
        ));
        // Degenerate/empty rectangles never match.
        assert!(!point_inside_rect_with_margin(
            PhysicalPoint { x: 100, y: 100 },
            100,
            100,
            100,
            200,
            6
        ));
        assert!(!point_inside_rect_with_margin(
            PhysicalPoint { x: 100, y: 100 },
            100,
            100,
            200,
            99,
            6
        ));
    }
}
