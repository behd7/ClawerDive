//! Vendor-neutral asynchronous realtime provider contract.
//!
//! The contract supports full-duplex interaction: session updates, image and
//! PCM uploads, text/function-call items, response cancellation and a
//! tolerant stream of downstream events. Concrete vendor adapters (such as
//! DashScope) implement [`RealtimeProvider`].

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::error::ProviderError;

pub use dive_core::config::VadMode;

/// Optional sanitized wire event callback: `(direction, payload)`.
pub type WireTraceSink = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// Provider-reported token usage for one LLM request/response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
}

/// Boxed, sendable future used to keep [`RealtimeProvider`] object-safe
/// without proc macros.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Modalities requested for a realtime session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RealtimeModality {
    Text,
    Audio,
}

impl RealtimeModality {
    /// Wire-format modality name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Audio => "audio",
        }
    }
}

/// Vendor-neutral function tool definition.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON Schema describing the tool parameters.
    pub parameters: Value,
}

/// Vendor-neutral realtime session configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct RealtimeSessionConfig {
    pub modalities: Vec<RealtimeModality>,
    pub instructions: Option<String>,
    pub voice: Option<String>,
    pub input_audio_format: Option<String>,
    pub vad_mode: VadMode,
    pub tools: Vec<ToolDefinition>,
}

/// A complete function-call request emitted by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments_json: String,
    pub item_id: Option<String>,
    pub response_id: Option<String>,
}

/// Result of executing a function call, sent back to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCallOutput {
    pub call_id: String,
    pub output: String,
}

/// Vendor-neutral downstream realtime events.
#[derive(Clone, PartialEq)]
pub enum RealtimeEvent {
    SessionCreated {
        session_id: Option<String>,
    },
    SessionUpdated {
        session_id: Option<String>,
    },
    SpeechStarted,
    SpeechStopped,
    TextDelta {
        delta: String,
        response_id: Option<String>,
    },
    TextDone {
        text: String,
        response_id: Option<String>,
    },
    AudioDelta {
        pcm_bytes: Vec<u8>,
        response_id: Option<String>,
    },
    AudioTranscriptDelta {
        delta: String,
        response_id: Option<String>,
    },
    FunctionCallArgumentsDelta {
        call_id: Option<String>,
        name: Option<String>,
        delta: String,
    },
    FunctionCallDone(FunctionCallRequest),
    ResponseDone {
        response_id: Option<String>,
        status: Option<String>,
        usage: Option<TokenUsage>,
    },
    Error {
        code: Option<String>,
        message: String,
    },
    Unknown {
        event_type: String,
        raw: Value,
    },
}

impl fmt::Debug for RealtimeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionCreated { session_id } => f
                .debug_struct("SessionCreated")
                .field("session_id", session_id)
                .finish(),
            Self::SessionUpdated { session_id } => f
                .debug_struct("SessionUpdated")
                .field("session_id", session_id)
                .finish(),
            Self::SpeechStarted => f.write_str("SpeechStarted"),
            Self::SpeechStopped => f.write_str("SpeechStopped"),
            Self::TextDelta { delta, response_id } => f
                .debug_struct("TextDelta")
                .field("delta_len", &delta.chars().count())
                .field("response_id", response_id)
                .finish(),
            Self::TextDone { text, response_id } => f
                .debug_struct("TextDone")
                .field("text_len", &text.chars().count())
                .field("response_id", response_id)
                .finish(),
            Self::AudioDelta {
                pcm_bytes,
                response_id,
            } => f
                .debug_struct("AudioDelta")
                .field("pcm_bytes_len", &pcm_bytes.len())
                .field("response_id", response_id)
                .finish(),
            Self::AudioTranscriptDelta { delta, response_id } => f
                .debug_struct("AudioTranscriptDelta")
                .field("delta_len", &delta.chars().count())
                .field("response_id", response_id)
                .finish(),
            Self::FunctionCallArgumentsDelta {
                call_id,
                name,
                delta,
            } => f
                .debug_struct("FunctionCallArgumentsDelta")
                .field("call_id", call_id)
                .field("name", name)
                .field("delta_len", &delta.chars().count())
                .finish(),
            Self::FunctionCallDone(request) => {
                f.debug_tuple("FunctionCallDone").field(request).finish()
            }
            Self::ResponseDone {
                response_id,
                status,
                usage,
            } => f
                .debug_struct("ResponseDone")
                .field("response_id", response_id)
                .field("status", status)
                .field("usage", usage)
                .finish(),
            Self::Error { code, message } => f
                .debug_struct("Error")
                .field("code", code)
                .field("message", message)
                .finish(),
            Self::Unknown { event_type, raw } => f
                .debug_struct("Unknown")
                .field("event_type", event_type)
                .field("raw", raw)
                .finish(),
        }
    }
}

/// One extra image attached to the next outbound request (for example a
/// high-resolution zoomed region crop).
///
/// `Debug` only reports the caption length and byte length, never the caption
/// text or raw JPEG bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct ExtraImage {
    pub caption: String,
    pub jpeg_bytes: Vec<u8>,
}

impl fmt::Debug for ExtraImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtraImage")
            .field("caption_len", &self.caption.chars().count())
            .field("jpeg_bytes_len", &self.jpeg_bytes.len())
            .finish()
    }
}

/// One-shot overrides applied to the next outbound request only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NextRequestOptions {
    /// One-shot override for the next outbound request's `thinking` mode
    /// (e.g. `Some("enabled")` or `Some("disabled")`). Reverts to provider
    /// default after that single request.
    pub thinking: Option<String>,
    /// One-shot flag to omit tool definitions on the next outbound request
    /// so the model emits a clean text-only response (e.g. round-budget wrap-up).
    pub disable_tools: bool,
    /// Optional transient note appended to the next outbound user/observation
    /// message (e.g. pinned task-plan progress board & budget warning),
    /// keeping the static system prompt immutable for KV prompt-cache hits.
    pub observation_note: Option<String>,
    /// Extra images attached to the next outbound user/observation message
    /// (for example a zoomed region crop with optional SoM marks).
    pub extra_images: Vec<ExtraImage>,
}

impl NextRequestOptions {
    /// Returns `true` when no field would change the next request (blank
    /// thinking / observation notes and empty extra images count as unset).
    pub fn is_empty(&self) -> bool {
        self.thinking
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && !self.disable_tools
            && self
                .observation_note
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
            && self
                .extra_images
                .iter()
                .all(|image| image.jpeg_bytes.is_empty())
    }
}

/// Upstream commands sent over a realtime connection.
pub enum RealtimeCommand {
    UpdateSession(RealtimeSessionConfig),
    SendImageJpeg(Vec<u8>),
    SendAudioPcm(Vec<u8>),
    SendText {
        text: String,
        trigger_response: bool,
    },
    SendFunctionCallOutput {
        output: FunctionCallOutput,
        trigger_response: bool,
    },
    SetNextRequestOptions(NextRequestOptions),
    CancelResponse,
    Close,
}

impl fmt::Debug for RealtimeCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpdateSession(config) => f.debug_tuple("UpdateSession").field(config).finish(),
            Self::SendImageJpeg(bytes) => f
                .debug_tuple("SendImageJpeg")
                .field(&format_args!("{} bytes", bytes.len()))
                .finish(),
            Self::SendAudioPcm(bytes) => f
                .debug_tuple("SendAudioPcm")
                .field(&format_args!("{} bytes", bytes.len()))
                .finish(),
            Self::SendText {
                text,
                trigger_response,
            } => f
                .debug_struct("SendText")
                .field("text_len", &text.chars().count())
                .field("trigger_response", trigger_response)
                .finish(),
            Self::SendFunctionCallOutput {
                output,
                trigger_response,
            } => f
                .debug_struct("SendFunctionCallOutput")
                .field("call_id", &output.call_id)
                .field("output_len", &output.output.chars().count())
                .field("trigger_response", trigger_response)
                .finish(),
            Self::SetNextRequestOptions(options) => f
                .debug_struct("SetNextRequestOptions")
                .field("thinking", &options.thinking)
                .field("disable_tools", &options.disable_tools)
                .field(
                    "observation_note_len",
                    &options
                        .observation_note
                        .as_deref()
                        .map(|note| note.chars().count())
                        .unwrap_or(0),
                )
                .field("extra_images_count", &options.extra_images.len())
                .finish(),
            Self::CancelResponse => f.write_str("CancelResponse"),
            Self::Close => f.write_str("Close"),
        }
    }
}

/// Cloneable command sender half of a realtime connection.
#[derive(Clone)]
pub struct RealtimeSender {
    tx: mpsc::Sender<RealtimeCommand>,
}

impl RealtimeSender {
    async fn send_command(&self, command: RealtimeCommand) -> Result<(), ProviderError> {
        self.tx.send(command).await.map_err(|_| {
            ProviderError::Connection("realtime provider connection is closed".to_owned())
        })
    }

    /// Replace the session configuration with the provider.
    pub async fn update_session(&self, config: RealtimeSessionConfig) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::UpdateSession(config))
            .await
    }

    /// Upload one JPEG image frame.
    pub async fn send_image_jpeg(&self, jpeg_bytes: Vec<u8>) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::SendImageJpeg(jpeg_bytes))
            .await
    }

    /// Upload one PCM audio chunk (16 kHz mono 16-bit little-endian).
    pub async fn send_audio_pcm(&self, pcm_bytes: Vec<u8>) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::SendAudioPcm(pcm_bytes))
            .await
    }

    /// Send a user text message and optionally request a model response.
    pub async fn send_text(
        &self,
        text: impl Into<String>,
        trigger_response: bool,
    ) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::SendText {
            text: text.into(),
            trigger_response,
        })
        .await
    }

    /// Send a function-call result and optionally request a model response.
    pub async fn send_function_call_output(
        &self,
        output: FunctionCallOutput,
        trigger_response: bool,
    ) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::SendFunctionCallOutput {
            output,
            trigger_response,
        })
        .await
    }

    /// Cancel the currently running model response.
    pub async fn cancel_response(&self) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::CancelResponse).await
    }

    /// Queue one-shot overrides applied to the next outbound request only.
    pub async fn set_next_request_options(
        &self,
        options: NextRequestOptions,
    ) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::SetNextRequestOptions(options))
            .await
    }

    /// Send a WebSocket close frame and stop the connection tasks.
    pub async fn close(&self) -> Result<(), ProviderError> {
        self.send_command(RealtimeCommand::Close).await
    }
}

/// Downstream realtime event stream.
pub struct RealtimeEventStream {
    rx: mpsc::Receiver<RealtimeEvent>,
}

impl RealtimeEventStream {
    /// Receive the next event; `None` once the connection task has ended.
    pub async fn recv(&mut self) -> Option<RealtimeEvent> {
        self.rx.recv().await
    }
}

/// Connected realtime session supporting `split()` into independent halves.
pub struct RealtimeConnection {
    sender: RealtimeSender,
    events: RealtimeEventStream,
}

impl RealtimeConnection {
    /// Build a connection from in-memory channels (useful for mock tests in
    /// Phase 1D and core orchestration tests).
    pub fn from_channels(
        command_tx: mpsc::Sender<RealtimeCommand>,
        event_rx: mpsc::Receiver<RealtimeEvent>,
    ) -> Self {
        Self {
            sender: RealtimeSender { tx: command_tx },
            events: RealtimeEventStream { rx: event_rx },
        }
    }

    /// Split into a cloneable sender and an event stream.
    pub fn split(self) -> (RealtimeSender, RealtimeEventStream) {
        (self.sender, self.events)
    }
}

/// Minimal contract for a realtime multimodal provider.
pub trait RealtimeProvider: Send + Sync {
    /// Provider instance name from configuration.
    fn provider_name(&self) -> &str;

    /// Model identifier configured for this provider.
    fn model_name(&self) -> &str;

    /// Establish a WebSocket session and send the initial `session.update`.
    fn connect(
        &self,
        session: RealtimeSessionConfig,
    ) -> BoxFuture<'_, Result<RealtimeConnection, ProviderError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn from_channels_round_trips_commands_and_events() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<RealtimeCommand>(4);
        let (event_tx, event_rx) = mpsc::channel::<RealtimeEvent>(4);
        let connection = RealtimeConnection::from_channels(cmd_tx, event_rx);
        let (sender, mut events) = connection.split();

        sender
            .send_image_jpeg(vec![1, 2, 3])
            .await
            .expect("command queued");
        match cmd_rx.recv().await.expect("command available") {
            RealtimeCommand::SendImageJpeg(bytes) => assert_eq!(bytes, vec![1, 2, 3]),
            other => panic!("unexpected command: {other:?}"),
        }

        event_tx
            .send(RealtimeEvent::SpeechStarted)
            .await
            .expect("event queued");
        assert_eq!(events.recv().await, Some(RealtimeEvent::SpeechStarted));
        drop(event_tx);
        assert_eq!(events.recv().await, None);
    }

    #[tokio::test]
    async fn sending_on_closed_connection_returns_connection_error() {
        let (cmd_tx, cmd_rx) = mpsc::channel::<RealtimeCommand>(1);
        drop(cmd_rx);
        let (_event_tx, event_rx) = mpsc::channel::<RealtimeEvent>(1);
        let connection = RealtimeConnection::from_channels(cmd_tx, event_rx);
        let (sender, _events) = connection.split();

        let error = sender
            .cancel_response()
            .await
            .expect_err("closed channel must fail");
        assert!(matches!(error, ProviderError::Connection(_)));
    }

    #[test]
    fn next_request_options_is_empty_treats_blank_text_as_unset() {
        assert!(NextRequestOptions::default().is_empty());
        assert!(NextRequestOptions {
            thinking: Some("   ".to_owned()),
            disable_tools: false,
            observation_note: Some("\n\t".to_owned()),
            extra_images: Vec::new(),
        }
        .is_empty());
        assert!(!NextRequestOptions {
            thinking: Some("enabled".to_owned()),
            ..NextRequestOptions::default()
        }
        .is_empty());
        assert!(!NextRequestOptions {
            disable_tools: true,
            ..NextRequestOptions::default()
        }
        .is_empty());
        assert!(!NextRequestOptions {
            observation_note: Some("任务板".to_owned()),
            ..NextRequestOptions::default()
        }
        .is_empty());
    }

    #[test]
    fn set_next_request_options_debug_reports_only_note_length() {
        let secret_note = "用户私密任务板内容：密码是 hunter2";
        let command = RealtimeCommand::SetNextRequestOptions(NextRequestOptions {
            thinking: Some("enabled".to_owned()),
            disable_tools: true,
            observation_note: Some(secret_note.to_owned()),
            extra_images: Vec::new(),
        });
        let debug = format!("{command:?}");
        assert!(debug.contains("SetNextRequestOptions"));
        assert!(debug.contains("thinking: Some(\"enabled\")"));
        assert!(debug.contains("disable_tools: true"));
        assert!(debug.contains(&format!(
            "observation_note_len: {}",
            secret_note.chars().count()
        )));
        assert!(!debug.contains("hunter2"));
        assert!(!debug.contains("私密任务板"));
    }

    #[tokio::test]
    async fn set_next_request_options_queues_command_in_order() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<RealtimeCommand>(4);
        let (event_tx, event_rx) = mpsc::channel::<RealtimeEvent>(4);
        drop(event_tx);
        let connection = RealtimeConnection::from_channels(cmd_tx, event_rx);
        let (sender, _events) = connection.split();
        let options = NextRequestOptions {
            thinking: Some("enabled".to_owned()),
            disable_tools: true,
            observation_note: Some("任务板".to_owned()),
            extra_images: Vec::new(),
        };
        sender
            .set_next_request_options(options.clone())
            .await
            .expect("options queued");
        match cmd_rx.recv().await.expect("command available") {
            RealtimeCommand::SetNextRequestOptions(received) => assert_eq!(received, options),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn extra_image_debug_never_leaks_caption_or_bytes() {
        let image = ExtraImage {
            caption: "秘密局部标题 hunter2".to_owned(),
            jpeg_bytes: vec![0xFF, 0xD8, 0xAB, 0xCD, 0xD9],
        };
        let debug = format!("{image:?}");
        assert!(debug.contains("ExtraImage"));
        assert!(debug.contains(&format!("caption_len: {}", image.caption.chars().count())));
        assert!(debug.contains("jpeg_bytes_len: 5"));
        assert!(!debug.contains("hunter2"));
        assert!(!debug.contains("秘密局部"));
        assert!(!debug.contains("171"));
        assert!(!debug.contains("205"));
    }

    #[test]
    fn next_request_options_is_empty_accounts_for_extra_images() {
        assert!(NextRequestOptions {
            extra_images: vec![ExtraImage {
                caption: "caption only".to_owned(),
                jpeg_bytes: Vec::new(),
            }],
            ..NextRequestOptions::default()
        }
        .is_empty());
        let with_image = NextRequestOptions {
            extra_images: vec![ExtraImage {
                caption: "放大图".to_owned(),
                jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
            }],
            ..NextRequestOptions::default()
        };
        assert!(!with_image.is_empty());

        let command = RealtimeCommand::SetNextRequestOptions(NextRequestOptions {
            thinking: None,
            disable_tools: false,
            observation_note: Some("任务板".to_owned()),
            extra_images: vec![
                ExtraImage {
                    caption: "secRET_caption".to_owned(),
                    jpeg_bytes: vec![1, 2, 3, 4],
                },
                ExtraImage {
                    caption: "second".to_owned(),
                    jpeg_bytes: vec![5],
                },
            ],
        });
        let debug = format!("{command:?}");
        assert!(debug.contains("extra_images_count: 2"));
        assert!(!debug.contains("secRET_caption"));
        assert!(!debug.contains("second"));
    }
}
