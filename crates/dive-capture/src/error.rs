use thiserror::Error;

/// Errors returned by capture operations.
#[derive(Debug, Error)]
pub enum CaptureError {
    /// A platform-specific capture error occurred.
    #[error("capture platform error: {0}")]
    Platform(String),

    /// Capture backend initialization failed.
    #[error("capture initialization failed: {0}")]
    Initialization(String),

    /// Grabbing or encoding a frame failed.
    #[error("frame capture failed: {0}")]
    FrameGrab(String),

    /// The requested capture operation is not supported.
    #[error("capture operation is not supported: {0}")]
    Unsupported(String),

    /// A capture operation exceeded its timeout.
    #[error("capture timed out: {0}")]
    Timeout(String),

    /// The desktop duplication access was lost.
    #[error("capture access lost: {0}")]
    AccessLost(String),

    /// An argument or input frame was invalid.
    #[error("invalid capture input: {0}")]
    InvalidArgument(String),

    /// The requested capture permission was denied by the OS.
    #[error("capture permission denied: {0}")]
    PermissionDenied(String),
}
