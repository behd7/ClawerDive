//! DashScope Qwen-Omni-Realtime WebSocket client implementation.

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::error::ProviderError;
use crate::realtime::{
    BoxFuture, RealtimeCommand, RealtimeConnection, RealtimeEvent, RealtimeProvider,
    RealtimeSessionConfig, WireTraceSink,
};

use super::protocol::{
    encode_audio_append, encode_function_call_output, encode_image_append, encode_response_cancel,
    encode_response_create, encode_session_update, encode_text_item, parse_server_event,
    sanitize_wire_json, DashScopeRealtimeProvider,
};

/// Bounded capacity of the upstream command channel.
pub const DASHSCOPE_COMMAND_CHANNEL_CAPACITY: usize = 64;
/// Bounded capacity of the downstream event channel.
pub const DASHSCOPE_EVENT_CHANNEL_CAPACITY: usize = 128;

/// Ensures rustls has a process-wide crypto provider before any `wss://`
/// connection is attempted.
#[allow(deprecated)] // rustls deprecates the non-PQ ring provider; phase 1C keeps ring unless approved otherwise
fn ensure_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// Holds the real secret values only for on-the-fly redaction of error text.
struct SecretRedactor {
    api_key: String,
    workspace_id: String,
}

impl SecretRedactor {
    fn new(provider: &DashScopeRealtimeProvider) -> Self {
        Self {
            api_key: provider.api_key.expose().to_owned(),
            workspace_id: provider
                .workspace_id
                .as_ref()
                .map(|value| value.expose().to_owned())
                .unwrap_or_default(),
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut redacted = text.to_owned();
        if !self.api_key.is_empty() {
            redacted = redacted.replace(&self.api_key, "[REDACTED]");
        }
        if !self.workspace_id.is_empty() {
            redacted = redacted.replace(&self.workspace_id, "[REDACTED]");
        }
        redacted
    }
}

fn encode_command(command: RealtimeCommand) -> Vec<serde_json::Value> {
    match command {
        RealtimeCommand::UpdateSession(config) => vec![encode_session_update(&config)],
        RealtimeCommand::SendImageJpeg(bytes) => vec![encode_image_append(&bytes)],
        RealtimeCommand::SendAudioPcm(bytes) => vec![encode_audio_append(&bytes)],
        RealtimeCommand::SendText {
            text,
            trigger_response,
        } => {
            let mut messages = vec![encode_text_item(&text)];
            if trigger_response {
                messages.push(encode_response_create());
            }
            messages
        }
        RealtimeCommand::SendFunctionCallOutput {
            output,
            trigger_response,
        } => {
            let mut messages = vec![encode_function_call_output(&output)];
            if trigger_response {
                messages.push(encode_response_create());
            }
            messages
        }
        RealtimeCommand::SetNextRequestOptions(_) => {
            tracing::debug!("ignoring SetNextRequestOptions for DashScope realtime provider");
            Vec::new()
        }
        RealtimeCommand::CancelResponse => vec![encode_response_cancel()],
        RealtimeCommand::Close => Vec::new(),
    }
}

async fn send_wire_messages(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    messages: Vec<serde_json::Value>,
    redactor: &SecretRedactor,
    wire_sink: Option<&WireTraceSink>,
) -> Result<(), ProviderError> {
    for message in messages {
        if let Some(sink) = wire_sink {
            sink("send", &sanitize_wire_json(&message));
        }
        ws.send(Message::text(message.to_string()))
            .await
            .map_err(|error| {
                ProviderError::Connection(
                    redactor.redact(&format!("WebSocket send failed: {error}")),
                )
            })?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_connection_task(
    mut ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    mut command_rx: mpsc::Receiver<RealtimeCommand>,
    event_tx: mpsc::Sender<RealtimeEvent>,
    redactor: SecretRedactor,
    provider_name: String,
    model: String,
    redacted_url: String,
    wire_sink: Option<WireTraceSink>,
) {
    loop {
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(RealtimeCommand::Close) | None => {
                        if let Err(error) = ws.send(Message::Close(None)).await {
                            tracing::debug!(
                                provider = %provider_name,
                                model = %model,
                                url = %redacted_url,
                                error = %redactor.redact(&error.to_string()),
                                "DashScope realtime close-frame send failed"
                            );
                        }
                        break;
                    }
                    Some(command) => {
                        let messages = encode_command(command);
                        if let Err(error) = send_wire_messages(
                            &mut ws,
                            messages,
                            &redactor,
                            wire_sink.as_ref(),
                        )
                        .await
                        {
                            let message = redactor.redact(&error.to_string());
                            tracing::warn!(
                                provider = %provider_name,
                                model = %model,
                                url = %redacted_url,
                                error = %message,
                                "DashScope realtime send failed"
                            );
                            match event_tx.try_send(RealtimeEvent::Error {
                                code: Some("transport_error".to_owned()),
                                message,
                            }) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => {}
                            }
                            break;
                        }
                    }
                }
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(sink) = wire_sink.as_ref() {
                            if let Ok(raw_value) = serde_json::from_str::<serde_json::Value>(text.as_str()) {
                                sink("recv", &sanitize_wire_json(&raw_value));
                            }
                        }
                        match parse_server_event(text.as_str()) {
                            Ok(event) => {
                                if event_tx.send(event).await.is_err() {
                                    let _ = ws.send(Message::Close(None)).await;
                                    break;
                                }
                            }
                            Err(error) => {
                                let message = redactor.redact(&error.to_string());
                                tracing::warn!(
                                    provider = %provider_name,
                                    model = %model,
                                    url = %redacted_url,
                                    error = %message,
                                    "DashScope realtime protocol parse error"
                                );
                                match event_tx.try_send(RealtimeEvent::Error {
                                    code: Some("protocol_error".to_owned()),
                                    message,
                                }) {
                                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(error) = ws.send(Message::Pong(payload)).await {
                            tracing::debug!(
                                provider = %provider_name,
                                model = %model,
                                url = %redacted_url,
                                error = %redactor.redact(&error.to_string()),
                                "DashScope realtime pong send failed"
                            );
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_frame))) => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        let message = redactor.redact(&error.to_string());
                        tracing::warn!(
                            provider = %provider_name,
                            model = %model,
                            url = %redacted_url,
                            error = %message,
                            "DashScope realtime WebSocket error"
                        );
                        let _ = event_tx.try_send(RealtimeEvent::Error {
                            code: None,
                            message: format!("WebSocket transport error: {message}"),
                        });
                        break;
                    }
                    None => break,
                }
            }
        }
    }
}

impl DashScopeRealtimeProvider {
    async fn connect_inner(
        &self,
        session: RealtimeSessionConfig,
    ) -> Result<RealtimeConnection, ProviderError> {
        if self.api_key.expose().trim().is_empty() {
            return Err(ProviderError::Authentication(
                "DashScope API key is empty".to_owned(),
            ));
        }
        let resolved_url = self.resolve_ws_url()?;
        let redacted_url = self
            .redacted_ws_url()
            .unwrap_or_else(|_| "<invalid-endpoint>".to_owned());
        let redactor = SecretRedactor::new(self);

        ensure_rustls_crypto_provider();

        let mut request = resolved_url
            .as_str()
            .into_client_request()
            .map_err(|error| {
                ProviderError::Connection(
                    redactor.redact(&format!("invalid WebSocket request: {error}")),
                )
            })?;
        let authorization = HeaderValue::from_str(&format!("Bearer {}", self.api_key.expose()))
            .map_err(|_| {
                ProviderError::Authentication(
                    "DashScope API key cannot be encoded as an HTTP header".to_owned(),
                )
            })?;
        request.headers_mut().insert("Authorization", authorization);

        tracing::debug!(
            provider = %self.provider_name,
            model = %self.model,
            url = %redacted_url,
            "connecting to DashScope realtime endpoint"
        );

        let (mut ws, _response) = connect_async(request).await.map_err(|error| {
            ProviderError::Connection(
                redactor.redact(&format!("failed to connect to {redacted_url}: {error}")),
            )
        })?;

        let initial_value = encode_session_update(&session);
        if let Some(sink) = self.wire_sink.as_ref() {
            sink("send", &sanitize_wire_json(&initial_value));
        }
        let initial_update = initial_value.to_string();
        ws.send(Message::text(initial_update))
            .await
            .map_err(|error| {
                ProviderError::Connection(
                    redactor.redact(&format!("failed to send initial session.update: {error}")),
                )
            })?;

        let (command_tx, command_rx) = mpsc::channel(DASHSCOPE_COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(DASHSCOPE_EVENT_CHANNEL_CAPACITY);
        let provider_name = self.provider_name.clone();
        let model = self.model.clone();
        tokio::spawn(run_connection_task(
            ws,
            command_rx,
            event_tx,
            redactor,
            provider_name,
            model,
            redacted_url,
            self.wire_sink.clone(),
        ));

        Ok(RealtimeConnection::from_channels(command_tx, event_rx))
    }
}

impl RealtimeProvider for DashScopeRealtimeProvider {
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
        Box::pin(async move { self.connect_inner(session).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_core::config::{RealtimeProviderConfig, VadMode};
    use dive_core::secret::SecretString;

    use crate::realtime::{RealtimeModality, RealtimeSessionConfig};

    #[tokio::test]
    async fn connect_with_empty_api_key_fails_before_network() {
        let provider = DashScopeRealtimeProvider::new(
            "dashscope".to_owned(),
            RealtimeProviderConfig {
                kind: "qwen_omni_realtime".to_owned(),
                workspace_id: Some(SecretString::new("ws-fake")),
                api_key: SecretString::new("   "),
                endpoint: "ws://127.0.0.1:1/realtime".to_owned(),
                model: "test-model".to_owned(),
                vad_mode: Some(VadMode::SemanticVad),
                voice: Some("Cherry".to_owned()),
                thinking: None,
                session_header: None,
            },
        );
        let session = RealtimeSessionConfig {
            modalities: vec![RealtimeModality::Text],
            instructions: None,
            voice: None,
            input_audio_format: None,
            vad_mode: VadMode::SemanticVad,
            tools: Vec::new(),
        };
        match provider.connect(session).await {
            Err(ProviderError::Authentication(_)) => {}
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("empty api key must not connect"),
        }
    }
}
