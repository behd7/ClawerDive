//! Windows desktop automation isolation crate for ClawerDive.
//!
//! Pure coordinate mapping logic lives in [`coords`] and runs on every
//! platform; Win32/UIA implementations are isolated behind `cfg(target_os =
//! "windows")` in [`win32`].

pub mod coords;
pub mod error;
pub mod input;
pub mod uia;
#[cfg(target_os = "windows")]
pub mod win32;

pub use coords::{MonitorRect, NormalizedBBox, NormalizedPoint, PhysicalPoint};
pub use error::WindowsError;
