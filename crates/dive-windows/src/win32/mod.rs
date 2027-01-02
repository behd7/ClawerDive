//! Windows-specific implementations for `dive-windows`.
//!
//! All Win32/COM/UIA/hook code in this crate lives under this module and is
//! compiled only on `#[cfg(target_os = "windows")]`.

pub mod clipboard;
pub mod dpapi;
pub mod dpi;
pub mod hook;
pub mod input;
pub mod overlay;
pub mod uia;
pub mod uipi;
pub mod window;

pub mod ocr;
pub mod ppt;
