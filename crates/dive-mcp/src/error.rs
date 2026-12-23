use thiserror::Error;

/// Errors returned by MCP configuration handling and client operations.
#[derive(Debug, Error)]
pub enum McpError {
    /// The JSON document could not be parsed into the expected schema.
    #[error("invalid MCP config JSON: {0}")]
    ConfigParse(String),

    /// A parsed server entry failed semantic validation.
    #[error("invalid MCP server config: {0}")]
    InvalidConfig(String),

    /// The configured transport is not supported.
    #[error("unsupported MCP transport: {0}")]
    UnsupportedTransport(String),
}
