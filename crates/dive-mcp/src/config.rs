use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::McpError;

/// Default budget for tools pinned into the realtime session (PLAN.md §4.2).
pub const DEFAULT_MAX_PINNED_TOOLS: usize = 16;

/// Default per-request timeout for MCP calls, in milliseconds.
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 15_000;

/// Supported MCP server transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    StreamableHttp,
    Sse,
}

impl McpTransport {
    /// Lower-case transport label used in status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::StreamableHttp => "streamable_http",
            Self::Sse => "sse",
        }
    }
}

/// Configuration of a single MCP server entry in `mcp_servers.json`.
#[derive(Clone, PartialEq, Eq, Deserialize)]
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

    /// Extra environment variables for the `stdio` subprocess.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// Extra request headers for HTTP transports.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,

    /// Per-request timeout in milliseconds (defaults to 15 seconds).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("transport", &self.transport)
            .field("pinned", &self.pinned)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("url", &self.url)
            .field("env", &redacted_map(&self.env))
            .field("headers", &redacted_map(&self.headers))
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

fn redacted_map(map: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    map.keys().map(|key| (key.as_str(), "[REDACTED]")).collect()
}

impl McpServerConfig {
    /// Validate transport-specific required fields.
    pub fn validate(&self, server_name: &str) -> Result<(), McpError> {
        if self.timeout_ms == Some(0) {
            return Err(McpError::InvalidConfig(format!(
                "server `{server_name}` timeout_ms must be greater than 0"
            )));
        }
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

    /// Resolve `${VAR}` placeholders in `env` values using `lookup`.
    pub fn resolved_env<F>(&self, lookup: &F) -> Result<BTreeMap<String, String>, McpError>
    where
        F: Fn(&str) -> Option<String>,
    {
        resolve_map_placeholders(&self.env, lookup, "env")
    }

    /// Resolve `${VAR}` placeholders in `headers` values using `lookup`.
    pub fn resolved_headers<F>(&self, lookup: &F) -> Result<BTreeMap<String, String>, McpError>
    where
        F: Fn(&str) -> Option<String>,
    {
        resolve_map_placeholders(&self.headers, lookup, "header")
    }
}

fn resolve_map_placeholders<F>(
    map: &BTreeMap<String, String>,
    lookup: &F,
    kind: &str,
) -> Result<BTreeMap<String, String>, McpError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut resolved = BTreeMap::new();
    for (key, value) in map {
        let value = resolve_placeholders(value, lookup).map_err(|error| match error {
            McpError::InvalidConfig(message) => {
                McpError::InvalidConfig(format!("{kind} `{key}`: {message}"))
            }
            other => other,
        })?;
        resolved.insert(key.clone(), value);
    }
    Ok(resolved)
}

/// Expand `${VAR}` placeholders in `value` using `lookup`.
///
/// Missing variables produce a clear [`McpError::InvalidConfig`] naming only
/// the variable (never any resolved value). Unterminated `${` sequences are
/// kept literally so arbitrary header values do not break config parsing.
pub fn resolve_placeholders<F>(value: &str, lookup: &F) -> Result<String, McpError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            output.push_str(&rest[start..]);
            return Ok(output);
        };
        let variable = &after[..end];
        if variable.trim().is_empty() {
            output.push_str(&rest[start..start + 2 + end + 1]);
        } else {
            match lookup(variable) {
                Some(resolved) => output.push_str(&resolved),
                None => {
                    return Err(McpError::InvalidConfig(format!(
                    "environment variable `{variable}` referenced by `${{{variable}}}` is not set"
                )))
                }
            }
        }
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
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

    /// Read, parse and validate an `mcp_servers.json` file from disk.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, McpError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|error| {
            McpError::Io(format!(
                "failed to read MCP config `{}`: {error}",
                path.display()
            ))
        })?;
        Self::from_json_str(&content)
    }

    /// Locate the first existing MCP config file using the documented order:
    /// `./mcp_servers.local.json`, `%APPDATA%\ClawerDive\mcp_servers.json`,
    /// then `./mcp_servers.json`.
    pub fn discover_config_path() -> Option<PathBuf> {
        let local = PathBuf::from("mcp_servers.local.json");
        if local.is_file() {
            return Some(local);
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let candidate = PathBuf::from(appdata)
                .join("ClawerDive")
                .join("mcp_servers.json");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let cwd = PathBuf::from("mcp_servers.json");
        if cwd.is_file() {
            return Some(cwd);
        }
        None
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

    #[test]
    fn new_fields_default_for_existing_configs() {
        let file = McpServersFile::from_json_str(PLAN_EXAMPLE).expect("PLAN example must parse");
        let filesystem = &file.mcp_servers["filesystem"];
        assert!(filesystem.env.is_empty());
        assert!(filesystem.headers.is_empty());
        assert_eq!(filesystem.timeout_ms, None);
    }

    #[test]
    fn parses_env_headers_and_timeout_ms() {
        let input = r#"{
            "mcpServers": {
                "srv": {
                    "transport": "streamable_http",
                    "url": "https://example.invalid/mcp",
                    "headers": {"Authorization": "Bearer tok-123", "X-Custom": "abc"},
                    "env": {"API_TOKEN": "env-secret-456"},
                    "timeout_ms": 5000
                }
            }
        }"#;
        let file = McpServersFile::from_json_str(input).expect("extended config must parse");
        let server = &file.mcp_servers["srv"];
        assert_eq!(server.headers["Authorization"], "Bearer tok-123");
        assert_eq!(server.headers["X-Custom"], "abc");
        assert_eq!(server.env["API_TOKEN"], "env-secret-456");
        assert_eq!(server.timeout_ms, Some(5000));
    }

    #[test]
    fn debug_redacts_env_and_header_values_but_keeps_keys() {
        let input = r#"{
            "mcpServers": {
                "srv": {
                    "transport": "streamable_http",
                    "url": "https://example.invalid/mcp",
                    "headers": {"Authorization": "Bearer super-secret-header-value"},
                    "env": {"API_TOKEN": "super-secret-env-value"}
                }
            }
        }"#;
        let file = McpServersFile::from_json_str(input).expect("extended config must parse");
        let debug = format!("{:?}", file.mcp_servers["srv"]);
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("Authorization"));
        assert!(debug.contains("API_TOKEN"));
        assert!(!debug.contains("super-secret-header-value"));
        assert!(!debug.contains("super-secret-env-value"));
    }

    #[test]
    fn rejects_zero_timeout_ms() {
        let input = r#"{
            "mcpServers": {
                "srv": {
                    "transport": "streamable_http",
                    "url": "https://example.invalid/mcp",
                    "timeout_ms": 0
                }
            }
        }"#;
        assert!(matches!(
            McpServersFile::from_json_str(input),
            Err(McpError::InvalidConfig(_))
        ));
    }

    #[test]
    fn resolves_placeholders_in_headers_and_env_and_reports_missing_vars() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_owned(), "Bearer ${MY_TOKEN}".to_owned());
        let mut env = BTreeMap::new();
        env.insert("KEY".to_owned(), "${MY_KEY}".to_owned());
        let config = McpServerConfig {
            transport: McpTransport::StreamableHttp,
            pinned: false,
            command: None,
            args: Vec::new(),
            url: Some("https://example.invalid/mcp".to_owned()),
            env,
            headers,
            timeout_ms: None,
        };

        let resolved_headers = config
            .resolved_headers(&|name| match name {
                "MY_TOKEN" => Some("resolved-token".to_owned()),
                _ => None,
            })
            .expect("headers resolve");
        assert_eq!(resolved_headers["Authorization"], "Bearer resolved-token");

        let resolved_env = config
            .resolved_env(&|name| match name {
                "MY_KEY" => Some("resolved-value".to_owned()),
                _ => None,
            })
            .expect("env resolves");
        assert_eq!(resolved_env["KEY"], "resolved-value");

        let error = config
            .resolved_headers(&|_| None)
            .expect_err("missing variable must fail");
        assert!(matches!(error, McpError::InvalidConfig(_)));
        assert!(error.to_string().contains("MY_TOKEN"));
    }

    #[test]
    fn resolve_placeholders_handles_plain_text_and_multiple_vars() {
        let lookup = |name: &str| match name {
            "HOST" => Some("127.0.0.1".to_owned()),
            "PORT" => Some("9000".to_owned()),
            _ => None,
        };
        assert_eq!(
            resolve_placeholders("http://${HOST}:${PORT}/mcp", &lookup).expect("resolves"),
            "http://127.0.0.1:9000/mcp"
        );
        assert_eq!(
            resolve_placeholders("plain-value", &lookup).expect("plain"),
            "plain-value"
        );
        // Unterminated placeholder stays literal.
        assert_eq!(
            resolve_placeholders("value-${unterminated", &lookup).expect("literal"),
            "value-${unterminated"
        );
    }

    #[test]
    fn load_from_file_reads_valid_config_and_reports_missing_files() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("dive-mcp-config-test-{}.json", std::process::id()));
        std::fs::write(&path, PLAN_EXAMPLE).expect("temp config writable");
        let file = McpServersFile::load_from_file(&path).expect("temp config loads");
        assert_eq!(file.mcp_servers.len(), 2);
        assert_eq!(file.pinned_count(), 1);
        let _ = std::fs::remove_file(&path);

        let missing = dir.join(format!(
            "dive-mcp-config-missing-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let error = McpServersFile::load_from_file(&missing).expect_err("missing file must fail");
        assert!(matches!(error, McpError::Io(_)));
    }
}
