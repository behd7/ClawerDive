//! Object-safe MCP client contract plus pure-Rust `stdio` and Streamable HTTP
//! transport implementations.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

use crate::config::{McpServerConfig, McpTransport, DEFAULT_MCP_TIMEOUT_MS};
use crate::error::{bounded_message, sanitize_error_text, McpError};
use crate::protocol::{self, CallToolResult, McpToolDescriptor, MAX_TOOLS_LIST_PAGES};

/// Bounded tail of child stderr kept for diagnostics (never unbounded).
const STDERR_TAIL_BYTES: usize = 4096;
/// Grace period for a stdio server to exit after stdin is closed.
const STDIO_EXIT_GRACE: Duration = Duration::from_secs(1);

/// Boxed, sendable future used to keep [`McpClient`] object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Minimal object-safe contract implemented by every MCP transport client.
pub trait McpClient: Send + Sync {
    /// Configured server name used for namespacing tool wire names.
    fn server_name(&self) -> &str;

    /// List every tool exposed by the server (cursor pagination included).
    fn list_tools(&self) -> BoxFuture<'_, Result<Vec<McpToolDescriptor>, McpError>>;

    /// Invoke one tool by its original (non-wire) name with JSON arguments.
    fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> BoxFuture<'_, Result<CallToolResult, McpError>>;

    /// Close the connection and release the server process/session.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

fn effective_timeout(config: &McpServerConfig) -> Duration {
    let millis = config.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS).max(1);
    Duration::from_millis(millis)
}

fn stdio_io_error(
    context: &str,
    error: &std::io::Error,
    stderr_tail: &Mutex<Vec<u8>>,
    secrets: &[String],
) -> McpError {
    let tail = stderr_tail
        .lock()
        .map(|guard| String::from_utf8_lossy(&guard).trim().to_owned())
        .unwrap_or_default();
    let raw = if tail.is_empty() {
        format!("{context}: {error}")
    } else {
        format!("{context}: {error} (server stderr tail: {tail})")
    };
    McpError::Io(sanitize_error_text(&raw, secrets))
}

// ---------------------------------------------------------------------------
// Stdio transport (line-delimited JSON-RPC 2.0 over child stdin/stdout)
// ---------------------------------------------------------------------------

/// MCP client speaking newline-delimited JSON-RPC 2.0 to a child process.
pub struct StdioMcpClient {
    server_name: String,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    child: Mutex<Option<Child>>,
    request_lock: tokio::sync::Mutex<()>,
    next_id: AtomicU64,
    timeout: Duration,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    secrets: Vec<String>,
}

impl StdioMcpClient {
    /// Spawn the configured `stdio` server and complete the MCP handshake
    /// (`initialize` followed by `notifications/initialized`).
    pub async fn connect(server_name: String, config: &McpServerConfig) -> Result<Self, McpError> {
        config.validate(&server_name)?;
        let command = config
            .command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| {
                McpError::InvalidConfig(format!(
                    "server `{server_name}` uses stdio transport but has no non-empty `command`"
                ))
            })?
            .to_owned();
        let env = config.resolved_env(&|name| std::env::var(name).ok())?;
        let secrets: Vec<String> = env
            .values()
            .filter(|value| !value.is_empty())
            .cloned()
            .collect();
        let timeout = effective_timeout(config);

        let mut cmd = Command::new(&command);
        cmd.args(&config.args)
            .envs(
                env.iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|error| {
            McpError::Io(bounded_message(&format!(
                "failed to spawn stdio server `{server_name}` (`{command}`): {error}"
            )))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            McpError::Io(format!("stdio server `{server_name}` stdin is unavailable"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            McpError::Io(format!(
                "stdio server `{server_name}` stdout is unavailable"
            ))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            McpError::Io(format!(
                "stdio server `{server_name}` stderr is unavailable"
            ))
        })?;

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

        // Continuously read stdout lines and route JSON-RPC responses by id.
        {
            let pending = Arc::clone(&pending);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    // Server notifications/requests carry a `method`.
                    if value.get("method").is_some() {
                        continue;
                    }
                    let Some(id) = value.get("id").and_then(Value::as_u64) else {
                        continue;
                    };
                    let sender = pending
                        .lock()
                        .map(|mut map| map.remove(&id))
                        .unwrap_or(None);
                    if let Some(sender) = sender {
                        let _ = sender.send(value);
                    }
                }
            });
        }

        // Continuously drain stderr so a chatty server can never block on a
        // full pipe; retain only a bounded tail for diagnostics.
        {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut reader = stderr;
                let mut chunk = [0u8; 1024];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if let Ok(mut guard) = tail.lock() {
                                guard.extend_from_slice(&chunk[..read]);
                                if guard.len() > STDERR_TAIL_BYTES {
                                    let overflow = guard.len() - STDERR_TAIL_BYTES;
                                    guard.drain(..overflow);
                                }
                            }
                        }
                    }
                }
            });
        }

        let client = Self {
            server_name,
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            pending,
            child: Mutex::new(Some(child)),
            request_lock: tokio::sync::Mutex::new(()),
            next_id: AtomicU64::new(0),
            timeout,
            stderr_tail,
            secrets,
        };
        client
            .request("initialize", protocol::initialize_params())
            .await?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(client)
    }

    async fn write_line(&self, payload: &Value) -> Result<(), McpError> {
        let line = serde_json::to_string(payload).map_err(|error| {
            McpError::Protocol(bounded_message(&format!(
                "failed to serialize JSON-RPC message: {error}"
            )))
        })?;
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::Transport(format!(
                "stdio server `{}` stdin is closed",
                self.server_name
            )));
        };
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.map_err(|error| {
            stdio_io_error(
                "failed to write to stdio server stdin",
                &error,
                &self.stderr_tail,
                &self.secrets,
            )
        })?;
        stdin.flush().await.map_err(|error| {
            stdio_io_error(
                "failed to flush stdio server stdin",
                &error,
                &self.stderr_tail,
                &self.secrets,
            )
        })?;
        Ok(())
    }

    fn take_pending(&self, id: u64) {
        let removed = self
            .pending
            .lock()
            .map(|mut map| map.remove(&id))
            .unwrap_or(None);
        drop(removed);
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let _guard = self.request_lock.lock().await;
        let id = self
            .next_id
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .map(|mut map| map.insert(id, sender))
            .map_err(|_| {
                McpError::Io(format!(
                    "stdio server `{}` pending map lock is poisoned",
                    self.server_name
                ))
            })?;
        let payload = protocol::build_request(id, method, params);
        if let Err(error) = self.write_line(&payload).await {
            self.take_pending(id);
            return Err(error);
        }
        match tokio::time::timeout(self.timeout, receiver).await {
            Ok(Ok(value)) => protocol::parse_jsonrpc_result(&value, id),
            Ok(Err(_)) => Err(McpError::Transport(format!(
                "stdio server `{}` closed the connection",
                self.server_name
            ))),
            Err(_) => {
                self.take_pending(id);
                Err(McpError::Timeout(format!(
                    "`{method}` timed out after {} ms",
                    self.timeout.as_millis()
                )))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let _guard = self.request_lock.lock().await;
        let payload = protocol::build_notification(method, params);
        self.write_line(&payload).await
    }

    async fn list_tools_inner(&self) -> Result<Vec<McpToolDescriptor>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let (page_tools, next) = protocol::parse_tools_list_result(&self.server_name, &result)?;
            tools.extend(page_tools);
            pages += 1;
            match next {
                Some(next)
                    if pages < MAX_TOOLS_LIST_PAGES && cursor.as_deref() != Some(next.as_str()) =>
                {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(tools)
    }

    async fn call_tool_inner(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let result = self
            .request(
                "tools/call",
                json!({"name": tool_name, "arguments": arguments}),
            )
            .await?;
        protocol::parse_call_tool_result(&result)
    }

    async fn shutdown_inner(&self) {
        // Close stdin so a well-behaved server can exit on EOF.
        let stdin = self.stdin.lock().await.take();
        drop(stdin);
        let child = self
            .child
            .lock()
            .map(|mut guard| guard.take())
            .unwrap_or(None);
        if let Some(mut child) = child {
            let exited = tokio::time::timeout(STDIO_EXIT_GRACE, child.wait())
                .await
                .map(|result| result.is_ok())
                .unwrap_or(false);
            if !exited {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }
}

impl McpClient for StdioMcpClient {
    fn server_name(&self) -> &str {
        &self.server_name
    }

    fn list_tools(&self) -> BoxFuture<'_, Result<Vec<McpToolDescriptor>, McpError>> {
        Box::pin(self.list_tools_inner())
    }

    fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> BoxFuture<'_, Result<CallToolResult, McpError>> {
        let tool_name = tool_name.to_owned();
        Box::pin(async move { self.call_tool_inner(&tool_name, arguments).await })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.shutdown_inner())
    }
}

// ---------------------------------------------------------------------------
// Streamable HTTP transport
// ---------------------------------------------------------------------------

#[allow(deprecated)]
fn ensure_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// MCP client speaking JSON-RPC 2.0 over HTTP POST (Streamable HTTP), with
/// JSON and `text/event-stream` responses and `Mcp-Session-Id` continuity.
pub struct StreamableHttpMcpClient {
    server_name: String,
    url: String,
    client: reqwest::Client,
    headers: HeaderMap,
    secrets: Vec<String>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
    timeout: Duration,
}

impl StreamableHttpMcpClient {
    /// Build the HTTP client and complete `initialize` +
    /// `notifications/initialized`.
    pub async fn connect(server_name: String, config: &McpServerConfig) -> Result<Self, McpError> {
        config.validate(&server_name)?;
        ensure_rustls_crypto_provider();
        let url = config
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                McpError::InvalidConfig(format!(
                    "server `{server_name}` uses HTTP transport but has no `url`"
                ))
            })?
            .to_owned();
        let timeout = effective_timeout(config);
        let resolved_headers = config.resolved_headers(&|name| std::env::var(name).ok())?;
        let mut headers = HeaderMap::new();
        let mut secrets = Vec::new();
        for (name, value) in &resolved_headers {
            let header_name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| {
                McpError::InvalidConfig(format!(
                    "server `{server_name}` has an invalid header name `{name}`"
                ))
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|_| {
                McpError::InvalidConfig(format!(
                    "server `{server_name}` header `{name}` has an invalid value"
                ))
            })?;
            if !value.is_empty() {
                secrets.push(value.clone());
            }
            headers.insert(header_name, header_value);
        }
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| {
                McpError::Transport(sanitize_error_text(
                    &format!("failed to build HTTP client: {error}"),
                    &secrets,
                ))
            })?;
        let this = Self {
            server_name,
            url,
            client,
            headers,
            secrets,
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(0),
            timeout,
        };
        this.send_request("initialize", protocol::initialize_params())
            .await?;
        this.send_notification("notifications/initialized", json!({}))
            .await?;
        Ok(this)
    }

    fn sanitize(&self, text: &str) -> String {
        sanitize_error_text(text, &self.secrets)
    }

    fn next_request_id(&self) -> u64 {
        self.next_id
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
    }

    fn build_headers(&self) -> Result<HeaderMap, McpError> {
        let mut headers = self.headers.clone();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        let session = self
            .session_id
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or(None);
        if let Some(session) = session {
            let value = HeaderValue::from_str(&session).map_err(|_| {
                McpError::Protocol("server sent a malformed Mcp-Session-Id header".to_owned())
            })?;
            headers.insert(HeaderName::from_static("mcp-session-id"), value);
        }
        Ok(headers)
    }

    fn map_reqwest_error(&self, error: reqwest::Error) -> McpError {
        let message = self.sanitize(&format!("HTTP request to MCP server failed: {error}"));
        if error.is_timeout() {
            McpError::Timeout(message)
        } else {
            McpError::Transport(message)
        }
    }

    fn capture_session_id(&self, response: &reqwest::Response) {
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|session| !session.is_empty())
        {
            if let Ok(mut guard) = self.session_id.lock() {
                *guard = Some(session.to_owned());
            }
        }
    }

    async fn post_payload(&self, payload: &Value) -> Result<reqwest::Response, McpError> {
        let headers = self.build_headers()?;
        let body = serde_json::to_string(payload).map_err(|error| {
            McpError::Protocol(bounded_message(&format!(
                "failed to serialize JSON-RPC message: {error}"
            )))
        })?;
        let send = self
            .client
            .post(&self.url)
            .headers(headers)
            .body(body)
            .send();
        let response = match tokio::time::timeout(self.timeout, send).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(self.map_reqwest_error(error)),
            Err(_) => {
                return Err(McpError::Timeout(format!(
                    "HTTP request to MCP server `{}` timed out after {} ms",
                    self.server_name,
                    self.timeout.as_millis()
                )))
            }
        };
        self.capture_session_id(&response);
        let status = response.status();
        if !status.is_success() {
            let text = tokio::time::timeout(self.timeout, response.text())
                .await
                .ok()
                .and_then(|result| result.ok())
                .unwrap_or_default();
            let snippet = self.sanitize(&text);
            return Err(McpError::Transport(format!(
                "HTTP {} from MCP server `{}`: {}",
                status.as_u16(),
                self.server_name,
                snippet
            )));
        }
        Ok(response)
    }

    async fn read_response_text(&self, response: reqwest::Response) -> Result<String, McpError> {
        match tokio::time::timeout(self.timeout, response.text()).await {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(error)) => Err(self.map_reqwest_error(error)),
            Err(_) => Err(McpError::Timeout(format!(
                "reading the MCP response from `{}` timed out after {} ms",
                self.server_name,
                self.timeout.as_millis()
            ))),
        }
    }

    async fn send_request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_request_id();
        let payload = protocol::build_request(id, method, params);
        let response = self.post_payload(&payload).await?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body_text = self.read_response_text(response).await?;
        let messages: Vec<Value> = if content_type.contains("text/event-stream") {
            protocol::parse_sse_jsonrpc_messages(&body_text)?
        } else if body_text.trim().is_empty() {
            Vec::new()
        } else {
            let value: Value = serde_json::from_str(body_text.trim()).map_err(|error| {
                McpError::Protocol(self.sanitize(&format!(
                    "invalid JSON from MCP server (content-type `{content_type}`): {error}"
                )))
            })?;
            match value {
                Value::Array(items) => items,
                other => vec![other],
            }
        };
        let response = messages.into_iter().find(|message| {
            message.get("method").is_none() && message.get("id").and_then(Value::as_u64) == Some(id)
        });
        let Some(response) = response else {
            return Err(McpError::Protocol(format!(
                "MCP server `{}` returned no JSON-RPC response for `{method}` (id {id})",
                self.server_name
            )));
        };
        protocol::parse_jsonrpc_result(&response, id)
    }

    async fn send_notification(&self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = protocol::build_notification(method, params);
        let response = self.post_payload(&payload).await?;
        let _ = tokio::time::timeout(self.timeout, response.bytes()).await;
        Ok(())
    }

    async fn list_tools_inner(&self) -> Result<Vec<McpToolDescriptor>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.send_request("tools/list", params).await?;
            let (page_tools, next) = protocol::parse_tools_list_result(&self.server_name, &result)?;
            tools.extend(page_tools);
            pages += 1;
            match next {
                Some(next)
                    if pages < MAX_TOOLS_LIST_PAGES && cursor.as_deref() != Some(next.as_str()) =>
                {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(tools)
    }

    async fn call_tool_inner(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let result = self
            .send_request(
                "tools/call",
                json!({"name": tool_name, "arguments": arguments}),
            )
            .await?;
        protocol::parse_call_tool_result(&result)
    }
}

impl McpClient for StreamableHttpMcpClient {
    fn server_name(&self) -> &str {
        &self.server_name
    }

    fn list_tools(&self) -> BoxFuture<'_, Result<Vec<McpToolDescriptor>, McpError>> {
        Box::pin(self.list_tools_inner())
    }

    fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> BoxFuture<'_, Result<CallToolResult, McpError>> {
        let tool_name = tool_name.to_owned();
        Box::pin(async move { self.call_tool_inner(&tool_name, arguments).await })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Connect a client for the configured transport.
///
/// `stdio` and `streamable_http` are implemented; `sse` returns a clear
/// [`McpError::Unsupported`].
pub async fn connect_from_config(
    server_name: &str,
    config: &McpServerConfig,
) -> Result<Arc<dyn McpClient>, McpError> {
    config.validate(server_name)?;
    match config.transport {
        McpTransport::Stdio => {
            let client = StdioMcpClient::connect(server_name.to_owned(), config).await?;
            Ok(Arc::new(client))
        }
        McpTransport::StreamableHttp => {
            let client = StreamableHttpMcpClient::connect(server_name.to_owned(), config).await?;
            Ok(Arc::new(client))
        }
        McpTransport::Sse => Err(McpError::Unsupported(format!(
            "MCP server `{server_name}` uses the legacy `sse` transport, which is not supported; use `streamable_http` or `stdio`"
        ))),
    }
}
