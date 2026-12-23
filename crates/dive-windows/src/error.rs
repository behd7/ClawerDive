use thiserror::Error;

/// Errors returned by Windows desktop automation operations.
#[derive(Debug, Error)]
pub enum WindowsError {
    /// The target window runs at a higher integrity level and cannot receive
    /// synthesized input from this process (UIPI).
    #[error("elevation required: the target window runs at a higher integrity level")]
    ElevationRequired,

    /// Monitor bounds are degenerate (zero width or height).
    #[error("invalid monitor bounds: {0}")]
    InvalidMonitorBounds(String),

    /// A normalized coordinate or coordinate scale is invalid.
    #[error("invalid normalized coordinate: {0}")]
    InvalidNormalizedCoordinate(String),

    /// The requested Windows operation is not supported yet.
    #[error("Windows desktop operation is not supported: {0}")]
    Unsupported(String),

    /// An input argument or key specification is invalid.
    #[error("invalid Windows automation input: {0}")]
    InvalidInput(String),

    /// A clipboard operation failed or timed out.
    #[error("Windows clipboard operation failed: {0}")]
    Clipboard(String),

    /// A platform call failed.
    #[error("Windows platform error: {0}")]
    Platform(String),
}
