//! Pure-Rust desktop UI shell: tray icon, global hotkey, floating status
//! capsule and settings panel. All runtime coupling goes through bounded
//! channels defined in [`bridge`].

pub mod bridge;
pub mod capsule;
pub mod fonts;
pub mod hotkey;
pub mod runtime_host;
pub mod settings;
pub mod tray;

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Duration;

use anyhow::{anyhow, Result};
use eframe::egui;

use crate::ui::bridge::{
    preview_launch_config, MockUiBackend, UiCommand, UiLaunchConfig, UiUpdate,
};
use crate::ui::capsule::{
    desired_height, show_capsule_with_before_action, CapsuleUiOutcome, UiAppState,
};
use crate::ui::fonts::configure_cjk_fonts;
use crate::ui::hotkey::GlobalHotkeyHandle;
use crate::ui::runtime_host::{RunUiOptions, RuntimeHost};
use crate::ui::settings::clear_secret_input_buffer;
use crate::ui::tray::{TrayAction, TrayHandle};

const WINDOW_WIDTH: f32 = 580.0;
const BASE_HEIGHT: f32 = 58.0;
const MAX_HEIGHT: f32 = 900.0;

/// Process-wide HWND of the visible ClawerDive capsule window. Runtime input
/// uses this to briefly hide the capsule only when a synthesized click lands
/// directly on top of it.
static CAPSULE_HWND: AtomicIsize = AtomicIsize::new(0);

pub(crate) fn register_capsule_hwnd(hwnd: isize) {
    CAPSULE_HWND.store(hwnd, Ordering::Release);
}

pub(crate) fn clear_capsule_hwnd() {
    CAPSULE_HWND.store(0, Ordering::Release);
}

pub(crate) fn current_capsule_hwnd() -> Option<isize> {
    let hwnd = CAPSULE_HWND.load(Ordering::Acquire);
    if hwnd == 0 {
        None
    } else {
        Some(hwnd)
    }
}

/// Horizontal logical-point position for a top-centered capsule window.
fn capsule_top_center_x(work_left: f32, work_width: f32, window_width: f32) -> f32 {
    work_left + (work_width - window_width).max(0.0) * 0.5
}

/// Native eframe application hosting the capsule, settings and tray/hotkey
/// event polling.
pub struct DesktopUiApp {
    state: UiAppState,
    cmd_tx: SyncSender<UiCommand>,
    update_rx: Receiver<UiUpdate>,
    hotkey: Option<GlobalHotkeyHandle>,
    tray: Option<TrayHandle>,
    ctx: egui::Context,
    animated_height: f32,
    shutdown_sent: bool,
    window_affinity_applied: bool,
    window_affinity_attempts: u8,
    last_external_hwnd: Option<isize>,
}

impl DesktopUiApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        config: UiLaunchConfig,
        cmd_tx: SyncSender<UiCommand>,
        update_rx: Receiver<UiUpdate>,
        initial_external_hwnd: Option<isize>,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let font_loaded = configure_cjk_fonts(&ctx);
        tracing::info!(font_loaded, "desktop UI fonts configured");
        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(egui::Color32::from_rgb(232, 237, 246));
        visuals.panel_fill = egui::Color32::TRANSPARENT;
        visuals.window_fill = egui::Color32::TRANSPARENT;
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18);
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgba_unmultiplied(90, 150, 255, 55);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgba_unmultiplied(90, 150, 255, 90);
        visuals.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(70, 140, 240, 110);
        ctx.set_visuals(visuals);

        let hotkey_spec = config.hotkey_toggle.clone();
        let mut state = UiAppState::new(config);
        let hotkey = GlobalHotkeyHandle::register(&hotkey_spec);
        state.hotkey_status = hotkey.status().to_owned();
        if let Some(parsed) = hotkey.parsed() {
            state.hotkey_status = format!("{} · {}", state.hotkey_status, parsed.to_spec_string());
        }
        state.hotkey_registered = hotkey.is_registered();
        if !hotkey.is_registered() {
            tracing::warn!(status = %hotkey.status(), "global hotkey unavailable; continuing without it");
        }
        let tray = match TrayHandle::new() {
            Ok(tray) => {
                tracing::info!(
                    toggle_item = %tray.menu_ids().toggle_capsule.0,
                    "system tray initialized"
                );
                Some(tray)
            }
            Err(error) => {
                tracing::warn!(%error, "system tray unavailable; continuing without it");
                None
            }
        };
        Self {
            state,
            cmd_tx,
            update_rx,
            hotkey: Some(hotkey),
            tray,
            ctx,
            animated_height: BASE_HEIGHT,
            shutdown_sent: false,
            window_affinity_applied: false,
            window_affinity_attempts: 0,
            last_external_hwnd: initial_external_hwnd,
        }
    }

    fn set_capsule_visible(&mut self, visible: bool, ctx: &egui::Context) {
        self.state.capsule_visible = visible;
        if !visible {
            self.restore_external_focus("hide");
            clear_secret_input_buffer(ctx);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
        if visible {
            ctx.request_repaint();
        }
    }

    fn toggle_capsule(&mut self, ctx: &egui::Context) {
        let next = !self.state.capsule_visible;
        self.set_capsule_visible(next, ctx);
    }

    fn request_exit(&mut self, ctx: &egui::Context) {
        if !self.shutdown_sent {
            self.state.send_shutdown(&self.cmd_tx);
            self.shutdown_sent = true;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn handle_tray_action(&mut self, action: TrayAction, ctx: &egui::Context) {
        match action {
            TrayAction::ToggleCapsule => self.toggle_capsule(ctx),
            TrayAction::OpenSettings => {
                self.state.show_settings = true;
                self.set_capsule_visible(true, ctx);
            }
            TrayAction::SetMode(mode) => {
                let _ = self.state.switch_mode(mode, &self.cmd_tx);
            }
            TrayAction::EmergencyStop => {
                let _ = self.state.request_abort(&self.cmd_tx);
            }
            TrayAction::Quit => self.request_exit(ctx),
        }
    }

    fn refresh_external_foreground(&mut self) {
        let current_hwnd = dive_windows::foreground_window_handle();
        let current_pid = current_hwnd.and_then(dive_windows::window_process_id);
        let _ = track_external_hwnd(
            current_hwnd,
            current_pid,
            std::process::id(),
            &mut self.last_external_hwnd,
        );
    }

    fn restore_external_focus(&self, reason: &str) {
        restore_external_focus_hwnd(self.last_external_hwnd, reason);
    }

    fn poll_external_events(&mut self, ctx: &egui::Context) {
        let mut show_for_confirmation = false;
        for _ in 0..128 {
            match self.update_rx.try_recv() {
                Ok(update) => {
                    if matches!(update, UiUpdate::ConfirmationRequested { .. }) {
                        show_for_confirmation = true;
                    }
                    self.state.apply_update(update);
                }
                Err(_) => break,
            }
        }
        if show_for_confirmation && !self.state.capsule_visible {
            self.set_capsule_visible(true, ctx);
        }
        if self
            .hotkey
            .as_ref()
            .map(|hotkey| hotkey.poll_pressed())
            .unwrap_or(false)
        {
            self.toggle_capsule(ctx);
        }
        let mut tray_actions = Vec::new();
        if let Some(tray) = self.tray.as_ref() {
            while let Some(action) = tray.poll_tray_action() {
                tray_actions.push(action);
                if tray_actions.len() >= 32 {
                    break;
                }
            }
        }
        for action in tray_actions {
            self.handle_tray_action(action, ctx);
        }
    }

    fn update_animated_height(&mut self, ctx: &egui::Context) -> bool {
        let target = desired_height(&self.state).clamp(BASE_HEIGHT, MAX_HEIGHT);
        let delta = target - self.animated_height;
        if delta.abs() <= 0.5 {
            if (self.animated_height - target).abs() > 0.01 {
                self.animated_height = target;
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                    WINDOW_WIDTH,
                    self.animated_height,
                )));
            }
            return false;
        }
        self.animated_height += delta * 0.35;
        if (target - self.animated_height).abs() < 0.5 {
            self.animated_height = target;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            WINDOW_WIDTH,
            self.animated_height.max(BASE_HEIGHT),
        )));
        true
    }
}

impl eframe::App for DesktopUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.refresh_external_foreground();
        #[cfg(target_os = "windows")]
        if !self.window_affinity_applied
            && self.window_affinity_attempts < 10
            && self.state.capsule_visible
        {
            self.window_affinity_attempts = self.window_affinity_attempts.saturating_add(1);
            if try_exclude_capsule_from_capture() {
                self.window_affinity_applied = true;
            } else if self.window_affinity_attempts >= 10 {
                tracing::warn!(
                    "failed to apply WDA_EXCLUDEFROMCAPTURE to desktop UI capsule after 10 attempts; giving up"
                );
            }
        }
        self.poll_external_events(ctx);
        if !self.state.capsule_visible {
            ctx.request_repaint_after(Duration::from_millis(120));
            return;
        }

        let panel = egui::Frame::new()
            .fill(egui::Color32::from_rgba_unmultiplied(15, 17, 26, 242))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgba_unmultiplied(120, 180, 255, 72),
            ))
            .corner_radius(18.0)
            .inner_margin(egui::Margin::symmetric(10, 4))
            .outer_margin(egui::Margin::symmetric(4, 4));
        let restore_hwnd = self.last_external_hwnd;
        let mut capsule_outcome = CapsuleUiOutcome::default();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                panel.show(ui, |ui| {
                    capsule_outcome = show_capsule_with_before_action(
                        &mut self.state,
                        ui,
                        &self.cmd_tx,
                        |reason| restore_external_focus_hwnd(restore_hwnd, reason),
                    );
                });
            });
        if capsule_outcome.hidden {
            self.restore_external_focus("hide");
        }

        let animating = self.update_animated_height(ctx);
        let active = animating
            || self.state.is_busy()
            || self.state.privacy_paused
            || self.state.pending_confirmation.is_some()
            || !self.state.streaming_reply.is_empty();
        ctx.request_repaint_after(Duration::from_millis(if active { 40 } else { 120 }));
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }
}

impl Drop for DesktopUiApp {
    fn drop(&mut self) {
        if !self.shutdown_sent {
            self.state.send_shutdown(&self.cmd_tx);
            self.shutdown_sent = true;
        }
        if let Some(hotkey) = self.hotkey.as_mut() {
            hotkey.unregister();
        }
        clear_secret_input_buffer(&self.ctx);
        clear_capsule_hwnd();
    }
}

fn restore_external_focus_hwnd(hwnd: Option<isize>, reason: &str) {
    let Some(hwnd) = hwnd else {
        return;
    };
    if hwnd == 0 {
        return;
    }
    if dive_windows::window_process_id(hwnd) == Some(std::process::id()) {
        return;
    }
    match dive_windows::restore_foreground_window(hwnd) {
        Ok(true) => tracing::debug!(hwnd, reason, "restored focus to external foreground window"),
        Ok(false) => tracing::debug!(
            hwnd,
            reason,
            "external foreground window is not restorable (hidden/minimized/destroyed)"
        ),
        Err(error) => tracing::warn!(
            %error,
            hwnd,
            reason,
            "failed to restore external foreground window focus"
        ),
    }
}

/// Pure focus tracking helper: remember the latest visible foreground window
/// owned by another process; same-process handles and missing data preserve
/// the previous external handle.
pub(crate) fn track_external_hwnd(
    current_hwnd: Option<isize>,
    current_pid: Option<u32>,
    own_pid: u32,
    slot: &mut Option<isize>,
) -> bool {
    let Some(hwnd) = current_hwnd.filter(|hwnd| *hwnd != 0) else {
        return false;
    };
    let Some(pid) = current_pid.filter(|pid| *pid != 0) else {
        return false;
    };
    if pid == own_pid {
        return false;
    }
    *slot = Some(hwnd);
    true
}

/// Launch the desktop UI connected to the real live runtime host and cleanly
/// join the background runtime thread on exit.
pub fn run_live_ui(options: RunUiOptions) -> Result<()> {
    let host = RuntimeHost::spawn(options).map_err(|error| anyhow!(error))?;
    let RuntimeHost {
        launch_config,
        command_tx,
        update_rx,
        worker,
    } = host;
    let result = run_desktop_ui(launch_config, command_tx, update_rx);
    if let Some(worker) = worker {
        let _ = worker.join();
    }
    result
}

#[cfg(target_os = "windows")]
fn try_exclude_capsule_from_capture() -> bool {
    use std::ffi::c_void;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    };

    struct SearchContext {
        pid: u32,
        titled: isize,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if hwnd.0.is_null() || lparam.0 == 0 {
            return BOOL(1);
        }
        let context = unsafe { &mut *(lparam.0 as *mut SearchContext) };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != context.pid {
            return BOOL(1);
        }
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let length = unsafe { GetWindowTextLengthW(hwnd) };
        if length <= 0 {
            return BOOL(1);
        }
        let capped = usize::try_from(length).unwrap_or(0).min(256);
        let mut buffer = vec![0u16; capped + 1];
        let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) };
        let count = usize::try_from(copied.max(0)).unwrap_or(0).min(capped);
        let title = String::from_utf16_lossy(&buffer[..count]);
        if title.contains("ClawerDive") {
            context.titled = hwnd.0 as isize;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut context = SearchContext {
        pid: std::process::id(),
        titled: 0,
    };
    let _ = unsafe {
        EnumWindows(
            Some(enum_proc),
            LPARAM(&mut context as *mut SearchContext as isize),
        )
    };
    if context.titled == 0 {
        return false;
    }
    register_capsule_hwnd(context.titled);
    match unsafe {
        SetWindowDisplayAffinity(HWND(context.titled as *mut c_void), WDA_EXCLUDEFROMCAPTURE)
    } {
        Ok(()) => {
            tracing::info!(
                hwnd = context.titled,
                "desktop UI capsule excluded from screen capture (WDA_EXCLUDEFROMCAPTURE)"
            );
            true
        }
        Err(error) => {
            tracing::debug!(
                %error,
                "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) attempt failed for desktop UI capsule"
            );
            false
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn try_exclude_capsule_from_capture() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn initial_capsule_center_x() -> Option<f32> {
    use std::ffi::c_void;

    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SystemParametersInfoW, SM_CXSCREEN, SPI_GETWORKAREA,
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };

    let _ = dive_windows::win32::dpi::try_enable_per_monitor_v2_dpi();
    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let scale = dpi as f32 / 96.0;
    let mut work_area = RECT::default();
    let work_area_ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work_area as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
        && work_area.right > work_area.left
        && work_area.bottom > work_area.top;
    if work_area_ok {
        let logical_left = work_area.left as f32 / scale;
        let logical_width = (work_area.right - work_area.left) as f32 / scale;
        return Some(capsule_top_center_x(
            logical_left,
            logical_width,
            WINDOW_WIDTH,
        ));
    }
    let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    if screen_width <= 0 {
        return None;
    }
    Some(capsule_top_center_x(
        0.0,
        screen_width as f32 / scale,
        WINDOW_WIDTH,
    ))
}

/// Launch the desktop UI against bounded runtime channels. This entry point/// Launch the desktop UI against bounded runtime channels. This entry point
/// stays decoupled from `SessionEngine` so Phase 3C can wire a real backend.
pub fn run_desktop_ui(
    config: UiLaunchConfig,
    cmd_tx: SyncSender<UiCommand>,
    update_rx: Receiver<UiUpdate>,
) -> Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([WINDOW_WIDTH, BASE_HEIGHT])
        .with_min_inner_size([WINDOW_WIDTH, BASE_HEIGHT])
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_taskbar(false)
        .with_title("ClawerDive");
    #[cfg(target_os = "windows")]
    if let Some(center_x) = initial_capsule_center_x() {
        viewport = viewport.with_position([center_x, 12.0]);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    // Capture the user's pre-existing foreground window before eframe creates
    // and activates the capsule window (otherwise the first frame only sees
    // our own process).
    let mut initial_external_hwnd = None;
    let own_pid = std::process::id();
    let fg = dive_windows::foreground_window_handle();
    let fg_pid = fg.and_then(dive_windows::window_process_id);
    track_external_hwnd(fg, fg_pid, own_pid, &mut initial_external_hwnd);

    eframe::run_native(
        "ClawerDive",
        options,
        Box::new(move |cc| {
            Ok(Box::new(DesktopUiApp::new(
                cc,
                config,
                cmd_tx,
                update_rx,
                initial_external_hwnd,
            )))
        }),
    )
    .map_err(|error| anyhow!("desktop UI failed to start: {error}"))
}

/// Offline visual preview entry for `--ui-preview` (zero API/desktop actions).
pub fn run_preview_ui() -> Result<()> {
    let config = preview_launch_config();
    let (backend, channels) = MockUiBackend::new();
    let worker = backend
        .spawn_preview()
        .map_err(|error| anyhow!("failed to spawn preview backend: {error}"))?;
    let result = run_desktop_ui(config, channels.command_tx, channels.update_rx);
    // The UI drops its command sender on exit, causing the bounded preview
    // worker to disconnect and exit promptly.
    let _ = worker.join();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capsule_top_center_x_centers_and_clamps_narrow_work_areas() {
        assert!((capsule_top_center_x(0.0, 1920.0, 580.0) - 670.0).abs() < 1e-3);
        assert!((capsule_top_center_x(-1920.0, 1920.0, 580.0) + 1250.0).abs() < 1e-3);
        assert!(capsule_top_center_x(0.0, 400.0, 580.0).abs() < 1e-3);
    }

    #[test]
    fn preview_entry_configuration_is_offline_and_bounded() {
        let config = preview_launch_config();
        let (backend, channels) = MockUiBackend::new();
        assert!(channels
            .command_tx
            .try_send(UiCommand::RefreshStats)
            .is_ok());
        assert_eq!(backend.try_recv_command(), Some(UiCommand::RefreshStats));
        assert!(config.overlay_capture_excluded);
        assert_eq!(config.active_realtime, "opencode_go");
    }

    #[test]
    fn track_external_hwnd_updates_only_for_other_processes() {
        let own_pid = 100;
        let mut slot = Some(0x1111);
        assert!(!track_external_hwnd(
            Some(0x2222),
            Some(own_pid),
            own_pid,
            &mut slot
        ));
        assert_eq!(slot, Some(0x1111));

        assert!(track_external_hwnd(
            Some(0x3333),
            Some(200),
            own_pid,
            &mut slot
        ));
        assert_eq!(slot, Some(0x3333));

        assert!(!track_external_hwnd(None, Some(200), own_pid, &mut slot));
        assert_eq!(slot, Some(0x3333));
        assert!(!track_external_hwnd(Some(0x4444), None, own_pid, &mut slot));
        assert_eq!(slot, Some(0x3333));
        assert!(!track_external_hwnd(Some(0), Some(200), own_pid, &mut slot));
        assert_eq!(slot, Some(0x3333));
    }

    #[test]
    fn initial_external_hwnd_is_preserved_when_first_frame_is_own_process() {
        let initial = 0x5555isize;
        let mut slot = Some(initial);
        assert!(!track_external_hwnd(
            Some(0xAAAA),
            Some(100),
            100,
            &mut slot
        ));
        assert_eq!(slot, Some(initial));

        let mut seeded = None;
        assert!(track_external_hwnd(
            Some(0x7777),
            Some(200),
            100,
            &mut seeded
        ));
        assert_eq!(seeded, Some(0x7777));
        // First capsule frame observes our own process; seeded external handle
        // must remain intact for the first submit focus restore.
        assert!(!track_external_hwnd(
            Some(0xBBBB),
            Some(100),
            100,
            &mut seeded
        ));
        assert_eq!(seeded, Some(0x7777));
    }

    #[test]
    fn base_dimensions_match_compact_capsule_spec() {
        assert!((WINDOW_WIDTH - 580.0).abs() < f32::EPSILON);
        assert!((BASE_HEIGHT - 58.0).abs() < f32::EPSILON);
    }
}
