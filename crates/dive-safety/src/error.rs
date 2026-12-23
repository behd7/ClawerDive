use thiserror::Error;

/// Errors returned by the safety layer.
#[derive(Debug, Error)]
pub enum SafetyError {
    /// Evaluating a safety rule failed.
    #[error("safety evaluation failed: {0}")]
    Evaluation(String),
}
