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
pub mod ppt;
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
    CursorPrimitive, HighlightPrimitive, NoopOverlayController, OverlayColor, OverlayCommand,
    OverlayController, OverlayRenderList, OverlayScene, RipplePrimitive, TrailDotPrimitive,
    TrailPoint, MAX_HIGHLIGHTS, MAX_RIPPLES, MAX_TRAIL_DOTS, RIPPLE_END_RADIUS,
    RIPPLE_START_RADIUS,
};
pub use ppt::{
    is_none_color, is_ppt_unavailable_error, ole_color_to_hex, parse_hex_to_ole_color, PptBridge,
    PptEditOp, PptEditOpResult, PptEditReport, PptEditRequest, PptGradientSpec, PptGradientStop,
    PptGradientStyle, PptShapeInfo, PptShapeKind, PptSlideLayout, PptSlideSnapshot, PptTextAlign,
    PptZOrder, UnsupportedPptBridge, PPT_MAX_EDIT_OPS, PPT_MAX_GRADIENT_STOPS,
    PPT_MIN_GRADIENT_STOPS, PPT_SHAPE_TEXT_MAX_CHARS,
};
pub use uia::{
    control_matches_query, filter_tree_snapshot, is_interactive_control_type_name,
    is_valid_control_snapshot, rects_intersect, uia_control_type_name, UiaCollector,
    UiaControlSnapshot, UiaInspectResult, UiaProvider, UiaQueryOptions, UiaTreeSnapshot,
    UIA_DEEP_MAX_ELEMENTS, UIA_DEEP_TIMEOUT_MS, UIA_MAX_DEPTH, UIA_MAX_ELEMENTS, UIA_TIMEOUT_MS,
};
pub use uia_matcher::{
    match_uia_control, normalize_uia_label, rank_uia_controls, UiaMatchKind, UiaMatchResult,
    DEFAULT_UIA_CONFIDENCE_THRESHOLD, UIA_APPROX_COORD_SCALE,
};
pub use window::{rank_windows, select_best_window, WindowInfo, WindowManager, WindowMatch};

/// Current physical virtual-desktop cursor position (`GetCursorPos`).
#[cfg(target_os = "windows")]
pub fn current_cursor_position() -> Result<PhysicalPoint, WindowsError> {
    win32::window::current_cursor_position()
}

/// Current physical virtual-desktop cursor position (unsupported off Windows).
#[cfg(not(target_os = "windows"))]
pub fn current_cursor_position() -> Result<PhysicalPoint, WindowsError> {
    Err(WindowsError::Unsupported(
        "GetCursorPos is only supported on Windows".to_owned(),
    ))
}

/// Current foreground top-level window handle, if any.
#[cfg(target_os = "windows")]
pub fn foreground_window_handle() -> Option<isize> {
    win32::window::foreground_window_handle()
}

/// Current foreground top-level window handle (always `None` off Windows).
#[cfg(not(target_os = "windows"))]
pub fn foreground_window_handle() -> Option<isize> {
    None
}

/// Process id owning `hwnd`, if valid.
#[cfg(target_os = "windows")]
pub fn window_process_id(hwnd: isize) -> Option<u32> {
    win32::window::window_process_id(hwnd)
}

/// Process id owning `hwnd` (always `None` off Windows).
#[cfg(not(target_os = "windows"))]
pub fn window_process_id(_hwnd: isize) -> Option<u32> {
    None
}

/// Best-effort foreground restoration for a visible non-minimized window.
#[cfg(target_os = "windows")]
pub fn restore_foreground_window(hwnd: isize) -> Result<bool, WindowsError> {
    win32::window::restore_foreground_window(hwnd)
}

/// Foreground restoration is unsupported off Windows.
#[cfg(not(target_os = "windows"))]
pub fn restore_foreground_window(_hwnd: isize) -> Result<bool, WindowsError> {
    Err(WindowsError::Unsupported(
        "foreground window restoration is only supported on Windows".to_owned(),
    ))
}

#[cfg(target_os = "windows")]
pub use win32::dpapi::Win32DpapiProtector;
#[cfg(target_os = "windows")]
pub use win32::overlay::Win32Overlay;
#[cfg(target_os = "windows")]
pub use win32::ppt::Win32PptBridge;

pub mod ocr;
pub use ocr::{
    filter_ocr_lines, match_ocr_target, normalize_cjk_text, normalize_ocr_for_match,
    rank_ocr_targets, OcrImageInput, OcrImageRef, OcrLine, OcrMatchKind, OcrMatchResult,
    OcrPageResult, OcrProvider, OcrWord, DEFAULT_OCR_CONFIDENCE_THRESHOLD,
    MAX_OCR_HINT_OVERRIDE_DISTANCE_PX,
};

#[cfg(target_os = "windows")]
pub use win32::ocr::Win32OcrProvider;
