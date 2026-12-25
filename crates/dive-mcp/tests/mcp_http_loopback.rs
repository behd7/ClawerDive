//! Loopback integration tests for `StreamableHttpMcpClient`.
//!
//! All traffic targets a `127.0.0.1` mock HTTP server; no external network
//! or external process is involved.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dive_mcp::{connect_from_config, McpError, McpServerConfig, McpTransport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const SECRET_HEADER_VALUE: &str = "Bearer super-secret-header-token-abc";
const TRACE_HEADER_VALUE: &str = "trace-value-123";

struct CapturedRequest {
    head: String,
    body: String,
}

struct MockResponse {
    status: &'static str,
    headers: Vec<(String, String)>,
    body: String,
    delay: Duration,
}

impl MockResponse {
    fn json(status: &'static str, body: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_string(&body).expect("serialize mock body"),
            delay: Duration::ZERO,
        }
    }

    fn empty(status: &'static str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
            delay: Duration::ZERO,
        }
    }

    fn sse(body: String) -> Self {
        Self {
            status: "200 OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "text/event-stream; charset=utf-8".to_owned(),
            )],
            body,
            delay: Duration::ZERO,
        }
    }

    fn raw(status: &'static str, body: String) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
            delay: Duration::ZERO,
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    loop {
        let read = stream.read(&mut temp).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&temp[..read]);
        let Some(header_end) = find_header_end(&buffer) else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if key.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let read = stream.read(&mut temp).await.ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&temp[..read]);
        }
        let body_end = (body_start + content_length).min(buffer.len());
        let body = String::from_utf8_lossy(&buffer[body_start..body_end]).to_string();
        return Some(CapturedRequest { head, body });
    }
}

async fn write_response(stream: &mut TcpStream, response: &MockResponse) {
    let mut header = format!("HTTP/1.1 {}\r\n", response.status);
    for (name, value) in &response.headers {
        header.push_str(&format!("{name}: {value}\r\n"));
    }
    header.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        response.body.len()
    ));
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(response.body.as_bytes()).await;
    let _ = stream.flush().await;
}

type Handler = Arc<dyn Fn(&Value) -> MockResponse + Send + Sync>;

async fn spawn_mock_server<F>(handler: F) -> (u16, mpsc::Receiver<CapturedRequest>)
where
    F: Fn(&Value) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("local addr").port();
    let (request_tx, request_rx) = mpsc::channel::<CapturedRequest>(32);
    let handler: Handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let request_tx = request_tx.clone();
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                let parsed = serde_json::from_str::<Value>(&request.body).unwrap_or(Value::Null);
                let response = handler(&parsed);
                let _ = request_tx.send(request).await;
                if !response.delay.is_zero() {
                    tokio::time::sleep(response.delay).await;
                }
                write_response(&mut stream, &response).await;
            });
        }
    });
    (port, request_rx)
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim().to_owned())
        } else {
            None
        }
    })
}

async fn connect_error(server: &str, config: &McpServerConfig) -> McpError {
    match connect_from_config(server, config).await {
        Ok(_) => panic!("connection unexpectedly succeeded"),
        Err(error) => error,
    }
}

fn http_config(port: u16, timeout_ms: Option<u64>) -> McpServerConfig {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), SECRET_HEADER_VALUE.to_owned());
    headers.insert("X-Trace".to_owned(), TRACE_HEADER_VALUE.to_owned());
    McpServerConfig {
        transport: McpTransport::StreamableHttp,
        pinned: false,
        command: None,
        args: Vec::new(),
        url: Some(format!("http://127.0.0.1:{port}/mcp")),
        env: BTreeMap::new(),
        headers,
        timeout_ms,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_handshake_session_pagination_and_sse() {
    let (port, mut requests) = spawn_mock_server(|body| {
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => MockResponse::json(
                "200 OK",
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "serverInfo": {"name": "mock-http", "version": "1.0"}
                    }
                }),
            )
            .with_header("mcp-session-id", "sess-http-test-1"),
            "notifications/initialized" => {
                MockResponse::empty("202 Accepted").with_header("mcp-session-id", "sess-http-test-1")
            }
            "tools/list" => {
                let cursor = body["params"]["cursor"].as_str().unwrap_or("");
                if cursor == "page-2" {
                    MockResponse::json(
                        "200 OK",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"tools": [{"name": "write_note", "description": "Write a note", "inputSchema": {"type": "object"}}]}
                        }),
                    )
                } else {
                    MockResponse::json(
                        "200 OK",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{"name": "read_file", "description": "Read a file", "inputSchema": {"type": "object"}}],
                                "nextCursor": "page-2"
                            }
                        }),
                    )
                }
            }
            "tools/call" => {
                let name = body["params"]["name"].as_str().unwrap_or("").to_owned();
                let args = body["params"]["arguments"].clone();
                let progress = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}});
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{"type": "text", "text": format!("called {name} with {args}")}],
                        "isError": false
                    }
                });
                MockResponse::sse(format!(
                    "event: message\ndata: {progress}\n\nevent: message\ndata: {response}\n\n"
                ))
            }
            _ => MockResponse::json(
                "200 OK",
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
            ),
        }
    })
    .await;

    let client = connect_from_config("mock_http", &http_config(port, Some(5000)))
        .await
        .expect("connect performs initialize handshake");
    assert_eq!(client.server_name(), "mock_http");

    let tools = client.list_tools().await.expect("tools/list paginates");
    let names: Vec<&str> = tools.iter().map(|tool| tool.tool_name.as_str()).collect();
    assert_eq!(names, vec!["read_file", "write_note"]);
    assert_eq!(tools[0].wire_name, "mcp__mock_http__read_file");

    let result = client
        .call_tool("read_file", json!({"path": "a.txt"}))
        .await
        .expect("tools/call over SSE response");
    assert!(!result.is_error);
    assert!(result.text_summary().contains("called read_file"));
    assert!(result.text_summary().contains("a.txt"));
    client.shutdown().await;

    let mut captured = Vec::new();
    while let Ok(request) = requests.try_recv() {
        captured.push(request);
    }
    assert_eq!(
        captured.len(),
        5,
        "initialize, initialized, 2x tools/list, tools/call"
    );

    for request in &captured {
        assert_eq!(
            header_value(&request.head, "authorization").as_deref(),
            Some(SECRET_HEADER_VALUE)
        );
        assert_eq!(
            header_value(&request.head, "x-trace").as_deref(),
            Some(TRACE_HEADER_VALUE)
        );
        assert_eq!(
            header_value(&request.head, "content-type").as_deref(),
            Some("application/json")
        );
        let accept = header_value(&request.head, "accept").expect("accept header");
        assert!(accept.contains("application/json"));
        assert!(accept.contains("text/event-stream"));
    }
    assert_eq!(
        header_value(&captured[0].head, "mcp-session-id"),
        None,
        "initialize must not send a session id"
    );
    for request in &captured[1..] {
        assert_eq!(
            header_value(&request.head, "mcp-session-id").as_deref(),
            Some("sess-http-test-1"),
            "session id must be echoed on every subsequent request"
        );
    }

    let bodies: Vec<Value> = captured
        .iter()
        .map(|request| serde_json::from_str(&request.body).expect("JSON request body"))
        .collect();
    assert_eq!(bodies[0]["method"], "initialize");
    assert_eq!(bodies[0]["params"]["protocolVersion"], "2025-03-26");
    assert_eq!(bodies[1]["method"], "notifications/initialized");
    assert!(bodies[1].get("id").is_none());
    assert_eq!(bodies[2]["method"], "tools/list");
    assert!(bodies[2]["params"].get("cursor").is_none());
    assert_eq!(bodies[3]["params"]["cursor"], "page-2");
    assert_eq!(bodies[4]["method"], "tools/call");
    assert_eq!(bodies[4]["params"]["name"], "read_file");
    assert_eq!(bodies[4]["params"]["arguments"]["path"], "a.txt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_errors_are_redacted_and_bounded() {
    let padding = "x".repeat(2000);
    let (port, _requests) = spawn_mock_server(move |_body| {
        MockResponse::raw(
            "500 Internal Server Error",
            format!("{{\"error\": \"denied for {SECRET_HEADER_VALUE} {padding}\"}}"),
        )
    })
    .await;

    let error = connect_error("mock_http", &http_config(port, Some(5000))).await;
    assert!(matches!(error, McpError::Transport(_)));
    let message = error.to_string();
    assert!(message.contains("500"));
    assert!(
        !message.contains("super-secret-header-token-abc"),
        "error text must not leak header values: {message}"
    );
    assert!(message.contains("[REDACTED]"));
    assert!(
        message.chars().count() < 600,
        "error text must stay bounded, got {} chars",
        message.chars().count()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_slow_server_times_out() {
    let (port, _requests) = spawn_mock_server(|body| {
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        MockResponse::json("200 OK", json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .delayed(Duration::from_secs(5))
    })
    .await;

    let started = Instant::now();
    let error = connect_error("mock_http", &http_config(port, Some(250))).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(matches!(error, McpError::Timeout(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_maps_jsonrpc_error_objects_to_protocol_errors() {
    let (port, _requests) = spawn_mock_server(|body| {
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        MockResponse::json(
            "200 OK",
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32000, "message": "bad client handshake"}
            }),
        )
    })
    .await;

    let error = connect_error("mock_http", &http_config(port, Some(5000))).await;
    assert!(matches!(error, McpError::Protocol(_)));
    assert!(error.to_string().contains("bad client handshake"));
}
