//! Screen and audio capture crate for ClawerDive.
//!
//! Platform-independent frame types, the SIMD resize/JPEG pipeline and the
//! bounded latest-frame stream live at the crate root; Windows-specific
//! capture backends are isolated behind `windows_backend`.

pub mod error;
pub mod pipeline;
pub mod stream;
pub mod types;
#[cfg(target_os = "windows")]
pub mod windows_backend;

pub use error::CaptureError;
pub use pipeline::{
    compute_target_dimensions, EncodeOptions, EncodedFrame, FrameProcessor, RawFrame,
};
pub use stream::{LatestFrameChannel, LatestFrameReceiver, LatestFrameSender};
pub use types::{CapturedFrame, FrameFormat, FrameSource, MonitorBounds};
#[cfg(target_os = "windows")]
pub use windows_backend::{BackendSelection, CaptureBackendKind, WindowsFrameSource};
