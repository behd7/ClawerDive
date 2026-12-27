//! Win32 + Direct2D transparent click-through overlay window.
//!
//! The overlay runs on a dedicated UI thread, accepts commands through a
//! bounded channel, excludes itself from capture with
//! `WDA_EXCLUDEFROMCAPTURE`, and renders per-pixel alpha into a top-down
//! premultiplied BGRA DIB that is committed with `UpdateLayeredWindow`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows::core::{w, Result as WinResult, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, COLORREF, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED,
    D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Brush, ID2D1DCRenderTarget, ID2D1Factory, ID2D1PathGeometry,
    ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, SetTimer,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    UpdateLayeredWindow, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, MSG,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_TIMER, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::coords::VirtualDesktopRect;
use crate::error::WindowsError;
use crate::overlay::{
    CursorPrimitive, HighlightPrimitive, OverlayCommand, OverlayController, OverlayRenderList,
    OverlayScene, RipplePrimitive, TrailDotPrimitive, TrailPoint,
};
use crate::win32::dpi::virtual_desktop_rect;

const OVERLAY_CLASS_NAME: PCWSTR = w!("ClawerDiveOverlayWindow");
const WM_OVERLAY_WAKE: u32 = WM_APP + 0x51;
const OVERLAY_TIMER_ID: usize = 1;
const FRAME_INTERVAL_MS: u32 = 16;
const COMMAND_QUEUE_CAPACITY: usize = 64;

/// Small type-inferred Vector2 helper (windows-numerics is a transitive
/// dependency and not named directly by this crate).
macro_rules! vector2 {
    ($x:expr, $y:expr) => {{
        let mut point = D2D1_ELLIPSE::default().point;
        point.X = $x;
        point.Y = $y;
        point
    }};
}

/// RAII COM initializer for the dedicated overlay UI thread.
struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// 32-bit top-down premultiplied BGRA DIB surface bound to a memory DC.
struct DibSurface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: Option<HGDIOBJ>,
    /// Original DIB pixel buffer pointer retained for lifecycle/test checks.
    #[allow(dead_code)]
    bits: *mut u8,
    #[allow(dead_code)]
    byte_len: usize,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn new(width: u32, height: u32) -> Result<Self, WindowsError> {
        if width == 0 || height == 0 {
            return Err(WindowsError::InvalidMonitorBounds(format!(
                "overlay DIB requires non-zero size, got {width}x{height}"
            )));
        }
        let width_i32 = i32::try_from(width).map_err(|_| {
            WindowsError::InvalidMonitorBounds("overlay width exceeds i32 range".to_owned())
        })?;
        let height_i32 = i32::try_from(height).map_err(|_| {
            WindowsError::InvalidMonitorBounds("overlay height exceeds i32 range".to_owned())
        })?;
        let pixel_bytes = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| {
                WindowsError::InvalidMonitorBounds("overlay DIB byte size overflow".to_owned())
            })?;
        let header_size = u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>())
            .map_err(|_| WindowsError::Platform("BITMAPINFOHEADER size overflow".to_owned()))?;

        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.0.is_null() {
            return Err(WindowsError::Platform(
                "CreateCompatibleDC failed for overlay DIB".to_owned(),
            ));
        }

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: header_size,
                biWidth: width_i32,
                biHeight: -height_i32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: u32::try_from(pixel_bytes).unwrap_or(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = match unsafe {
            CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        } {
            Ok(bitmap) => bitmap,
            Err(error) => {
                let _ = unsafe { DeleteDC(dc) };
                return Err(WindowsError::Platform(format!(
                    "CreateDIBSection failed for overlay: {error}"
                )));
            }
        };
        if bitmap.0.is_null() || bits.is_null() {
            let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
            let _ = unsafe { DeleteDC(dc) };
            return Err(WindowsError::Platform(
                "CreateDIBSection returned a null buffer".to_owned(),
            ));
        }
        let previous = unsafe { SelectObject(dc, HGDIOBJ(bitmap.0)) };
        if previous.0.is_null() {
            let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
            let _ = unsafe { DeleteDC(dc) };
            return Err(WindowsError::Platform(
                "SelectObject failed for overlay DIB".to_owned(),
            ));
        }
        Ok(Self {
            dc,
            bitmap,
            previous: Some(previous),
            bits: bits.cast::<u8>(),
            byte_len: pixel_bytes,
            width: width_i32,
            height: height_i32,
        })
    }

    fn size(&self) -> SIZE {
        SIZE {
            cx: self.width,
            cy: self.height,
        }
    }

    fn rect(&self) -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        }
    }

    #[cfg(test)]
    fn pixels(&self) -> &[u8] {
        if self.bits.is_null() || self.byte_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.bits, self.byte_len) }
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        if !self.dc.0.is_null() {
            if let Some(previous) = self.previous.take() {
                let _ = unsafe { SelectObject(self.dc, previous) };
            }
            if !self.bitmap.0.is_null() {
                let _ = unsafe { DeleteObject(HGDIOBJ(self.bitmap.0)) };
            }
            let _ = unsafe { DeleteDC(self.dc) };
        }
    }
}

struct UiState {
    scene: OverlayScene,
    command_rx: Receiver<OverlayCommand>,
    factory: ID2D1Factory,
    render_target: Option<ID2D1DCRenderTarget>,
    surface: Option<DibSurface>,
    hwnd: HWND,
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
        surface: &DibSurface,
    ) -> Result<ID2D1DCRenderTarget, WindowsError> {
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
        let target = unsafe { factory.CreateDCRenderTarget(&render_props) }.map_err(|error| {
            WindowsError::Platform(format!("CreateDCRenderTarget failed: {error}"))
        })?;
        let rect = surface.rect();
        unsafe { target.BindDC(surface.dc, &rect) }.map_err(|error| {
            WindowsError::Platform(format!("ID2D1DCRenderTarget::BindDC failed: {error}"))
        })?;
        unsafe {
            target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
        Ok(target)
    }

    fn rebuild_render_target(&mut self) {
        self.recreate_target = false;
        let Some(surface) = self.surface.as_ref() else {
            tracing::warn!("overlay DIB surface unavailable for render target");
            self.render_target = None;
            return;
        };
        match Self::create_render_target(&self.factory, surface) {
            Ok(target) => self.render_target = Some(target),
            Err(error) => {
                tracing::warn!(%error, "overlay DC render target creation failed");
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
        if let (Some(target), Some(surface)) = (self.render_target.as_ref(), self.surface.as_ref())
        {
            match draw_overlay(&self.factory, target, &render_list) {
                Ok(()) => {
                    if let Err(error) =
                        present_layered_window(self.hwnd, self.scene.desktop(), surface)
                    {
                        tracing::warn!(%error, "overlay UpdateLayeredWindow failed");
                    }
                }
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
        let mut visual_command = false;
        loop {
            match self.command_rx.try_recv() {
                Ok(OverlayCommand::Shutdown) => {
                    should_close = true;
                    break;
                }
                Ok(command) => {
                    if !matches!(command, OverlayCommand::Clear | OverlayCommand::Shutdown) {
                        visual_command = true;
                    }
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
            if visual_command && !self.hwnd.0.is_null() {
                if let Err(error) = unsafe {
                    SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )
                } {
                    tracing::warn!(%error, "overlay SetWindowPos(HWND_TOPMOST) failed");
                }
            }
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
        self.surface = None;
    }
}

fn present_layered_window(
    hwnd: HWND,
    desktop: VirtualDesktopRect,
    surface: &DibSurface,
) -> Result<(), WindowsError> {
    let dst_pt = POINT {
        x: desktop.left,
        y: desktop.top,
    };
    let src_pt = POINT { x: 0, y: 0 };
    let size = surface.size();
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        UpdateLayeredWindow(
            hwnd,
            None,
            Some(&dst_pt),
            Some(&size),
            Some(surface.dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    }
    .map_err(|error| WindowsError::Platform(format!("UpdateLayeredWindow failed: {error}")))
}

fn draw_overlay(
    factory: &ID2D1Factory,
    target: &ID2D1DCRenderTarget,
    render_list: &OverlayRenderList,
) -> WinResult<()> {
    unsafe {
        target.BeginDraw();
        let draw_result = draw_contents(factory, target, render_list);
        let end_result = target.EndDraw(None, None);
        match draw_result {
            Err(error) => Err(error),
            Ok(()) => end_result,
        }
    }
}

unsafe fn draw_contents(
    factory: &ID2D1Factory,
    target: &ID2D1DCRenderTarget,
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
    if !render_list.trail_path.is_empty() {
        draw_trail_path(target, &render_list.trail_path)?;
    } else {
        for dot in &render_list.trail {
            draw_trail_dot(target, *dot)?;
        }
    }
    for highlight in &render_list.highlights {
        draw_highlight(target, *highlight)?;
    }
    for ripple in &render_list.ripples {
        draw_ripple(target, *ripple)?;
    }
    if let Some(cursor) = render_list.cursor {
        draw_cursor(factory, target, cursor)?;
    }
    Ok(())
}

unsafe fn fill_circle(
    target: &ID2D1DCRenderTarget,
    x: f32,
    y: f32,
    radius: f32,
    color: D2D1_COLOR_F,
) -> WinResult<()> {
    let brush = unsafe { target.CreateSolidColorBrush(&color, None)? };
    let mut ellipse = D2D1_ELLIPSE::default();
    ellipse.point.X = x;
    ellipse.point.Y = y;
    let radius = radius.max(0.75);
    ellipse.radiusX = radius;
    ellipse.radiusY = radius;
    unsafe {
        target.FillEllipse(&ellipse, &brush);
    }
    Ok(())
}

unsafe fn stroke_circle(
    target: &ID2D1DCRenderTarget,
    x: f32,
    y: f32,
    radius: f32,
    width: f32,
    color: D2D1_COLOR_F,
) -> WinResult<()> {
    let brush = unsafe { target.CreateSolidColorBrush(&color, None)? };
    let mut ellipse = D2D1_ELLIPSE::default();
    ellipse.point.X = x;
    ellipse.point.Y = y;
    let radius = radius.max(1.0);
    ellipse.radiusX = radius;
    ellipse.radiusY = radius;
    unsafe {
        target.DrawEllipse(&ellipse, &brush, width, None::<&ID2D1StrokeStyle>);
    }
    Ok(())
}

unsafe fn draw_trail_path(target: &ID2D1DCRenderTarget, path: &[TrailPoint]) -> WinResult<()> {
    if path.is_empty() {
        return Ok(());
    }
    // Continuous three-layer comet streak: dark contrast underlay for white
    // pages, neon electric cyan-blue band, and bright core highlight line.
    for pair in path.windows(2) {
        let p0 = pair[0];
        let p1 = pair[1];
        let seg_alpha = ((p0.alpha + p1.alpha) * 0.5).clamp(0.0, 1.0);
        if seg_alpha <= 0.001 {
            continue;
        }
        let start = vector2!(p0.x, p0.y);
        let end = vector2!(p1.x, p1.y);
        let shadow_color = D2D1_COLOR_F {
            r: 0.04,
            g: 0.12,
            b: 0.28,
            a: (0.38 * seg_alpha).clamp(0.0, 1.0),
        };
        let shadow_brush = unsafe { target.CreateSolidColorBrush(&shadow_color, None)? };
        unsafe {
            target.DrawLine(start, end, &shadow_brush, 12.0, None::<&ID2D1StrokeStyle>);
        }
        let neon_color = D2D1_COLOR_F {
            r: 0.08,
            g: 0.72,
            b: 1.0,
            a: (0.55 * seg_alpha).clamp(0.0, 1.0),
        };
        let neon_brush = unsafe { target.CreateSolidColorBrush(&neon_color, None)? };
        unsafe {
            target.DrawLine(start, end, &neon_brush, 8.0, None::<&ID2D1StrokeStyle>);
        }
        let core_color = D2D1_COLOR_F {
            r: 0.78,
            g: 0.97,
            b: 1.0,
            a: (0.95 * seg_alpha).clamp(0.0, 1.0),
        };
        let core_brush = unsafe { target.CreateSolidColorBrush(&core_color, None)? };
        unsafe {
            target.DrawLine(start, end, &core_brush, 3.2, None::<&ID2D1StrokeStyle>);
        }
    }
    let last_index = path.len().saturating_sub(1).max(1) as f32;
    for (index, point) in path.iter().enumerate() {
        let alpha = point.alpha.clamp(0.0, 1.0);
        if alpha <= 0.001 {
            continue;
        }
        // Rounded joins make the polyline read as one smooth glowing tube.
        fill_circle(
            target,
            point.x,
            point.y,
            6.0,
            D2D1_COLOR_F {
                r: 0.04,
                g: 0.12,
                b: 0.28,
                a: (0.38 * alpha).clamp(0.0, 1.0),
            },
        )?;
        fill_circle(
            target,
            point.x,
            point.y,
            4.0,
            D2D1_COLOR_F {
                r: 0.08,
                g: 0.72,
                b: 1.0,
                a: (0.55 * alpha).clamp(0.0, 1.0),
            },
        )?;
        fill_circle(
            target,
            point.x,
            point.y,
            1.6,
            D2D1_COLOR_F {
                r: 0.78,
                g: 0.97,
                b: 1.0,
                a: (0.95 * alpha).clamp(0.0, 1.0),
            },
        )?;

        // Tapered high-saturation electric violet-cyan tail dots with outer
        // glow; radius/alpha grow smoothly toward the cursor tip.
        let frac = (index as f32 / last_index).clamp(0.0, 1.0);
        let mix = |start: f32, end: f32| start + (end - start) * frac;
        fill_circle(
            target,
            point.x,
            point.y,
            (point.radius * 1.9).max(1.5),
            D2D1_COLOR_F {
                r: mix(0.55, 0.16),
                g: mix(0.32, 0.80),
                b: 1.0,
                a: (alpha * 0.35).clamp(0.0, 1.0),
            },
        )?;
        fill_circle(
            target,
            point.x,
            point.y,
            point.radius.max(0.8),
            D2D1_COLOR_F {
                r: mix(0.58, 0.10),
                g: mix(0.36, 0.86),
                b: 1.0,
                a: (0.86 * alpha).clamp(0.0, 1.0),
            },
        )?;
        fill_circle(
            target,
            point.x,
            point.y,
            (point.radius * 0.42).max(0.6),
            D2D1_COLOR_F {
                r: 0.82,
                g: 0.98,
                b: 1.0,
                a: (0.95 * alpha).clamp(0.0, 1.0),
            },
        )?;
    }
    if let Some(start_anchor) = path.first() {
        let base_alpha = start_anchor.alpha.clamp(0.0, 1.0);
        if base_alpha > 0.001 {
            let anchor_alpha = (base_alpha * 2.4).clamp(0.0, 0.95);
            fill_circle(
                target,
                start_anchor.x,
                start_anchor.y,
                10.0,
                D2D1_COLOR_F {
                    r: 0.30,
                    g: 0.62,
                    b: 1.0,
                    a: anchor_alpha * 0.38,
                },
            )?;
            fill_circle(
                target,
                start_anchor.x,
                start_anchor.y,
                5.0,
                D2D1_COLOR_F {
                    r: 0.55,
                    g: 0.92,
                    b: 1.0,
                    a: anchor_alpha,
                },
            )?;
            fill_circle(
                target,
                start_anchor.x,
                start_anchor.y,
                2.2,
                D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: anchor_alpha,
                },
            )?;
        }
    }
    Ok(())
}

unsafe fn draw_trail_dot(target: &ID2D1DCRenderTarget, dot: TrailDotPrimitive) -> WinResult<()> {
    let alpha = dot.alpha.clamp(0.0, 1.0);
    if alpha <= 0.001 {
        return Ok(());
    }
    let glow_color = D2D1_COLOR_F {
        r: 0.12,
        g: 0.68,
        b: 1.0,
        a: (alpha * 0.28).clamp(0.0, 1.0),
    };
    let glow_brush = unsafe { target.CreateSolidColorBrush(&glow_color, None)? };
    let mut glow = D2D1_ELLIPSE::default();
    glow.point.X = dot.x;
    glow.point.Y = dot.y;
    let glow_radius = (dot.radius * 1.7).max(1.0);
    glow.radiusX = glow_radius;
    glow.radiusY = glow_radius;
    unsafe {
        target.FillEllipse(&glow, &glow_brush);
    }
    let core_color = D2D1_COLOR_F {
        r: 0.35,
        g: 0.88,
        b: 1.0,
        a: alpha,
    };
    let core_brush = unsafe { target.CreateSolidColorBrush(&core_color, None)? };
    let mut core = D2D1_ELLIPSE::default();
    core.point.X = dot.x;
    core.point.Y = dot.y;
    let core_radius = dot.radius.max(0.8);
    core.radiusX = core_radius;
    core.radiusY = core_radius;
    unsafe {
        target.FillEllipse(&core, &core_brush);
    }
    Ok(())
}

unsafe fn draw_ripple(target: &ID2D1DCRenderTarget, ripple: RipplePrimitive) -> WinResult<()> {
    let alpha = ripple.alpha.clamp(0.0, 1.0);
    if alpha <= 0.001 {
        return Ok(());
    }
    let radius = ripple.radius.max(1.0);
    // Dark contrast halo behind the bright outer ring so ripples pop on white
    // web pages and dark windows alike.
    stroke_circle(
        target,
        ripple.x,
        ripple.y,
        radius,
        7.0,
        D2D1_COLOR_F {
            r: 0.04,
            g: 0.12,
            b: 0.28,
            a: (alpha * 0.42).clamp(0.0, 1.0),
        },
    )?;
    // Inner pale glow fill.
    let glow_radius = (radius * 0.58).max(2.0);
    fill_circle(
        target,
        ripple.x,
        ripple.y,
        glow_radius,
        D2D1_COLOR_F {
            r: ripple.color.r,
            g: ripple.color.g,
            b: ripple.color.b,
            a: (alpha * 0.16).clamp(0.0, 1.0),
        },
    )?;
    // Outer double-ring highlight: 4.5px bright cyan-blue outer ring.
    stroke_circle(
        target,
        ripple.x,
        ripple.y,
        radius,
        4.5,
        D2D1_COLOR_F {
            r: ripple.color.r,
            g: ripple.color.g,
            b: ripple.color.b,
            a: alpha,
        },
    )?;
    // Inner companion ring.
    let inner_ring_radius = (radius * 0.56).max(3.0);
    stroke_circle(
        target,
        ripple.x,
        ripple.y,
        inner_ring_radius,
        2.2,
        D2D1_COLOR_F {
            r: 0.55,
            g: 0.95,
            b: 1.0,
            a: (alpha * 0.72).clamp(0.0, 1.0),
        },
    )?;
    // Bright center dot.
    let dot_radius = (radius * 0.18).max(3.0);
    fill_circle(
        target,
        ripple.x,
        ripple.y,
        dot_radius,
        D2D1_COLOR_F {
            r: 0.78,
            g: 0.97,
            b: 1.0,
            a: alpha,
        },
    )?;
    Ok(())
}

unsafe fn draw_highlight(
    target: &ID2D1DCRenderTarget,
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
        target.DrawRoundedRectangle(
            &rounded,
            &stroke_brush,
            stroke_width,
            None::<&ID2D1StrokeStyle>,
        );
    }
    Ok(())
}

unsafe fn build_cursor_geometry(
    factory: &ID2D1Factory,
    tip_x: f32,
    tip_y: f32,
) -> WinResult<ID2D1PathGeometry> {
    let geometry = unsafe { factory.CreatePathGeometry() }?;
    let sink = unsafe { geometry.Open() }?;
    let tip = vector2!(tip_x, tip_y);
    // ~34 x 48 physical-pixel arrow with the tip anchored exactly at the
    // target point (large enough to stay clear of the OS cursor).
    let points = [
        vector2!(tip_x, tip_y + 42.0),
        vector2!(tip_x + 11.0, tip_y + 33.0),
        vector2!(tip_x + 17.0, tip_y + 48.0),
        vector2!(tip_x + 26.0, tip_y + 45.0),
        vector2!(tip_x + 19.0, tip_y + 31.0),
        vector2!(tip_x + 34.0, tip_y + 31.0),
    ];
    unsafe {
        sink.BeginFigure(tip, D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLines(&points);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
    }
    Ok(geometry)
}

unsafe fn draw_cursor(
    factory: &ID2D1Factory,
    target: &ID2D1DCRenderTarget,
    cursor: CursorPrimitive,
) -> WinResult<()> {
    let alpha = cursor.alpha.clamp(0.0, 1.0);
    if alpha <= 0.001 {
        return Ok(());
    }
    let geometry = unsafe { build_cursor_geometry(factory, cursor.x, cursor.y) }?;

    // 1) Outer 10px electric cyan-blue neon halo.
    let glow_color = D2D1_COLOR_F {
        r: 0.10,
        g: 0.75,
        b: 1.0,
        a: (alpha * 0.30).clamp(0.0, 1.0),
    };
    let glow_brush = unsafe { target.CreateSolidColorBrush(&glow_color, None)? };
    unsafe {
        target.DrawGeometry(&geometry, &glow_brush, 10.0, None::<&ID2D1StrokeStyle>);
    }

    // 2) High-contrast deep navy outer outline.
    let outline_color = D2D1_COLOR_F {
        r: 0.05,
        g: 0.10,
        b: 0.22,
        a: alpha,
    };
    let outline_brush = unsafe { target.CreateSolidColorBrush(&outline_color, None)? };
    unsafe {
        target.DrawGeometry(&geometry, &outline_brush, 4.5, None::<&ID2D1StrokeStyle>);
    }

    // 3) Bright electric cyan-blue body fill.
    let fill_color = D2D1_COLOR_F {
        r: 0.06,
        g: 0.76,
        b: 1.0,
        a: alpha,
    };
    let fill_brush = unsafe { target.CreateSolidColorBrush(&fill_color, None)? };
    unsafe {
        target.FillGeometry(&geometry, &fill_brush, None::<&ID2D1Brush>);
    }

    // 4) Crisp pure-white inner stroke.
    let inner_color = D2D1_COLOR_F {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: alpha,
    };
    let inner_brush = unsafe { target.CreateSolidColorBrush(&inner_color, None)? };
    unsafe {
        target.DrawGeometry(&geometry, &inner_brush, 2.0, None::<&ID2D1StrokeStyle>);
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
    let surface = DibSurface::new(desktop.width, desktop.height)?;
    let target = UiState::create_render_target(&state.factory, &surface)?;
    state.render_target = Some(target);
    state.surface = Some(surface);
    // 1) Commit a fully transparent 0-alpha layered surface while hidden.
    state.render_now();
    // 2) Show without activating once the layered surface is registered.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    // 3) Security red line: immediately exclude from capture after the window
    // is displayed; any failure destroys the window before surfacing an error.
    if let Err(error) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(WindowsError::Platform(format!(
            "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {error}"
        )));
    }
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
        surface: None,
        hwnd: HWND::default(),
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
    use crate::overlay::{
        CursorPrimitive, NoopOverlayController, OverlayColor, RipplePrimitive, TrailDotPrimitive,
        TrailPoint,
    };
    use std::time::Duration;

    fn region_has_visible_pixel(
        pixels: &[u8],
        width: usize,
        height: usize,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
    ) -> bool {
        let max_x = x1.min(width);
        let max_y = y1.min(height);
        for y in y0..max_y {
            for x in x0..max_x {
                let idx = (y * width + x) * 4;
                if idx + 3 < pixels.len() && pixels[idx + 3] != 0 {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn offscreen_dc_render_target_draws_pixels_and_clear_resets_all_zero() {
        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D1 factory");
        let surface = DibSurface::new(320, 240).expect("DIB surface");
        let target = UiState::create_render_target(&factory, &surface).expect("DC render target");
        let list = OverlayRenderList {
            ripples: vec![RipplePrimitive {
                x: 180.0,
                y: 120.0,
                radius: 24.0,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
                alpha: 0.95,
            }],
            highlights: vec![],
            cursor: Some(CursorPrimitive {
                x: 100.0,
                y: 100.0,
                alpha: 1.0,
            }),
            trail: vec![TrailDotPrimitive {
                x: 130.0,
                y: 112.0,
                radius: 2.8,
                alpha: 0.5,
            }],
            trail_path: vec![
                TrailPoint {
                    x: 108.0,
                    y: 102.0,
                    radius: 2.5,
                    alpha: 0.25,
                },
                TrailPoint {
                    x: 120.0,
                    y: 110.0,
                    radius: 5.5,
                    alpha: 0.6,
                },
                TrailPoint {
                    x: 132.0,
                    y: 118.0,
                    radius: 8.5,
                    alpha: 0.92,
                },
            ],
        };
        draw_overlay(&factory, &target, &list).expect("draw overlay frame");
        let pixels = surface.pixels();
        assert_eq!(pixels.len(), 320 * 240 * 4);
        assert!(
            region_has_visible_pixel(pixels, 320, 240, 94, 94, 142, 158),
            "virtual cursor arrow should produce visible premultiplied pixels"
        );
        assert!(
            region_has_visible_pixel(pixels, 320, 240, 148, 88, 214, 154),
            "double-ring click ripple should produce visible premultiplied pixels"
        );
        assert!(
            region_has_visible_pixel(pixels, 320, 240, 104, 100, 138, 124),
            "continuous trail path should produce visible premultiplied pixels"
        );
        assert!(
            region_has_visible_pixel(pixels, 320, 240, 122, 104, 138, 120),
            "comet trail dots should produce visible premultiplied pixels"
        );

        draw_overlay(&factory, &target, &OverlayRenderList::default())
            .expect("clear overlay frame");
        assert!(
            surface.pixels().iter().all(|&byte| byte == 0),
            "transparent clear frame must zero all DIB bytes"
        );
    }

    #[test]
    fn win32_overlay_starts_capture_excluded_and_shuts_down_cleanly() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Win32Overlay>();
        assert_send_sync::<NoopOverlayController>();
        let overlay = Win32Overlay::start().expect("overlay should start");
        assert!(overlay.is_capture_excluded());
        assert!(OverlayController::is_capture_excluded(&overlay));
        overlay
            .send(OverlayCommand::MoveCursor {
                from: Some(PhysicalPoint { x: 80, y: 80 }),
                to: PhysicalPoint { x: 200, y: 180 },
                duration_ms: 40,
                hold_ms: 40,
            })
            .expect("send cursor");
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
