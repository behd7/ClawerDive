//! Loopback integration tests for `StdioMcpClient`.
//!
//! The test binary re-executes itself as a tiny fake MCP server when the
//! `DIVE_MCP_MOCK_STDIO=1` environment variable is set, so the full
//! `initialize -> notifications/initialized -> tools/list -> tools/call ->
//! shutdown` lifecycle runs across a real process boundary without any
//! Node/Python dependency.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};

use dive_mcp::{
    connect_from_config, McpError, McpServerConfig, McpServersFile, McpToolRouter, McpTransport,
    DEFAULT_MAX_PINNED_TOOLS,
};
use serde_json::{json, Value};

const MOCK_ENV: &str = "DIVE_MCP_MOCK_STDIO";
const MOCK_TEST_NAME: &str = "mock_stdio_server";

/// Fake MCP server entry point. Runs only inside the child process spawned by
/// the client tests; in the parent test run it returns immediately.
#[test]
fn mock_stdio_server() {
    if std::env::var(MOCK_ENV).ok().as_deref() != Some("1") {
        return;
    }

    // The test harness writes `test mock_stdio_server ... ` without a trailing
    // newline before invoking this function. Emit a newline first so the
    // harness progress line ends before the first JSON-RPC line.
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let _ = writeln!(out);
    let _ = out.flush();

    // Flood stderr well past any OS pipe buffer: the client must drain it in
    // the background or this server would block forever.
    let flood = "e".repeat(64 * 1024);
    let stderr = std::io::stderr();
    {
        let mut err = stderr.lock();
        let _ = writeln!(err, "{flood}");
        let _ = err.flush();
    }

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        // Notifications (no id) never get a response.
        let Some(id) = request.get("id").cloned() else {
            continue;
        };
        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "serverInfo": {"name": "mock-stdio", "version": "1.0"}
                }
            }),
            "tools/list" => {
                let cursor = request["params"]["cursor"].as_str().unwrap_or("");
                if cursor == "page-2" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"tools": [{"name": "write_note", "description": "Write a note", "inputSchema": {"type": "object"}}]}
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{"name": "read_file", "description": "Read a file from disk", "inputSchema": {"type": "object"}}],
                            "nextCursor": "page-2"
                        }
                    })
                }
            }
            "tools/call" => {
                let name = request["params"]["name"].as_str().unwrap_or("");
                // Interleave a server notification to prove the client skips
                // non-response lines/id-less messages.
                let notification = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "info", "data": "working"}
                });
                let _ = writeln!(out, "{notification}");
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{"type": "text", "text": format!("called {name}")}],
                        "isError": false
                    }
                })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"}
            }),
        };
        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}

fn mock_server_config() -> McpServerConfig {
    let exe = std::env::current_exe().expect("current test executable is available");
    let mut env = BTreeMap::new();
    env.insert(MOCK_ENV.to_owned(), "1".to_owned());
    McpServerConfig {
        transport: McpTransport::Stdio,
        pinned: true,
        command: Some(exe.to_string_lossy().to_string()),
        args: vec![
            "--exact".to_owned(),
            MOCK_TEST_NAME.to_owned(),
            "--nocapture".to_owned(),
            "--test-threads=1".to_owned(),
        ],
        url: None,
        env,
        headers: BTreeMap::new(),
        timeout_ms: Some(8000),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_client_completes_handshake_list_call_and_survives_stderr_flood() {
    let client = connect_from_config("mock_stdio", &mock_server_config())
        .await
        .expect("stdio client connects and handshakes");
    assert_eq!(client.server_name(), "mock_stdio");

    let tools = client.list_tools().await.expect("tools/list paginates");
    let names: Vec<&str> = tools.iter().map(|tool| tool.tool_name.as_str()).collect();
    assert_eq!(names, vec!["read_file", "write_note"]);
    assert_eq!(tools[0].wire_name, "mcp__mock_stdio__read_file");

    let result = client
        .call_tool("read_file", json!({"path": "a.txt"}))
        .await
        .expect("tools/call succeeds despite stderr flood and notification lines");
    assert!(!result.is_error);
    assert_eq!(result.text_summary(), "called read_file");

    client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_router_connect_all_tolerates_broken_server_and_routes_active_tools() {
    let exe = std::env::current_exe().expect("current test executable is available");
    let json_config = json!({
        "mcpServers": {
            "notes": {
                "transport": "stdio",
                "pinned": true,
                "command": exe.to_string_lossy(),
                "args": process_args(),
                "env": {MOCK_ENV: "1"},
                "timeout_ms": 8000
            },
            "broken": {
                "transport": "stdio",
                "pinned": true,
                "command": "dive-mcp-definitely-nonexistent-binary-for-test"
            }
        }
    });
    let file = McpServersFile::from_json_str(&json_config.to_string()).expect("config parses");
    let router = McpToolRouter::connect_all(&file, DEFAULT_MAX_PINNED_TOOLS).await;

    let statuses = router.statuses();
    assert_eq!(statuses.len(), 2);
    let notes = statuses
        .iter()
        .find(|status| status.name == "notes")
        .expect("notes status");
    assert!(notes.connected);
    assert_eq!(notes.transport, "stdio");
    assert_eq!(notes.tool_count, 2);
    assert!(notes.error.is_none());
    let broken = statuses
        .iter()
        .find(|status| status.name == "broken")
        .expect("broken status");
    assert!(!broken.connected);
    assert_eq!(broken.tool_count, 0);
    assert!(broken.error.is_some());

    assert_eq!(router.active_tools().len(), 2);
    let result = router
        .call_tool("mcp__notes__read_file", json!({"path": "notes.md"}))
        .await
        .expect("pinned tool is routable");
    assert_eq!(result.text_summary(), "called read_file");

    router.shutdown_all().await;
}

fn process_args() -> Vec<String> {
    vec![
        "--exact".to_owned(),
        MOCK_TEST_NAME.to_owned(),
        "--nocapture".to_owned(),
        "--test-threads=1".to_owned(),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_from_config_reports_unsupported_sse_and_invalid_stdio() {
    let sse = McpServerConfig {
        transport: McpTransport::Sse,
        pinned: false,
        command: None,
        args: Vec::new(),
        url: Some("https://example.invalid/sse".to_owned()),
        env: BTreeMap::new(),
        headers: BTreeMap::new(),
        timeout_ms: None,
    };
    let error = match connect_from_config("legacy", &sse).await {
        Ok(_) => panic!("legacy sse must be unsupported"),
        Err(error) => error,
    };
    assert!(matches!(error, McpError::Unsupported(_)));
    assert!(error.to_string().contains("sse"));

    let invalid = McpServerConfig {
        transport: McpTransport::Stdio,
        pinned: false,
        command: None,
        args: Vec::new(),
        url: None,
        env: BTreeMap::new(),
        headers: BTreeMap::new(),
        timeout_ms: None,
    };
    let error = match connect_from_config("no-command", &invalid).await {
        Ok(_) => panic!("missing command must be invalid"),
        Err(error) => error,
    };
    assert!(matches!(error, McpError::InvalidConfig(_)));
}
