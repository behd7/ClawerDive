//! Win32 + Direct2D transparent click-through overlay window.
//!
//! The overlay runs on a dedicated UI thread, accepts commands through a
//! bounded channel, excludes itself from capture with
//! `WDA_EXCLUDEFROMCAPTURE`, and only keeps a 16 ms timer alive while there
//! are active animations.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows::core::{w, Result as WinResult, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, COLORREF, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow,
    TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, LWA_ALPHA, MSG,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_NCCREATE,
    WM_NCDESTROY, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::coords::VirtualDesktopRect;
use crate::error::WindowsError;
use crate::overlay::{
    HighlightPrimitive, OverlayCommand, OverlayController, OverlayRenderList, OverlayScene,
    RipplePrimitive,
};
use crate::win32::dpi::virtual_desktop_rect;

const OVERLAY_CLASS_NAME: PCWSTR = w!("ClawerDiveOverlayWindow");
const WM_OVERLAY_WAKE: u32 = WM_APP + 0x51;
const OVERLAY_TIMER_ID: usize = 1;
const FRAME_INTERVAL_MS: u32 = 16;
const COMMAND_QUEUE_CAPACITY: usize = 64;

/// RAII COM initializer for the dedicated overlay UI thread.
struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct UiState {
    scene: OverlayScene,
    command_rx: Receiver<OverlayCommand>,
    factory: ID2D1Factory,
    render_target: Option<ID2D1HwndRenderTarget>,
    hwnd: HWND,
    width: u32,
    height: u32,
    timer_active: bool,
    destroyed: bool,
    recreate_target: bool,
    started_at: Instant,
}

impl UiState {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn create_render_target(
        factory: &ID2D1Factory,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> WinResult<ID2D1HwndRenderTarget> {
        let render_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width, height },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        unsafe { factory.CreateHwndRenderTarget(&render_props, &hwnd_props) }
    }

    fn rebuild_render_target(&mut self) {
        self.recreate_target = false;
        match Self::create_render_target(&self.factory, self.hwnd, self.width, self.height) {
            Ok(target) => {
                unsafe {
                    target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                }
                self.render_target = Some(target);
            }
            Err(error) => {
                tracing::warn!(%error, "overlay render target creation failed");
                self.render_target = None;
            }
        }
    }

    fn ensure_timer(&mut self) {
        if self.timer_active || self.destroyed || self.hwnd.0.is_null() {
            return;
        }
        let timer_id =
            unsafe { SetTimer(Some(self.hwnd), OVERLAY_TIMER_ID, FRAME_INTERVAL_MS, None) };
        if timer_id == 0 {
            tracing::warn!("overlay SetTimer failed");
        } else {
            self.timer_active = true;
        }
    }

    fn stop_timer(&mut self) {
        if !self.timer_active {
            return;
        }
        self.timer_active = false;
        if !self.destroyed && !self.hwnd.0.is_null() {
            let _ = unsafe { KillTimer(Some(self.hwnd), OVERLAY_TIMER_ID) };
        }
    }

    fn render_now(&mut self) {
        if self.destroyed || self.hwnd.0.is_null() {
            return;
        }
        if self.recreate_target || self.render_target.is_none() {
            self.rebuild_render_target();
        }
        let now_ms = self.now_ms();
        let render_list = self.scene.step(now_ms);
        let active = self.scene.has_active_animations();
        let mut recreate = false;
        if let Some(target) = self.render_target.as_ref() {
            match draw_overlay(target, &render_list) {
                Ok(()) => {}
                Err(error)
                    if error.code() == windows::Win32::Foundation::D2DERR_RECREATE_TARGET =>
                {
                    recreate = true;
                }
                Err(error) => tracing::warn!(%error, "overlay draw failed"),
            }
        }
        if recreate {
            self.recreate_target = true;
            self.render_target = None;
            self.rebuild_render_target();
        }
        if active {
            self.ensure_timer();
        } else {
            self.stop_timer();
        }
    }

    fn handle_wake(&mut self) {
        if self.destroyed {
            return;
        }
        let now_ms = self.now_ms();
        let mut should_close = false;
        let mut changed = false;
        loop {
            match self.command_rx.try_recv() {
                Ok(OverlayCommand::Shutdown) => {
                    should_close = true;
                    break;
                }
                Ok(command) => {
                    self.scene.push_command(command, now_ms);
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    should_close = true;
                    break;
                }
            }
        }
        if should_close {
            self.stop_timer();
            self.destroyed = true;
            if !self.hwnd.0.is_null() {
                let _ = unsafe { DestroyWindow(self.hwnd) };
            }
        } else if changed {
            self.render_now();
        }
    }

    fn cleanup(&mut self) {
        self.stop_timer();
        if !self.destroyed && !self.hwnd.0.is_null() {
            let _ = unsafe { DestroyWindow(self.hwnd) };
            self.destroyed = true;
        }
        self.render_target = None;
    }
}

fn draw_overlay(target: &ID2D1HwndRenderTarget, render_list: &OverlayRenderList) -> WinResult<()> {
    unsafe {
        target.BeginDraw();
        let draw_result = draw_contents(target, render_list);
        let end_result = target.EndDraw(None, None);
        match draw_result {
            Err(error) => Err(error),
            Ok(()) => end_result,
        }
    }
}

unsafe fn draw_contents(
    target: &ID2D1HwndRenderTarget,
    render_list: &OverlayRenderList,
) -> WinResult<()> {
    let transparent = D2D1_COLOR_F {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
    unsafe {
        target.Clear(Some(&transparent));
        target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    }
    for ripple in &render_list.ripples {
        draw_ripple(target, *ripple)?;
    }
    for highlight in &render_list.highlights {
        draw_highlight(target, *highlight)?;
    }
    Ok(())
}

unsafe fn draw_ripple(target: &ID2D1HwndRenderTarget, ripple: RipplePrimitive) -> WinResult<()> {
    let color = D2D1_COLOR_F {
        r: ripple.color.r,
        g: ripple.color.g,
        b: ripple.color.b,
        a: ripple.alpha.clamp(0.0, 1.0),
    };
    let brush = unsafe { target.CreateSolidColorBrush(&color, None)? };
    let mut ring = D2D1_ELLIPSE::default();
    ring.point.X = ripple.x;
    ring.point.Y = ripple.y;
    ring.radiusX = ripple.radius.max(1.0);
    ring.radiusY = ripple.radius.max(1.0);
    unsafe {
        target.DrawEllipse(&ring, &brush, 3.0, None);
    }
    let mut dot = D2D1_ELLIPSE::default();
    dot.point.X = ripple.x;
    dot.point.Y = ripple.y;
    let dot_radius = (ripple.radius * 0.28).max(3.0);
    dot.radiusX = dot_radius;
    dot.radiusY = dot_radius;
    unsafe {
        target.FillEllipse(&dot, &brush);
    }
    Ok(())
}

unsafe fn draw_highlight(
    target: &ID2D1HwndRenderTarget,
    highlight: HighlightPrimitive,
) -> WinResult<()> {
    let rounded = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: highlight.x,
            top: highlight.y,
            right: highlight.x + highlight.width,
            bottom: highlight.y + highlight.height,
        },
        radiusX: 8.0,
        radiusY: 8.0,
    };

    let fill_color = D2D1_COLOR_F {
        r: highlight.color.r,
        g: highlight.color.g,
        b: highlight.color.b,
        a: (highlight.alpha * 0.22).clamp(0.0, 1.0),
    };
    let fill_brush = unsafe { target.CreateSolidColorBrush(&fill_color, None)? };
    unsafe {
        target.FillRoundedRectangle(&rounded, &fill_brush);
    }

    let stroke_color = D2D1_COLOR_F {
        r: highlight.color.r,
        g: highlight.color.g,
        b: highlight.color.b,
        a: highlight.alpha.clamp(0.0, 1.0),
    };
    let stroke_brush = unsafe { target.CreateSolidColorBrush(&stroke_color, None)? };
    let stroke_width = if highlight.is_high_risk { 4.0 } else { 3.0 };
    unsafe {
        target.DrawRoundedRectangle(&rounded, &stroke_brush, stroke_width, None);
    }
    Ok(())
}

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let create = lparam.0 as *const CREATESTRUCTW;
            if !create.is_null() {
                let state_ptr = unsafe { (*create).lpCreateParams };
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCDESTROY => {
            let _ = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_OVERLAY_WAKE => {
            if let Some(state) = unsafe { ui_state(hwnd) } {
                state.handle_wake();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == OVERLAY_TIMER_ID => {
            if let Some(state) = unsafe { ui_state(hwnd) } {
                state.render_now();
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let _ = unsafe { BeginPaint(hwnd, &mut paint) };
            let _ = unsafe { EndPaint(hwnd, &paint) };
            if let Some(state) = unsafe { ui_state(hwnd) } {
                state.render_now();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(state) = unsafe { ui_state(hwnd) } {
                state.stop_timer();
                state.destroyed = true;
            }
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(state) = unsafe { ui_state(hwnd) } {
                state.stop_timer();
                state.destroyed = true;
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn ui_state<'a>(hwnd: HWND) -> Option<&'a mut UiState> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut UiState;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &mut *ptr })
    }
}

fn setup_window(
    hwnd: HWND,
    desktop: VirtualDesktopRect,
    state: &mut UiState,
) -> Result<(), WindowsError> {
    unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }.map_err(|error| {
        WindowsError::Platform(format!("SetLayeredWindowAttributes failed: {error}"))
    })?;
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) }.map_err(|error| {
        WindowsError::Platform(format!("DwmExtendFrameIntoClientArea failed: {error}"))
    })?;
    // Security red line: never expose an overlay that capture APIs can sample.
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.map_err(|error| {
        WindowsError::Platform(format!(
            "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {error}"
        ))
    })?;
    let target = UiState::create_render_target(&state.factory, hwnd, desktop.width, desktop.height)
        .map_err(|error| {
            WindowsError::Platform(format!("CreateHwndRenderTarget failed: {error}"))
        })?;
    unsafe {
        target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    }
    state.render_target = Some(target);
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    state.render_now();
    Ok(())
}

fn ui_thread_entry(
    desktop: VirtualDesktopRect,
    command_rx: Receiver<OverlayCommand>,
    hwnd_shared: Arc<AtomicIsize>,
    excluded_shared: Arc<AtomicBool>,
    ready_tx: SyncSender<Result<(), WindowsError>>,
) {
    let init_result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok();
    if let Err(error) = init_result {
        let _ = ready_tx.send(Err(WindowsError::Platform(format!(
            "CoInitializeEx failed in overlay thread: {error}"
        ))));
        return;
    }
    let _com_guard = ComGuard;

    let factory: ID2D1Factory =
        match unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) } {
            Ok(factory) => factory,
            Err(error) => {
                let _ = ready_tx.send(Err(WindowsError::Platform(format!(
                    "D2D1CreateFactory failed: {error}"
                ))));
                return;
            }
        };

    let hmodule = match unsafe { GetModuleHandleW(PCWSTR::null()) } {
        Ok(module) => module,
        Err(error) => {
            let _ = ready_tx.send(Err(WindowsError::Platform(format!(
                "GetModuleHandleW failed: {error}"
            ))));
            return;
        }
    };
    let instance = HINSTANCE(hmodule.0);
    let class_size = match u32::try_from(std::mem::size_of::<WNDCLASSEXW>()) {
        Ok(size) => size,
        Err(_) => {
            let _ = ready_tx.send(Err(WindowsError::Platform(
                "WNDCLASSEXW size overflow".to_owned(),
            )));
            return;
        }
    };
    let window_class = WNDCLASSEXW {
        cbSize: class_size,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(overlay_wndproc),
        hInstance: instance,
        lpszClassName: OVERLAY_CLASS_NAME,
        ..Default::default()
    };
    let class_atom = unsafe { RegisterClassExW(&window_class) };
    if class_atom == 0 {
        let last_error = unsafe { GetLastError() };
        if last_error.0 != ERROR_CLASS_ALREADY_EXISTS.0 {
            let _ = ready_tx.send(Err(WindowsError::Platform(format!(
                "RegisterClassExW failed (Win32 error {})",
                last_error.0
            ))));
            return;
        }
    }

    let width = match i32::try_from(desktop.width) {
        Ok(width) => width,
        Err(_) => {
            let _ = ready_tx.send(Err(WindowsError::InvalidMonitorBounds(
                "overlay width exceeds i32 range".to_owned(),
            )));
            return;
        }
    };
    let height = match i32::try_from(desktop.height) {
        Ok(height) => height,
        Err(_) => {
            let _ = ready_tx.send(Err(WindowsError::InvalidMonitorBounds(
                "overlay height exceeds i32 range".to_owned(),
            )));
            return;
        }
    };

    let state = UiState {
        scene: OverlayScene::new(desktop),
        command_rx,
        factory,
        render_target: None,
        hwnd: HWND::default(),
        width: desktop.width,
        height: desktop.height,
        timer_active: false,
        destroyed: false,
        recreate_target: false,
        started_at: Instant::now(),
    };
    let state_ptr = Box::into_raw(Box::new(state));

    let ex_style =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    let hwnd_result = unsafe {
        CreateWindowExW(
            ex_style,
            OVERLAY_CLASS_NAME,
            PCWSTR::null(),
            WS_POPUP,
            desktop.left,
            desktop.top,
            width,
            height,
            None,
            None,
            Some(instance),
            Some(state_ptr as *const c_void),
        )
    };
    let hwnd = match hwnd_result {
        Ok(hwnd) => hwnd,
        Err(error) => {
            hwnd_shared.store(0, Ordering::Release);
            excluded_shared.store(false, Ordering::Release);
            let _ = unsafe { Box::from_raw(state_ptr) };
            let _ = ready_tx.send(Err(WindowsError::Platform(format!(
                "CreateWindowExW failed for overlay: {error}"
            ))));
            return;
        }
    };

    let setup_result = unsafe {
        let state = &mut *state_ptr;
        state.hwnd = hwnd;
        setup_window(hwnd, desktop, state)
    };
    if let Err(error) = setup_result {
        // Failed initialization must never leave a visible/capturable overlay.
        let _ = unsafe { DestroyWindow(hwnd) };
        hwnd_shared.store(0, Ordering::Release);
        excluded_shared.store(false, Ordering::Release);
        let _ = unsafe { Box::from_raw(state_ptr) };
        let _ = ready_tx.send(Err(error));
        return;
    }

    hwnd_shared.store(hwnd.0 as isize, Ordering::Release);
    excluded_shared.store(true, Ordering::Release);
    if ready_tx.send(Ok(())).is_err() {
        let _ = unsafe { DestroyWindow(hwnd) };
        hwnd_shared.store(0, Ordering::Release);
        excluded_shared.store(false, Ordering::Release);
        let _ = unsafe { Box::from_raw(state_ptr) };
        return;
    }

    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 == 0 || result.0 == -1 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    hwnd_shared.store(0, Ordering::Release);
    excluded_shared.store(false, Ordering::Release);
    let mut state = unsafe { Box::from_raw(state_ptr) };
    state.cleanup();
    drop(state);
}

/// Win32 backing for [`OverlayController`].
pub struct Win32Overlay {
    command_tx: SyncSender<OverlayCommand>,
    hwnd_value: Arc<AtomicIsize>,
    capture_excluded: Arc<AtomicBool>,
    shutdown_started: AtomicBool,
    ui_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Win32Overlay {
    /// Start the dedicated overlay UI thread and create the transparent window.
    pub fn start() -> Result<Self, WindowsError> {
        let desktop = virtual_desktop_rect()?;
        let (command_tx, command_rx) = sync_channel::<OverlayCommand>(COMMAND_QUEUE_CAPACITY);
        let (ready_tx, ready_rx) = sync_channel::<Result<(), WindowsError>>(1);
        let hwnd_value = Arc::new(AtomicIsize::new(0));
        let capture_excluded = Arc::new(AtomicBool::new(false));
        let thread_hwnd = Arc::clone(&hwnd_value);
        let thread_excluded = Arc::clone(&capture_excluded);
        let ui_thread = thread::Builder::new()
            .name("clawerdive-overlay".to_owned())
            .spawn(move || {
                ui_thread_entry(desktop, command_rx, thread_hwnd, thread_excluded, ready_tx);
            })
            .map_err(|error| {
                WindowsError::Platform(format!("failed to spawn overlay UI thread: {error}"))
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                command_tx,
                hwnd_value,
                capture_excluded,
                shutdown_started: AtomicBool::new(false),
                ui_thread: Mutex::new(Some(ui_thread)),
            }),
            Ok(Err(error)) => {
                let _ = ui_thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = ui_thread.join();
                Err(WindowsError::Platform(
                    "overlay UI thread exited before initialization".to_owned(),
                ))
            }
        }
    }

    fn wake_ui_thread(&self) -> Result<(), WindowsError> {
        let hwnd = self.hwnd_value.load(Ordering::Acquire);
        if hwnd == 0 {
            return Ok(());
        }
        unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut c_void)),
                WM_OVERLAY_WAKE,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .map_err(|error| {
            WindowsError::Platform(format!("failed to wake overlay UI thread: {error}"))
        })
    }

    /// Enqueue a command without blocking; returns an error when the bounded
    /// queue is full or the UI thread is gone.
    pub fn send(&self, command: OverlayCommand) -> Result<(), WindowsError> {
        if self.shutdown_started.load(Ordering::Acquire) {
            return Err(WindowsError::Platform(
                "overlay controller has been shut down".to_owned(),
            ));
        }
        self.command_tx
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    WindowsError::Platform("overlay command queue is full".to_owned())
                }
                TrySendError::Disconnected(_) => {
                    WindowsError::Platform("overlay UI thread channel is disconnected".to_owned())
                }
            })?;
        self.wake_ui_thread()
    }

    /// Whether the overlay window was successfully excluded from capture.
    pub fn is_capture_excluded(&self) -> bool {
        self.capture_excluded.load(Ordering::Acquire)
    }

    /// Request shutdown, close the overlay window and join the UI thread.
    pub fn shutdown(&self) {
        let first = !self.shutdown_started.swap(true, Ordering::AcqRel);
        if first {
            let _ = self.command_tx.try_send(OverlayCommand::Shutdown);
            let hwnd = self.hwnd_value.load(Ordering::Acquire);
            if hwnd != 0 {
                let raw = HWND(hwnd as *mut c_void);
                let _ = unsafe { PostMessageW(Some(raw), WM_OVERLAY_WAKE, WPARAM(0), LPARAM(0)) };
                let _ = unsafe { PostMessageW(Some(raw), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
        }
        let handle = match self.ui_thread.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.hwnd_value.store(0, Ordering::Release);
        self.capture_excluded.store(false, Ordering::Release);
    }
}

impl OverlayController for Win32Overlay {
    fn send(&self, command: OverlayCommand) -> Result<(), WindowsError> {
        Self::send(self, command)
    }

    fn is_capture_excluded(&self) -> bool {
        Self::is_capture_excluded(self)
    }

    fn shutdown(&self) {
        Self::shutdown(self);
    }
}

impl Drop for Win32Overlay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coords::{MonitorRect, PhysicalPoint};
    use crate::overlay::{NoopOverlayController, OverlayColor};
    use std::time::Duration;

    #[test]
    fn win32_overlay_starts_capture_excluded_and_shuts_down_cleanly() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Win32Overlay>();
        assert_send_sync::<NoopOverlayController>();
        let overlay = Win32Overlay::start().expect("overlay should start");
        assert!(overlay.is_capture_excluded());
        assert!(OverlayController::is_capture_excluded(&overlay));
        overlay
            .send(OverlayCommand::ShowClickRipple {
                point: PhysicalPoint { x: 120, y: 140 },
                duration_ms: 40,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
            })
            .expect("send ripple");
        overlay
            .send(OverlayCommand::ShowTargetHighlight {
                bounds: MonitorRect {
                    origin_x: 100,
                    origin_y: 100,
                    width: 160,
                    height: 60,
                },
                is_high_risk: true,
                duration_ms: 40,
            })
            .expect("send highlight");
        thread::sleep(Duration::from_millis(60));
        overlay.send(OverlayCommand::Clear).expect("send clear");
        overlay.shutdown();
        // Repeated shutdown via Drop must be a harmless no-op.
        overlay.shutdown();
        drop(overlay);

        let noop = NoopOverlayController;
        assert!(noop.is_capture_excluded());
    }
}
