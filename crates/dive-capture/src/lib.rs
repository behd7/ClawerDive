//! Screen and audio capture crate for ClawerDive.
//!
//! Platform-independent frame types, the SIMD resize/JPEG pipeline and the
//! bounded latest-frame stream live at the crate root; Windows-specific
//! capture backends are isolated behind `windows_backend`.

pub mod diff;
pub mod error;
pub mod pipeline;
pub mod smart_fps;
pub mod stream;
pub mod types;
#[cfg(target_os = "windows")]
pub mod windows_backend;
pub mod zoom;

pub use diff::{
    compute_frame_diff, FrameDiffConfig, FrameDiffResult, FrameThumbnail, THUMBNAIL_HEIGHT,
    THUMBNAIL_WIDTH,
};
pub use error::CaptureError;
pub use pipeline::{
    compute_target_dimensions, EncodeOptions, EncodedFrame, FrameProcessor, RawFrame,
};
pub use smart_fps::{FrameDecision, FrameTriggerReason, SmartFpsConfig, SmartFpsScheduler};
pub use stream::{HighResFrameCache, LatestFrameChannel, LatestFrameReceiver, LatestFrameSender};
pub use types::{CapturedFrame, FrameFormat, FrameSource, MonitorBounds};
#[cfg(target_os = "windows")]
pub use windows_backend::{BackendSelection, CaptureBackendKind, WindowsFrameSource};
pub use zoom::{
    crop_and_annotate_region, SomMark, ZoomEncodeOptions, ZoomedRegionFrame, MIN_ZOOM_CROP_SIDE,
};
