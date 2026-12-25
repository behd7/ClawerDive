use thiserror::Error;

/// Hard cap (in chars) for the final `Display` text of errors built here.
/// The longest variant prefix is well under 40 chars, so capping the inner
/// message keeps the whole rendered error within ~560 chars (< 600).
pub(crate) const MAX_ERROR_INNER_CHARS: usize = 520;

/// Cap a message to `max` chars without splitting a UTF-8 scalar.
pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

/// Replace every non-empty secret value with `[REDACTED]` and cap the length.
pub(crate) fn sanitize_error_text(text: &str, secrets: &[String]) -> String {
    let mut sanitized = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            sanitized = sanitized.replace(secret.as_str(), "[REDACTED]");
        }
    }
    truncate_chars(&sanitized, MAX_ERROR_INNER_CHARS)
}

/// Cap an already-safe message so it stays within the error display budget.
pub(crate) fn bounded_message(text: &str) -> String {
    truncate_chars(text, MAX_ERROR_INNER_CHARS)
}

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

    /// An operating-system level I/O failure (for example spawning a stdio
    /// server or reading a config file).
    #[error("MCP I/O error: {0}")]
    Io(String),

    /// The transport failed to send or receive a message.
    #[error("MCP transport error: {0}")]
    Transport(String),

    /// A JSON-RPC or MCP protocol message was malformed or reported an error.
    #[error("MCP protocol error: {0}")]
    Protocol(String),

    /// A request did not complete within the configured timeout.
    #[error("MCP request timed out: {0}")]
    Timeout(String),

    /// No connected client matches the requested server name.
    #[error("MCP server not found: {0}")]
    ServerNotFound(String),

    /// The requested tool is unknown or not currently active.
    #[error("MCP tool not found: {0}")]
    ToolNotFound(String),

    /// The remote tool call itself failed.
    #[error("MCP tool execution failed: {0}")]
    ToolExecution(String),

    /// The requested MCP operation is not supported.
    #[error("unsupported MCP operation: {0}")]
    Unsupported(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_secrets_and_caps_length() {
        let secrets = vec!["super-secret-value".to_owned()];
        let text = format!("failed with super-secret-value {}", "x".repeat(2000));
        let sanitized = sanitize_error_text(&text, &secrets);
        assert!(!sanitized.contains("super-secret-value"));
        assert!(sanitized.contains("[REDACTED]"));
        assert!(sanitized.chars().count() <= MAX_ERROR_INNER_CHARS);

        let error = McpError::Transport(sanitized);
        assert!(error.to_string().chars().count() < 600);
    }
}
