use thiserror::Error;

/// Errors returned by provider operations.
#[derive(Debug, Error)]
pub enum ProviderError {
    /// The transport connection could not be established or was lost.
    #[error("provider connection failed: {0}")]
    Connection(String),

    /// Authentication or authorization was rejected.
    #[error("provider authentication failed: {0}")]
    Authentication(String),

    /// The provider protocol message was malformed or unexpected.
    #[error("provider protocol error: {0}")]
    Protocol(String),

    /// The requested operation is not supported by this provider.
    #[error("provider operation is not supported: {0}")]
    Unsupported(String),

    /// The provider returned a response that could not be interpreted.
    #[error("provider returned an invalid response: {0}")]
    InvalidResponse(String),
}
