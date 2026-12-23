use std::collections::BTreeMap;

use serde::Deserialize;

use crate::error::McpError;

/// Default budget for tools pinned into the realtime session (PLAN.md §4.2).
pub const DEFAULT_MAX_PINNED_TOOLS: usize = 16;

/// Supported MCP server transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    StreamableHttp,
    Sse,
}

/// Configuration of a single MCP server entry in `mcp_servers.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServerConfig {
    pub transport: McpTransport,

    /// Whether this server's tools are pinned into the realtime session.
    #[serde(default)]
    pub pinned: bool,

    /// Executable used by `stdio` transport.
    #[serde(default)]
    pub command: Option<String>,

    /// Arguments passed to `command` for `stdio` transport.
    #[serde(default)]
    pub args: Vec<String>,

    /// Endpoint URL used by `streamable_http` and `sse` transports.
    #[serde(default)]
    pub url: Option<String>,
}

impl McpServerConfig {
    /// Validate transport-specific required fields.
    pub fn validate(&self, server_name: &str) -> Result<(), McpError> {
        match self.transport {
            McpTransport::Stdio => match self.command.as_deref() {
                Some(command) if !command.trim().is_empty() => Ok(()),
                _ => Err(McpError::InvalidConfig(format!(
                    "server `{server_name}` uses stdio transport but has no non-empty `command`"
                ))),
            },
            McpTransport::StreamableHttp | McpTransport::Sse => match self.url.as_deref() {
                Some(url) if is_http_url(url) => Ok(()),
                Some(url) if !url.trim().is_empty() => Err(McpError::InvalidConfig(format!(
                    "server `{server_name}` has invalid `url` `{url}`: expected http:// or https://"
                ))),
                _ => Err(McpError::InvalidConfig(format!(
                    "server `{server_name}` uses HTTP-based transport but has no `url`"
                ))),
            },
        }
    }
}

/// Root document of `mcp_servers.json` (PLAN.md §7.2).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServersFile {
    #[serde(rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

impl McpServersFile {
    /// Parse and validate an `mcp_servers.json` document.
    pub fn from_json_str(input: &str) -> Result<Self, McpError> {
        let file: Self = serde_json::from_str(input)
            .map_err(|error| McpError::ConfigParse(error.to_string()))?;
        file.validate()?;
        Ok(file)
    }

    /// Validate every server entry in the document.
    pub fn validate(&self) -> Result<(), McpError> {
        for (name, server) in &self.mcp_servers {
            if name.trim().is_empty() {
                return Err(McpError::InvalidConfig(
                    "server name must not be empty".to_owned(),
                ));
            }
            server.validate(name)?;
        }
        Ok(())
    }

    /// Number of servers whose tools are pinned into the realtime session.
    pub fn pinned_count(&self) -> usize {
        self.mcp_servers
            .values()
            .filter(|server| server.pinned)
            .count()
    }
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN_EXAMPLE: &str = r#"{
        "mcpServers": {
            "filesystem": {
                "transport": "stdio",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem", "C:\\Users\\Public\\Documents"],
                "pinned": true
            },
            "custom-http-tool": {
                "transport": "streamable_http",
                "url": "http://127.0.0.1:8080/mcp",
                "pinned": false
            }
        }
    }"#;

    #[test]
    fn parses_plan_example_stdio_and_streamable_http() {
        let file = McpServersFile::from_json_str(PLAN_EXAMPLE).expect("PLAN example must parse");
        assert_eq!(file.mcp_servers.len(), 2);
        assert_eq!(file.pinned_count(), 1);

        let filesystem = &file.mcp_servers["filesystem"];
        assert_eq!(filesystem.transport, McpTransport::Stdio);
        assert_eq!(filesystem.command.as_deref(), Some("npx"));
        assert_eq!(
            filesystem.args,
            vec![
                "-y",
                "@modelcontextprotocol/server-filesystem",
                r"C:\Users\Public\Documents"
            ]
        );
        assert!(filesystem.pinned);
        assert_eq!(filesystem.url, None);

        let http = &file.mcp_servers["custom-http-tool"];
        assert_eq!(http.transport, McpTransport::StreamableHttp);
        assert_eq!(http.url.as_deref(), Some("http://127.0.0.1:8080/mcp"));
        assert!(!http.pinned);
        assert_eq!(http.command, None);
        assert!(http.args.is_empty());
    }

    #[test]
    fn parses_sse_and_defaults_pinned_to_false() {
        let input = r#"{
            "mcpServers": {
                "remote-sse": {
                    "transport": "sse",
                    "url": "https://example.invalid/sse"
                }
            }
        }"#;
        let file = McpServersFile::from_json_str(input).expect("sse config must parse");
        let server = &file.mcp_servers["remote-sse"];
        assert_eq!(server.transport, McpTransport::Sse);
        assert_eq!(server.url.as_deref(), Some("https://example.invalid/sse"));
        assert!(!server.pinned, "pinned must default to false");
        assert_eq!(file.pinned_count(), 0);
    }

    #[test]
    fn validates_transport_specific_fields() {
        let missing_stdio_command = r#"{
            "mcpServers": { "broken": { "transport": "stdio" } }
        }"#;
        assert!(matches!(
            McpServersFile::from_json_str(missing_stdio_command),
            Err(McpError::InvalidConfig(_))
        ));

        let missing_http_url = r#"{
            "mcpServers": { "broken": { "transport": "streamable_http" } }
        }"#;
        assert!(matches!(
            McpServersFile::from_json_str(missing_http_url),
            Err(McpError::InvalidConfig(_))
        ));

        let invalid_url_scheme = r#"{
            "mcpServers": { "broken": { "transport": "sse", "url": "ftp://example.invalid/sse" } }
        }"#;
        assert!(matches!(
            McpServersFile::from_json_str(invalid_url_scheme),
            Err(McpError::InvalidConfig(_))
        ));

        let unknown_transport = r#"{
            "mcpServers": { "broken": { "transport": "websocket", "url": "https://example.invalid" } }
        }"#;
        assert!(matches!(
            McpServersFile::from_json_str(unknown_transport),
            Err(McpError::ConfigParse(_))
        ));

        let malformed_json = "{ not json";
        assert!(matches!(
            McpServersFile::from_json_str(malformed_json),
            Err(McpError::ConfigParse(_))
        ));
    }

    #[test]
    fn pinned_budget_constant_matches_plan() {
        assert_eq!(DEFAULT_MAX_PINNED_TOOLS, 16);
    }
}
