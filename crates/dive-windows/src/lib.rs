//! Windows desktop automation isolation crate for ClawerDive.
//!
//! Pure coordinate mapping, input contracts, kill-switch logic and UIA
//! filtering run on every platform; Win32/COM/UIA/Hook implementations are
//! isolated behind `cfg(target_os = "windows")` in [`win32`].

pub mod coords;
pub mod dpapi;
pub mod error;
pub mod input;
pub mod kill_switch;
pub mod overlay;
pub mod uia;
pub mod uia_matcher;
#[cfg(target_os = "windows")]
pub mod win32;
pub mod window;

pub use coords::{
    clamp_point_to_monitor, physical_to_sendinput_absolute, MonitorRect, NormalizedBBox,
    NormalizedPoint, PhysicalPoint, VirtualDesktopRect,
};
pub use dpapi::{EncryptedSecretVault, SecretProtector};
pub use error::WindowsError;
pub use input::{
    is_extended_key, parse_hotkey_tokens, virtual_key_code, ClipboardProvider, InputController,
    MouseButton, ScrollDirection, VirtualKey,
};
pub use kill_switch::{AbortReason, KillSwitchConfig, KillSwitchTracker};
/// Cumulative clipboard lock retries (0 on non-Windows builds).
#[cfg(target_os = "windows")]
pub fn clipboard_retry_count() -> u64 {
    win32::clipboard::clipboard_retry_count()
}

/// Cumulative clipboard lock retries (0 on non-Windows builds).
#[cfg(not(target_os = "windows"))]
pub fn clipboard_retry_count() -> u64 {
    0
}

pub use overlay::{
    HighlightPrimitive, NoopOverlayController, OverlayColor, OverlayCommand, OverlayController,
    OverlayRenderList, OverlayScene, RipplePrimitive, MAX_HIGHLIGHTS, MAX_RIPPLES,
    RIPPLE_END_RADIUS, RIPPLE_START_RADIUS,
};
pub use uia::{
    is_interactive_control_type_name, is_valid_control_snapshot, uia_control_type_name,
    UiaCollector, UiaControlSnapshot, UiaProvider, UiaTreeSnapshot, UIA_MAX_DEPTH,
    UIA_MAX_ELEMENTS, UIA_TIMEOUT_MS,
};
pub use uia_matcher::{
    match_uia_control, normalize_uia_label, rank_uia_controls, UiaMatchKind, UiaMatchResult,
    DEFAULT_UIA_CONFIDENCE_THRESHOLD, UIA_APPROX_COORD_SCALE,
};
pub use window::{rank_windows, select_best_window, WindowInfo, WindowManager, WindowMatch};

#[cfg(target_os = "windows")]
pub use win32::dpapi::Win32DpapiProtector;
#[cfg(target_os = "windows")]
pub use win32::overlay::Win32Overlay;
