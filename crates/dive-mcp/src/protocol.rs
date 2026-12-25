//! MCP JSON-RPC 2.0 protocol helpers.
//!
//! Pure message construction/parsing with no transport concerns, so the
//! stdio and Streamable HTTP clients share exactly one wire contract.

use serde_json::{json, Value};

use crate::error::{bounded_message, truncate_chars, McpError};

/// MCP protocol revision advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
/// Hard cap for Function Calling tool wire names.
pub const MAX_WIRE_NAME_LEN: usize = 64;
/// Hard cap for extracted tool text summaries.
pub const MAX_TEXT_SUMMARY_CHARS: usize = 8000;
/// Upper bound on `tools/list` cursor pages to stop runaway pagination.
pub const MAX_TOOLS_LIST_PAGES: usize = 32;

/// Descriptor of one tool exposed by a connected MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDescriptor {
    pub server_name: String,
    pub tool_name: String,
    pub wire_name: String,
    pub description: String,
    pub input_schema: Value,
    pub pinned: bool,
}

/// Parsed result of an MCP `tools/call` response.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallToolResult {
    pub content: Vec<Value>,
    pub structured_content: Option<Value>,
    pub is_error: bool,
}

impl CallToolResult {
    /// Concatenate text content items into a bounded plain-text summary.
    ///
    /// When no text items exist the structured content (if any) is rendered
    /// as compact JSON. The result never exceeds [`MAX_TEXT_SUMMARY_CHARS`].
    pub fn text_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for item in &self.content {
            let is_text = item
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "text");
            if !is_text {
                continue;
            }
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            }
        }
        let joined = if parts.is_empty() {
            match &self.structured_content {
                Some(value) => value.to_string(),
                None => String::new(),
            }
        } else {
            parts.join("\n")
        };
        truncate_chars(&joined, MAX_TEXT_SUMMARY_CHARS)
    }
}

fn sanitize_component(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "unnamed".to_owned()
    } else {
        sanitized
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Build a collision-safe, Function-Calling-compatible wire name of at most
/// [`MAX_WIRE_NAME_LEN`] characters: `mcp__<server>__<tool>`.
///
/// Characters outside `[A-Za-z0-9_-]` become `_`. Names longer than 64 chars
/// are truncated and suffixed with 8 hex digits derived from a 64-bit FNV-1a
/// hash of the full pre-truncation name, so distinct long names stay distinct.
pub fn make_wire_name(server_name: &str, tool_name: &str) -> String {
    let full = format!(
        "mcp__{}__{}",
        sanitize_component(server_name),
        sanitize_component(tool_name)
    );
    if full.len() <= MAX_WIRE_NAME_LEN {
        return full;
    }
    let hash = fnv1a_64(full.as_bytes());
    let suffix = format!("{:08x}", hash as u32);
    let keep = MAX_WIRE_NAME_LEN - suffix.len() - 1;
    let mut truncated: String = full.chars().take(keep).collect();
    truncated.push('_');
    truncated.push_str(&suffix);
    truncated
}

/// Build a JSON-RPC 2.0 request object.
pub fn build_request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

/// Build a JSON-RPC 2.0 notification (no `id`, no response expected).
pub fn build_notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

/// Parameters for the MCP `initialize` request.
pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "clawerdive", "version": "0.1.0"},
    })
}

fn protocol_error(message: impl Into<String>) -> McpError {
    McpError::Protocol(bounded_message(&message.into()))
}

/// Validate a JSON-RPC response against the expected request id and return
/// its `result`, mapping JSON-RPC error objects to [`McpError::Protocol`].
pub fn parse_jsonrpc_result(response: &Value, expected_id: u64) -> Result<Value, McpError> {
    let Some(object) = response.as_object() else {
        return Err(protocol_error("JSON-RPC response is not an object"));
    };
    match object.get("jsonrpc").and_then(Value::as_str) {
        Some("2.0") => {}
        _ => {
            return Err(protocol_error(
                "JSON-RPC response is missing `jsonrpc: \"2.0\"`",
            ))
        }
    }
    match object.get("id").and_then(Value::as_u64) {
        Some(id) if id == expected_id => {}
        Some(id) => {
            return Err(protocol_error(format!(
                "JSON-RPC response id {id} does not match request id {expected_id}"
            )))
        }
        None => return Err(protocol_error("JSON-RPC response has no numeric `id`")),
    }
    if let Some(error) = object.get("error") {
        let code = error
            .get("code")
            .map(Value::to_string)
            .unwrap_or_else(|| "unknown".to_owned());
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(protocol_error(format!("JSON-RPC error {code}: {message}")));
    }
    object
        .get("result")
        .cloned()
        .ok_or_else(|| protocol_error("JSON-RPC response is missing `result`"))
}

/// Parse a `tools/list` result into descriptors plus the optional next cursor.
pub fn parse_tools_list_result(
    server_name: &str,
    result: &Value,
) -> Result<(Vec<McpToolDescriptor>, Option<String>), McpError> {
    let Some(tools) = result.get("tools").and_then(Value::as_array) else {
        return Err(protocol_error(
            "tools/list result is missing the `tools` array",
        ));
    };
    let mut descriptors = Vec::with_capacity(tools.len());
    for tool in tools {
        let Some(name) = tool
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
        else {
            return Err(protocol_error(
                "tools/list entry is missing a non-empty `name`",
            ));
        };
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let input_schema = tool
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        descriptors.push(McpToolDescriptor {
            server_name: server_name.to_owned(),
            tool_name: name.to_owned(),
            wire_name: make_wire_name(server_name, name),
            description,
            input_schema,
            pinned: false,
        });
    }
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned);
    Ok((descriptors, next_cursor))
}

/// Parse a `tools/call` result into content, structured content and error flag.
pub fn parse_call_tool_result(result: &Value) -> Result<CallToolResult, McpError> {
    let Some(object) = result.as_object() else {
        return Err(protocol_error("tools/call result is not an object"));
    };
    let content = object
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let structured_content = object.get("structuredContent").cloned();
    let is_error = object
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(CallToolResult {
        content,
        structured_content,
        is_error,
    })
}

fn flush_sse_event(
    data_lines: &mut Vec<String>,
    messages: &mut Vec<Value>,
) -> Result<(), McpError> {
    if data_lines.is_empty() {
        return Ok(());
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|error| {
        protocol_error(format!("invalid JSON-RPC payload in SSE event: {error}"))
    })?;
    messages.push(value);
    Ok(())
}

/// Extract JSON-RPC message payloads from a `text/event-stream` body.
///
/// Handles multi-line `data:` fields, `event:`/`id:`/`retry:` lines and
/// comment lines starting with `:`.
pub fn parse_sse_jsonrpc_messages(body: &str) -> Result<Vec<Value>, McpError> {
    let mut messages = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();
    for raw_line in body.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            flush_sse_event(&mut data_lines, &mut messages)?;
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(data.to_owned());
        }
    }
    flush_sse_event(&mut data_lines, &mut messages)?;
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_wire_name_sanitizes_special_characters() {
        assert_eq!(
            make_wire_name("filesystem", "read_file"),
            "mcp__filesystem__read_file"
        );
        assert_eq!(
            make_wire_name("my server", "read:file/v2"),
            "mcp__my_server__read_file_v2"
        );
        assert_eq!(
            make_wire_name("dash-scope", "tool-1"),
            "mcp__dash-scope__tool-1"
        );
    }

    #[test]
    fn make_wire_name_truncates_overlong_names_with_stable_hash_suffix() {
        let long_server = "s".repeat(40);
        let long_tool_a = "a".repeat(60);
        let long_tool_b = format!("{}b", "a".repeat(59));
        let name_a = make_wire_name(&long_server, &long_tool_a);
        let name_b = make_wire_name(&long_server, &long_tool_b);
        assert!(name_a.len() <= MAX_WIRE_NAME_LEN);
        assert!(name_b.len() <= MAX_WIRE_NAME_LEN);
        assert_ne!(name_a, name_b, "hash suffix must prevent collisions");
        assert_eq!(name_a, make_wire_name(&long_server, &long_tool_a));
        let suffix = &name_a[name_a.len() - 8..];
        assert!(
            suffix.chars().all(|ch| ch.is_ascii_hexdigit()),
            "suffix must be 8 hex digits, got {suffix}"
        );

        let exactly_64 = {
            let server = "s".repeat(20);
            let tool = "t".repeat(64 - 5 - 20 - 2);
            make_wire_name(&server, &tool)
        };
        assert_eq!(exactly_64.len(), MAX_WIRE_NAME_LEN);
    }

    #[test]
    fn builds_initialize_request_and_initialized_notification() {
        let params = initialize_params();
        assert_eq!(params["protocolVersion"], "2025-03-26");
        assert_eq!(params["capabilities"], json!({}));
        assert_eq!(params["clientInfo"]["name"], "clawerdive");
        assert_eq!(params["clientInfo"]["version"], "0.1.0");

        let request = build_request(7, "initialize", params);
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["id"], 7);
        assert_eq!(request["method"], "initialize");

        let notification = build_notification("notifications/initialized", json!({}));
        assert_eq!(notification["jsonrpc"], "2.0");
        assert_eq!(notification["method"], "notifications/initialized");
        assert!(notification.get("id").is_none());
    }

    #[test]
    fn parse_jsonrpc_result_handles_result_error_and_id_mismatch() {
        let ok = json!({"jsonrpc": "2.0", "id": 3, "result": {"tools": []}});
        assert_eq!(
            parse_jsonrpc_result(&ok, 3).expect("valid result"),
            json!({"tools": []})
        );

        let error = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {"code": -32601, "message": "Method not found"}
        });
        let error = parse_jsonrpc_result(&error, 3).expect_err("error object must fail");
        assert!(matches!(error, McpError::Protocol(_)));
        assert!(error.to_string().contains("Method not found"));
        assert!(error.to_string().contains("-32601"));

        let mismatch = json!({"jsonrpc": "2.0", "id": 9, "result": {}});
        assert!(matches!(
            parse_jsonrpc_result(&mismatch, 3),
            Err(McpError::Protocol(_))
        ));

        assert!(
            parse_jsonrpc_result(&json!({"jsonrpc": "1.0", "id": 3, "result": {}}), 3).is_err()
        );
        assert!(parse_jsonrpc_result(&json!({"jsonrpc": "2.0", "id": 3}), 3).is_err());
        assert!(parse_jsonrpc_result(&json!("nope"), 3).is_err());
    }

    #[test]
    fn parse_sse_extracts_multiple_jsonrpc_messages() {
        let body = concat!(
            ": keep-alive comment\n",
            "\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
            "\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n",
            "\n",
        );
        let messages = parse_sse_jsonrpc_messages(body).expect("SSE parses");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["id"], 1);
        assert_eq!(messages[0]["result"]["ok"], true);
        assert_eq!(messages[1]["method"], "notifications/progress");

        // Multi-line data fields are joined with newlines per SSE rules.
        let multi = "data: {\"jsonrpc\":\"2.0\",\ndata: \"id\":2,\"result\":null}\n\n";
        let messages = parse_sse_jsonrpc_messages(multi).expect("multi-line data parses");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], 2);

        assert!(parse_sse_jsonrpc_messages("data: not-json\n\n").is_err());
    }

    #[test]
    fn parses_tools_list_with_pagination_and_descriptors() {
        let result = json!({
            "tools": [
                {"name": "read_file", "description": "Read a file", "inputSchema": {"type": "object"}},
                {"name": "ping"}
            ],
            "nextCursor": "page-2"
        });
        let (tools, next) = parse_tools_list_result("fs", &result).expect("parses");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].server_name, "fs");
        assert_eq!(tools[0].tool_name, "read_file");
        assert_eq!(tools[0].wire_name, "mcp__fs__read_file");
        assert_eq!(tools[0].description, "Read a file");
        assert_eq!(tools[0].input_schema["type"], "object");
        assert!(!tools[0].pinned);
        assert_eq!(tools[1].description, "");
        assert_eq!(tools[1].input_schema, json!({"type": "object"}));
        assert_eq!(next.as_deref(), Some("page-2"));

        let (empty, next) = parse_tools_list_result("fs", &json!({"tools": []})).expect("empty");
        assert!(empty.is_empty());
        assert_eq!(next, None);
        assert!(parse_tools_list_result("fs", &json!({})).is_err());
    }

    #[test]
    fn parses_call_tool_result_and_truncates_text_summary() {
        let result = parse_call_tool_result(&json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "text", "text": "world"},
                {"type": "image", "data": "..."}
            ],
            "structuredContent": {"a": 1},
            "isError": true
        }))
        .expect("parses");
        assert_eq!(result.content.len(), 3);
        assert_eq!(result.structured_content, Some(json!({"a": 1})));
        assert!(result.is_error);
        assert_eq!(result.text_summary(), "hello\nworld");

        let long = "x".repeat(9000);
        let big = CallToolResult {
            content: vec![json!({"type": "text", "text": long})],
            structured_content: None,
            is_error: false,
        };
        assert_eq!(big.text_summary().chars().count(), MAX_TEXT_SUMMARY_CHARS);

        let structured_only = CallToolResult {
            content: Vec::new(),
            structured_content: Some(json!({"ok": true})),
            is_error: false,
        };
        assert!(structured_only.text_summary().contains("\"ok\":true"));
    }
}
