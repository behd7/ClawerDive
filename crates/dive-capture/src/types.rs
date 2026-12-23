use crate::error::CaptureError;

/// Physical pixel bounds of a monitor in virtual desktop coordinates.
///
/// Monitors placed left of or above the primary display have negative origins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorBounds {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
}

/// Pixel layout of encoded frame data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFormat {
    /// JPEG-compressed image bytes.
    Jpeg,
    /// Uncompressed RGBA8 pixels.
    Rgba8,
    /// Uncompressed BGRA8 pixels.
    Bgra8,
}

/// A single captured screen frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    /// Physical bounds of the captured monitor.
    pub bounds: MonitorBounds,
    /// Encoding of `data`.
    pub format: FrameFormat,
    /// Capture timestamp in milliseconds since the UNIX epoch.
    pub captured_at_ms: u64,
    /// Encoded or raw pixel bytes.
    pub data: Vec<u8>,
}

/// Source of desktop frames, implemented per platform.
pub trait FrameSource {
    /// Enumerate monitors available for capture.
    fn list_monitors(&self) -> Result<Vec<MonitorBounds>, CaptureError>;

    /// Capture the latest frame from the monitor at `monitor_index`.
    fn capture_frame(&mut self, monitor_index: usize) -> Result<CapturedFrame, CaptureError>;
}
