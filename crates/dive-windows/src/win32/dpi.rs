//! Per-Monitor V2 DPI awareness and virtual-desktop metrics.

use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::coords::VirtualDesktopRect;
use crate::error::WindowsError;

/// Enable Per-Monitor V2 DPI awareness for this process.
///
/// `E_ACCESSDENIED` means awareness was already set for the process and is
/// treated as success.
pub fn try_enable_per_monitor_v2_dpi() -> Result<(), WindowsError> {
    match unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == E_ACCESSDENIED => Ok(()),
        Err(error) => Err(WindowsError::Platform(format!(
            "failed to enable Per-Monitor V2 DPI awareness: {error}"
        ))),
    }
}

/// Physical pixel rectangle of the whole virtual desktop.
pub fn virtual_desktop_rect() -> Result<VirtualDesktopRect, WindowsError> {
    let left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return Err(WindowsError::InvalidMonitorBounds(format!(
            "virtual desktop size is invalid: {width}x{height}"
        )));
    }
    let width = u32::try_from(width).map_err(|_| {
        WindowsError::InvalidMonitorBounds(format!("virtual desktop width overflow: {width}"))
    })?;
    let height = u32::try_from(height).map_err(|_| {
        WindowsError::InvalidMonitorBounds(format!("virtual desktop height overflow: {height}"))
    })?;
    Ok(VirtualDesktopRect {
        left,
        top,
        width,
        height,
    })
}
