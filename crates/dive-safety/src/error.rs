use thiserror::Error;

/// Errors returned by the safety layer.
#[derive(Debug, Error)]
pub enum SafetyError {
    /// Evaluating a safety rule failed.
    #[error("safety evaluation failed: {0}")]
    Evaluation(String),

    /// A privacy window pattern could not be compiled into a regex.
    #[error("invalid privacy window pattern {pattern:?}: {message}")]
    InvalidPattern {
        /// The offending pattern text.
        pattern: String,
        /// Why the pattern was rejected.
        message: String,
    },
}
