//! OpenAI-compatible multimodal HTTP VLM client with SSE streaming.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{header::HeaderName, Client};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use dive_core::config::RealtimeProviderConfig;
use dive_core::secret::SecretString;
use dive_core::telemetry::SessionId;

use crate::error::ProviderError;
use crate::realtime::{
    BoxFuture, FunctionCallRequest, NextRequestOptions, RealtimeCommand, RealtimeConnection,
    RealtimeEvent, RealtimeProvider, RealtimeSessionConfig, TokenUsage, ToolDefinition,
    WireTraceSink,
};

use super::protocol::{
    assistant_message, build_chat_request, parse_sse_data, sanitize_wire_value,
    strip_reasoning_content, summarize_error_body, tool_message, trim_history_if_needed,
    user_message, user_message_with_extra_images, CompletedToolCall, SseAccumulator, SsePayload,
};

/// Bounded capacity of the command channel.
pub const OPENAI_COMPAT_COMMAND_CHANNEL_CAPACITY: usize = 64;
/// Bounded capacity of the event channel.
pub const OPENAI_COMPAT_EVENT_CHANNEL_CAPACITY: usize = 128;

const ABORTED_TOOL_OUTPUT: &str = r#"{"ok":false,"code":"aborted"}"#;
const REJECTED_TOOL_OUTPUT: &str = r#"{"ok":false,"code":"user_rejected"}"#;
const OBSERVATION_TEXT: &str = "这是操作后的最新屏幕截图，请基于最新画面判断结果并继续。";

#[allow(deprecated)]
pub(crate) fn ensure_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// OpenAI-compatible Chat Completions VLM provider.
#[derive(Clone)]
pub struct OpenAiCompatVlmProvider {
    provider_name: String,
    kind: String,
    workspace_id: Option<SecretString>,
    api_key: SecretString,
    endpoint: String,
    model: String,
    thinking: Option<String>,
    session_header: Option<String>,
    wire_sink: Option<WireTraceSink>,
}

impl fmt::Debug for OpenAiCompatVlmProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatVlmProvider")
            .field("provider_name", &self.provider_name)
            .field("kind", &self.kind)
            .field("workspace_id", &"[REDACTED]")
            .field("api_key", &"[REDACTED]")
            .field("endpoint", &self.redact_text(&self.endpoint))
            .field("model", &self.model)
            .field("thinking", &self.thinking)
            .field("session_header", &self.session_header)
            .finish()
    }
}

impl OpenAiCompatVlmProvider {
    pub fn new(provider_name: String, config: RealtimeProviderConfig) -> Self {
        Self {
            provider_name,
            kind: config.kind,
            workspace_id: config.workspace_id,
            api_key: config.api_key,
            endpoint: config.endpoint,
            model: config.model,
            thinking: config.thinking,
            session_header: config
                .session_header
                .as_ref()
                .map(|value| value.trim().to_owned()),
            wire_sink: None,
        }
    }

    /// Attach an optional sanitized wire trace callback.
    pub fn with_wire_sink(mut self, sink: WireTraceSink) -> Self {
        self.wire_sink = Some(sink);
        self
    }

    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    pub(crate) fn redact_text(&self, text: &str) -> String {
        let mut redacted = text.to_owned();
        let api_key = self.api_key.expose();
        if !api_key.is_empty() {
            redacted = redacted.replace(api_key, "[REDACTED]");
        }
        if let Some(workspace_id) = &self.workspace_id {
            let workspace_id = workspace_id.expose();
            if !workspace_id.is_empty() {
                redacted = redacted.replace(workspace_id, "[REDACTED]");
            }
        }
        redacted
    }

    /// Resolve the configured base endpoint into a concrete
    /// `/chat/completions` URL.
    pub fn resolve_chat_completions_url(&self) -> Result<String, ProviderError> {
        let mut url = self.endpoint.trim().to_owned();
        if url.is_empty() {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible VLM endpoint must not be empty".to_owned(),
            ));
        }
        if url.contains("{workspace_id}") {
            let workspace_id = self
                .workspace_id
                .as_ref()
                .map(|value| value.expose().trim())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    ProviderError::Authentication(
                        "OpenAI-compatible VLM workspace_id is required by the endpoint placeholder"
                            .to_owned(),
                    )
                })?;
            url = url.replace("{workspace_id}", workspace_id);
        }
        let lower = url.to_ascii_lowercase();
        let rest = if lower.starts_with("https://") {
            &url["https://".len()..]
        } else if lower.starts_with("http://") {
            &url["http://".len()..]
        } else {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible VLM endpoint must use http:// or https://".to_owned(),
            ));
        };
        if rest.is_empty() || rest.starts_with('/') {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible VLM endpoint has no host".to_owned(),
            ));
        }
        let mut normalized = url.trim_end_matches('/').to_owned();
        if !normalized.ends_with("/chat/completions") {
            normalized.push_str("/chat/completions");
        }
        Ok(normalized)
    }

    /// Resolved URL with secret values replaced by `[REDACTED]`.
    pub fn redacted_url(&self) -> Result<String, ProviderError> {
        self.resolve_chat_completions_url()
            .map(|url| self.redact_text(&url))
    }
}

impl RealtimeProvider for OpenAiCompatVlmProvider {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn connect(
        &self,
        session: RealtimeSessionConfig,
    ) -> BoxFuture<'_, Result<RealtimeConnection, ProviderError>> {
        let provider = self.clone();
        Box::pin(async move {
            ensure_rustls_crypto_provider();
            let url = provider.resolve_chat_completions_url()?;
            if provider.api_key.expose().trim().is_empty() {
                return Err(ProviderError::Authentication(
                    "OpenAI-compatible VLM api_key must not be empty".to_owned(),
                ));
            }
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .map_err(|error| {
                    ProviderError::Connection(
                        provider.redact_text(&format!("failed to build HTTP client: {error}")),
                    )
                })?;
            let (cmd_tx, cmd_rx) =
                mpsc::channel::<RealtimeCommand>(OPENAI_COMPAT_COMMAND_CHANNEL_CAPACITY);
            let (event_tx, event_rx) =
                mpsc::channel::<RealtimeEvent>(OPENAI_COMPAT_EVENT_CHANNEL_CAPACITY);
            let redactor = Redactor::new(&provider);
            let api_key = provider.api_key.expose().to_owned();
            let model = provider.model.clone();
            let session_id = SessionId::generate().to_string();
            let session_header = match provider.session_header.as_deref().map(str::trim) {
                Some(name) if !name.is_empty() => Some(HeaderName::from_bytes(name.as_bytes()).map_err(
                    |error| {
                        ProviderError::Protocol(format!(
                            "OpenAI-compatible VLM session_header `{name}` is not a valid HTTP header name: {error}"
                        ))
                    },
                )?),
                _ => None,
            };
            tokio::spawn(run_client_task(
                client,
                url,
                api_key,
                model,
                provider.thinking.clone(),
                session_header,
                session_id,
                redactor,
                session,
                event_tx,
                cmd_rx,
                provider.wire_sink.clone(),
            ));
            Ok(RealtimeConnection::from_channels(cmd_tx, event_rx))
        })
    }
}

#[derive(Clone)]
struct Redactor {
    api_key: String,
    workspace_id: Option<String>,
}

impl Redactor {
    fn new(provider: &OpenAiCompatVlmProvider) -> Self {
        Self {
            api_key: provider.api_key.expose().to_owned(),
            workspace_id: provider
                .workspace_id
                .as_ref()
                .map(|value| value.expose().to_owned()),
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut redacted = text.to_owned();
        if !self.api_key.is_empty() {
            redacted = redacted.replace(&self.api_key, "[REDACTED]");
        }
        if let Some(workspace_id) = &self.workspace_id {
            if !workspace_id.is_empty() {
                redacted = redacted.replace(workspace_id, "[REDACTED]");
            }
        }
        redacted
    }
}

pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

struct InFlight {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    rx: oneshot::Receiver<StreamOutcome>,
}

enum StreamOutcome {
    Completed {
        response_id: String,
        text: String,
        reasoning_content: String,
        saw_text: bool,
        tool_calls: Vec<CompletedToolCall>,
        usage: Option<TokenUsage>,
    },
    Failed,
    Cancelled,
}

enum LoopEvent {
    Command(Option<RealtimeCommand>),
    Outcome(Result<StreamOutcome, oneshot::error::RecvError>),
}

struct SessionState {
    client: Client,
    url: String,
    model: String,
    api_key: String,
    redactor: Redactor,
    instructions: Option<String>,
    tools: Vec<ToolDefinition>,
    history: Vec<serde_json::Value>,
    latest_jpeg: Option<Vec<u8>>,
    pending_tool_call_ids: HashSet<String>,
    in_flight: Option<InFlight>,
    event_tx: mpsc::Sender<RealtimeEvent>,
    next_response_id: u64,
    wire_sink: Option<WireTraceSink>,
    thinking: Option<String>,
    session_header: Option<HeaderName>,
    session_id: String,
    next_request_options: Option<NextRequestOptions>,
}

impl SessionState {
    fn abort_in_flight(&mut self) {
        if let Some(flight) = self.in_flight.take() {
            flight.cancel.cancel();
            flight.task.abort();
        }
    }

    fn drain_pending_with(&mut self, content: &str) {
        let mut ids: Vec<String> = self.pending_tool_call_ids.drain().collect();
        ids.sort();
        for id in ids {
            self.history.push(tool_message(&id, content));
        }
    }

    fn start_request_with_options(
        &mut self,
        observe_with_screenshot: bool,
        options: NextRequestOptions,
    ) {
        self.abort_in_flight();
        if !self.pending_tool_call_ids.is_empty() {
            self.drain_pending_with(ABORTED_TOOL_OUTPUT);
        }
        let note = options
            .observation_note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty());
        let has_extra_images = options
            .extra_images
            .iter()
            .any(|image| !image.jpeg_bytes.is_empty());
        if observe_with_screenshot {
            if let Some(jpeg) = self.latest_jpeg.clone() {
                let observation_text = match note {
                    Some(note) => format!("{OBSERVATION_TEXT}\n\n{note}"),
                    None => OBSERVATION_TEXT.to_owned(),
                };
                self.history.push(user_message_with_extra_images(
                    &observation_text,
                    Some(&jpeg),
                    &options.extra_images,
                ));
            } else if has_extra_images {
                // No fresh full screenshot, but extra high-resolution images:
                // still deliver the transient note (if any) with the extras.
                let text = note.unwrap_or(OBSERVATION_TEXT);
                self.history.push(user_message_with_extra_images(
                    text,
                    None,
                    &options.extra_images,
                ));
            } else if let Some(note) = note {
                // No fresh screenshot: still deliver the transient note as a
                // plain text user message so wrap-up guidance reaches the model.
                self.history.push(user_message(note, None));
            }
        }
        self.next_response_id += 1;
        let response_id = format!("resp_{}", self.next_response_id);
        trim_history_if_needed(&mut self.history);
        let effective_thinking = options
            .thinking
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or(self.thinking.as_deref());
        let effective_tools: &[ToolDefinition] = if options.disable_tools {
            &[]
        } else {
            &self.tools
        };
        let body = build_chat_request(
            &self.model,
            self.instructions.as_deref(),
            &self.history,
            effective_tools,
            effective_thinking,
        );
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_http_stream(
            self.client.clone(),
            self.url.clone(),
            self.api_key.clone(),
            body,
            self.session_header.clone(),
            self.session_id.clone(),
            self.event_tx.clone(),
            self.redactor.clone(),
            cancel.clone(),
            response_id,
            outcome_tx,
            self.wire_sink.clone(),
        ));
        self.in_flight = Some(InFlight {
            cancel,
            task,
            rx: outcome_rx,
        });
    }

    fn handle_command(&mut self, command: RealtimeCommand) -> bool {
        match command {
            RealtimeCommand::UpdateSession(session) => {
                self.instructions = session.instructions;
                self.tools = session.tools;
            }
            RealtimeCommand::SendImageJpeg(bytes) => {
                self.latest_jpeg = Some(bytes);
            }
            RealtimeCommand::SendAudioPcm(bytes) => {
                tracing::debug!(
                    bytes_len = bytes.len(),
                    "ignoring audio chunk for OpenAI-compatible HTTP VLM provider"
                );
            }
            RealtimeCommand::SendText {
                text,
                trigger_response,
            } => {
                self.abort_in_flight();
                if !self.pending_tool_call_ids.is_empty() {
                    self.drain_pending_with(ABORTED_TOOL_OUTPUT);
                }
                // A new user turn must not replay previous turns' hidden
                // reasoning (DeepSeek thinking + tool-calls contract).
                strip_reasoning_content(&mut self.history);
                if trigger_response {
                    let options = self.next_request_options.take().unwrap_or_default();
                    let note = options
                        .observation_note
                        .as_deref()
                        .map(str::trim)
                        .filter(|note| !note.is_empty());
                    let mut text = text;
                    if let Some(note) = note {
                        text.push_str("\n\n");
                        text.push_str(note);
                    }
                    self.history.push(user_message_with_extra_images(
                        &text,
                        self.latest_jpeg.as_deref(),
                        &options.extra_images,
                    ));
                    self.start_request_with_options(false, options);
                } else {
                    self.history
                        .push(user_message(&text, self.latest_jpeg.as_deref()));
                }
            }
            RealtimeCommand::SendFunctionCallOutput {
                output,
                trigger_response,
            } => {
                self.history
                    .push(tool_message(&output.call_id, &output.output));
                self.pending_tool_call_ids.remove(&output.call_id);
                if !trigger_response {
                    if !self.pending_tool_call_ids.is_empty() {
                        self.drain_pending_with(REJECTED_TOOL_OUTPUT);
                    }
                } else if self.pending_tool_call_ids.is_empty() {
                    let options = self.next_request_options.take().unwrap_or_default();
                    self.start_request_with_options(true, options);
                }
            }
            RealtimeCommand::SetNextRequestOptions(options) => {
                self.next_request_options = if options.is_empty() {
                    None
                } else {
                    Some(options)
                };
            }
            RealtimeCommand::CancelResponse => {
                self.abort_in_flight();
                if !self.pending_tool_call_ids.is_empty() {
                    self.drain_pending_with(ABORTED_TOOL_OUTPUT);
                }
                // Drop unconsumed one-shot overrides so a cancelled turn's
                // options never leak into the next unrelated request.
                self.next_request_options = None;
            }
            RealtimeCommand::Close => {
                self.abort_in_flight();
                return false;
            }
        }
        true
    }

    async fn handle_outcome(&mut self, outcome: StreamOutcome) -> bool {
        let StreamOutcome::Completed {
            response_id,
            text,
            reasoning_content,
            saw_text,
            tool_calls,
            usage,
        } = outcome
        else {
            return true;
        };
        self.history
            .push(assistant_message(&text, &tool_calls, &reasoning_content));
        if (saw_text || !text.is_empty())
            && self
                .event_tx
                .send(RealtimeEvent::TextDone {
                    text,
                    response_id: Some(response_id.clone()),
                })
                .await
                .is_err()
        {
            return false;
        }
        for call in &tool_calls {
            self.pending_tool_call_ids.insert(call.call_id.clone());
        }
        for call in tool_calls {
            let request = FunctionCallRequest {
                call_id: call.call_id,
                name: call.name,
                arguments_json: call.arguments_json,
                item_id: None,
                response_id: Some(response_id.clone()),
            };
            if self
                .event_tx
                .send(RealtimeEvent::FunctionCallDone(request))
                .await
                .is_err()
            {
                return false;
            }
        }
        self.event_tx
            .send(RealtimeEvent::ResponseDone {
                response_id: Some(response_id),
                status: Some("completed".to_owned()),
                usage,
            })
            .await
            .is_ok()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_client_task(
    client: Client,
    url: String,
    api_key: String,
    model: String,
    thinking: Option<String>,
    session_header: Option<HeaderName>,
    session_id: String,
    redactor: Redactor,
    session: RealtimeSessionConfig,
    event_tx: mpsc::Sender<RealtimeEvent>,
    mut cmd_rx: mpsc::Receiver<RealtimeCommand>,
    wire_sink: Option<WireTraceSink>,
) {
    let mut state = SessionState {
        client,
        url,
        model,
        api_key,
        redactor,
        instructions: session.instructions,
        tools: session.tools,
        history: Vec::new(),
        latest_jpeg: None,
        pending_tool_call_ids: HashSet::new(),
        in_flight: None,
        event_tx,
        next_response_id: 0,
        wire_sink,
        thinking,
        session_header,
        session_id,
        next_request_options: None,
    };
    loop {
        let event = if let Some(flight) = state.in_flight.as_mut() {
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => LoopEvent::Command(cmd),
                outcome = &mut flight.rx => LoopEvent::Outcome(outcome),
            }
        } else {
            LoopEvent::Command(cmd_rx.recv().await)
        };
        match event {
            LoopEvent::Command(Some(command)) => {
                if !state.handle_command(command) {
                    break;
                }
            }
            LoopEvent::Command(None) => break,
            LoopEvent::Outcome(Ok(outcome)) => {
                state.in_flight = None;
                if !state.handle_outcome(outcome).await {
                    break;
                }
            }
            LoopEvent::Outcome(Err(_)) => {
                state.in_flight = None;
            }
        }
    }
    state.abort_in_flight();
}

async fn send_event_cancellable(
    event_tx: &mpsc::Sender<RealtimeEvent>,
    event: RealtimeEvent,
    cancel: &CancellationToken,
) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        result = event_tx.send(event) => result.is_ok(),
    }
}

fn emit_wire_json(
    sink: &WireTraceSink,
    direction: &str,
    value: &serde_json::Value,
    redactor: &Redactor,
) {
    let mut secrets: Vec<&str> = vec![redactor.api_key.as_str()];
    if let Some(workspace_id) = redactor.workspace_id.as_deref() {
        secrets.push(workspace_id);
    }
    let sanitized = sanitize_wire_value(value, &secrets);
    sink(direction, &sanitized);
}

enum LineOutcome {
    Continue,
    Done,
    Failed,
}

#[allow(clippy::too_many_arguments)]
async fn handle_sse_line(
    line: &str,
    acc: &mut SseAccumulator,
    event_tx: &mpsc::Sender<RealtimeEvent>,
    redactor: &Redactor,
    response_id: &str,
    cancel: &CancellationToken,
    wire_sink: Option<&WireTraceSink>,
) -> LineOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return LineOutcome::Continue;
    }
    let Some(data) = trimmed.strip_prefix("data:") else {
        return LineOutcome::Continue;
    };
    if let Some(sink) = wire_sink {
        if let Ok(raw_value) = serde_json::from_str::<serde_json::Value>(data.trim()) {
            emit_wire_json(sink, "response", &raw_value, redactor);
        }
    }
    match parse_sse_data(data.trim()) {
        SsePayload::Done => LineOutcome::Done,
        SsePayload::Ignored => LineOutcome::Continue,
        SsePayload::Error { code, message } => {
            let code = code.map(|code| redactor.redact(&code));
            let message = truncate_chars(&redactor.redact(&message), 600);
            let sent =
                send_event_cancellable(event_tx, RealtimeEvent::Error { code, message }, cancel)
                    .await;
            let _ = sent;
            LineOutcome::Failed
        }
        SsePayload::Chunk(chunk) => {
            if let Some(delta) = acc.apply(chunk) {
                let sent = send_event_cancellable(
                    event_tx,
                    RealtimeEvent::TextDelta {
                        delta,
                        response_id: Some(response_id.to_owned()),
                    },
                    cancel,
                )
                .await;
                if !sent {
                    return LineOutcome::Failed;
                }
            }
            LineOutcome::Continue
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_http_stream(
    client: Client,
    url: String,
    api_key: String,
    body: serde_json::Value,
    session_header: Option<HeaderName>,
    session_id: String,
    event_tx: mpsc::Sender<RealtimeEvent>,
    redactor: Redactor,
    cancel: CancellationToken,
    response_id: String,
    outcome_tx: oneshot::Sender<StreamOutcome>,
    wire_sink: Option<WireTraceSink>,
) {
    if let Some(sink) = wire_sink.as_ref() {
        emit_wire_json(sink, "request", &body, &redactor);
    }
    let mut request = client.post(&url).bearer_auth(&api_key).json(&body);
    if let Some(header) = &session_header {
        request = request.header(header, session_id.as_str());
    }
    let request_future = request.send();
    let response = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = outcome_tx.send(StreamOutcome::Cancelled);
            return;
        }
        result = request_future => result,
    };
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            let message = truncate_chars(
                &redactor.redact(&format!("HTTP request failed: {error}")),
                600,
            );
            let _ = send_event_cancellable(
                &event_tx,
                RealtimeEvent::Error {
                    code: Some("request_failed".to_owned()),
                    message,
                },
                &cancel,
            )
            .await;
            let _ = outcome_tx.send(StreamOutcome::Failed);
            return;
        }
    };
    let status = response.status();
    if !status.is_success() {
        let body_text = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = outcome_tx.send(StreamOutcome::Cancelled);
                return;
            }
            result = response.text() => result.unwrap_or_default(),
        };
        let (body_code, body_message) = summarize_error_body(&body_text);
        let code = Some(
            body_code
                .map(|code| redactor.redact(&code))
                .unwrap_or_else(|| format!("http_{}", status.as_u16())),
        );
        let message = truncate_chars(&redactor.redact(&body_message), 600);
        let _ = send_event_cancellable(&event_tx, RealtimeEvent::Error { code, message }, &cancel)
            .await;
        let _ = outcome_tx.send(StreamOutcome::Failed);
        return;
    }

    let mut stream = response.bytes_stream();
    let mut acc = SseAccumulator::default();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut saw_done = false;
    let mut failed = false;
    let mut cancelled = false;
    while !saw_done {
        let next = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            item = stream.next() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item {
            Ok(bytes) => {
                line_buf.extend_from_slice(&bytes);
                while let Some(position) = line_buf.iter().position(|&byte| byte == b'\n') {
                    let mut line: Vec<u8> = line_buf.drain(..=position).collect();
                    if line.last() == Some(&b'\n') {
                        line.pop();
                    }
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    let line = String::from_utf8_lossy(&line);
                    match handle_sse_line(
                        &line,
                        &mut acc,
                        &event_tx,
                        &redactor,
                        &response_id,
                        &cancel,
                        wire_sink.as_ref(),
                    )
                    .await
                    {
                        LineOutcome::Continue => {}
                        LineOutcome::Done => {
                            saw_done = true;
                            break;
                        }
                        LineOutcome::Failed => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                let message = truncate_chars(
                    &redactor.redact(&format!("HTTP stream failed: {error}")),
                    600,
                );
                let _ = send_event_cancellable(
                    &event_tx,
                    RealtimeEvent::Error {
                        code: Some("stream_error".to_owned()),
                        message,
                    },
                    &cancel,
                )
                .await;
                failed = true;
                break;
            }
        }
        if failed {
            break;
        }
    }
    if !failed && !cancelled && !saw_done && !line_buf.is_empty() {
        let line = String::from_utf8_lossy(&line_buf);
        match handle_sse_line(
            &line,
            &mut acc,
            &event_tx,
            &redactor,
            &response_id,
            &cancel,
            wire_sink.as_ref(),
        )
        .await
        {
            LineOutcome::Failed => failed = true,
            LineOutcome::Done | LineOutcome::Continue => {}
        }
    }
    if cancelled {
        let _ = outcome_tx.send(StreamOutcome::Cancelled);
        return;
    }
    if failed {
        let _ = outcome_tx.send(StreamOutcome::Failed);
        return;
    }
    let text = acc.text().to_owned();
    let saw_text = acc.saw_text();
    let usage = acc.usage().cloned();
    let reasoning_content = acc.reasoning_content().to_owned();
    let tool_calls = acc.finish();
    let _ = outcome_tx.send(StreamOutcome::Completed {
        response_id,
        text,
        reasoning_content,
        saw_text,
        tool_calls,
        usage,
    });
}
