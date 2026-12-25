//! DashScope Qwen-Omni-Realtime wire protocol and secret-safe diagnostics.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Map, Value};

use dive_core::config::{RealtimeProviderConfig, VadMode};
use dive_core::secret::SecretString;

use crate::error::ProviderError;
use crate::realtime::{
    FunctionCallOutput, RealtimeEvent, RealtimeSessionConfig, TokenUsage, WireTraceSink,
};

/// Alibaba Cloud Bailian (DashScope) realtime provider configuration.
///
/// All endpoint/model/voice/VAD values come from [`RealtimeProviderConfig`];
/// no vendor model name or URL is hardcoded in this crate.
#[derive(Clone)]
pub struct DashScopeRealtimeProvider {
    pub(crate) provider_name: String,
    pub(crate) kind: String,
    pub(crate) workspace_id: Option<SecretString>,
    pub(crate) api_key: SecretString,
    pub(crate) endpoint: String,
    pub(crate) model: String,
    pub(crate) vad_mode: VadMode,
    pub(crate) voice: Option<String>,
    pub(crate) wire_sink: Option<WireTraceSink>,
}

impl fmt::Debug for DashScopeRealtimeProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashScopeRealtimeProvider")
            .field("provider_name", &self.provider_name)
            .field("kind", &self.kind)
            .field("workspace_id", &"[REDACTED]")
            .field("api_key", &"[REDACTED]")
            .field("endpoint", &self.redact_text(&self.endpoint))
            .field("model", &self.model)
            .field("vad_mode", &self.vad_mode)
            .field("voice", &self.voice)
            .finish()
    }
}

impl DashScopeRealtimeProvider {
    /// Build a provider from its configuration key and typed config entry.
    pub fn new(provider_name: String, config: RealtimeProviderConfig) -> Self {
        Self {
            provider_name,
            kind: config.kind,
            workspace_id: config.workspace_id,
            api_key: config.api_key,
            endpoint: config.endpoint,
            model: config.model,
            vad_mode: config.vad_mode.unwrap_or(VadMode::SemanticVad),
            voice: config.voice,
            wire_sink: None,
        }
    }

    /// Attach an optional sanitized wire trace callback.
    pub fn with_wire_sink(mut self, sink: WireTraceSink) -> Self {
        self.wire_sink = Some(sink);
        self
    }

    /// Provider instance name from configuration.
    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    /// Configured model identifier.
    pub fn model_name(&self) -> &str {
        &self.model
    }

    /// Replace real secrets in arbitrary diagnostic text.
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

    /// Resolve the configured endpoint into a concrete WebSocket URL.
    ///
    /// * replaces `{workspace_id}` with the configured workspace id;
    /// * appends `model=<model>` when no `model` query parameter exists;
    /// * accepts only `ws://` and `wss://` schemes (`ws://` enables local
    ///   loopback integration tests).
    pub fn resolve_ws_url(&self) -> Result<String, ProviderError> {
        let mut url = self.endpoint.trim().to_owned();
        if url.is_empty() {
            return Err(ProviderError::Protocol(
                "DashScope realtime endpoint must not be empty".to_owned(),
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
                        "DashScope workspace_id is required by the endpoint placeholder".to_owned(),
                    )
                })?;
            url = url.replace("{workspace_id}", workspace_id);
        }

        let model = self.model.trim();
        if model.is_empty() {
            return Err(ProviderError::Protocol(
                "DashScope realtime model must not be empty".to_owned(),
            ));
        }
        if !url_has_model_query(&url) {
            if url.contains('?') {
                if !url.ends_with('?') && !url.ends_with('&') {
                    url.push('&');
                }
            } else {
                url.push('?');
            }
            url.push_str("model=");
            url.push_str(model);
        }

        let lower = url.to_ascii_lowercase();
        let rest = if lower.starts_with("wss://") {
            &url["wss://".len()..]
        } else if lower.starts_with("ws://") {
            &url["ws://".len()..]
        } else {
            return Err(ProviderError::Protocol(
                "DashScope realtime endpoint must use ws:// or wss://".to_owned(),
            ));
        };
        if rest.is_empty() || rest.starts_with('/') {
            return Err(ProviderError::Protocol(
                "DashScope realtime endpoint has no host".to_owned(),
            ));
        }
        Ok(url)
    }

    /// Resolved WebSocket URL with all secret values replaced by `[REDACTED]`.
    pub fn redacted_ws_url(&self) -> Result<String, ProviderError> {
        let resolved = self.resolve_ws_url()?;
        Ok(self.redact_text(&resolved))
    }
}

fn url_has_model_query(url: &str) -> bool {
    match url.split_once('?') {
        Some((_, query)) => query.split('&').any(|pair| {
            pair.split_once('=')
                .map(|(key, _)| key == "model")
                .unwrap_or(pair == "model")
        }),
        None => false,
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Encode a `session.update` event.
pub fn encode_session_update(config: &RealtimeSessionConfig) -> Value {
    let modalities: Vec<&str> = config
        .modalities
        .iter()
        .map(|modality| modality.as_str())
        .collect();
    let mut session = Map::new();
    session.insert("modalities".to_owned(), json!(modalities));
    if let Some(instructions) = &config.instructions {
        session.insert("instructions".to_owned(), json!(instructions));
    }
    if let Some(voice) = &config.voice {
        session.insert("voice".to_owned(), json!(voice));
    }
    session.insert(
        "input_audio_format".to_owned(),
        json!(config.input_audio_format.as_deref().unwrap_or("pcm")),
    );
    let turn_detection = match config.vad_mode {
        VadMode::SemanticVad => json!({"type": "semantic_vad"}),
        VadMode::ServerVad => json!({"type": "server_vad"}),
        VadMode::Manual => Value::Null,
    };
    session.insert("turn_detection".to_owned(), turn_detection);
    if !config.tools.is_empty() {
        let tools: Vec<Value> = config
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect();
        session.insert("tools".to_owned(), Value::Array(tools));
    }
    json!({
        "type": "session.update",
        "session": Value::Object(session),
    })
}

/// Encode an `input_image_buffer.append` event with base64 JPEG data.
pub fn encode_image_append(jpeg_bytes: &[u8]) -> Value {
    json!({
        "type": "input_image_buffer.append",
        "image": encode_base64(jpeg_bytes),
    })
}

/// Encode an `input_audio_buffer.append` event with base64 PCM data.
pub fn encode_audio_append(pcm_bytes: &[u8]) -> Value {
    json!({
        "type": "input_audio_buffer.append",
        "audio": encode_base64(pcm_bytes),
    })
}

/// Encode a user text message item.
pub fn encode_text_item(text: &str) -> Value {
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": text,
            }],
        },
    })
}

/// Encode a `function_call_output` conversation item.
pub fn encode_function_call_output(output: &FunctionCallOutput) -> Value {
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "function_call_output",
            "call_id": output.call_id,
            "output": output.output,
        },
    })
}

/// Encode a `response.create` event.
pub fn encode_response_create() -> Value {
    json!({"type": "response.create"})
}

/// Encode a `response.cancel` event.
pub fn encode_response_cancel() -> Value {
    json!({"type": "response.cancel"})
}

fn get_u64(value: &Value, path: &[&str]) -> Option<u64> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_u64()
}

fn parse_response_usage(value: &Value) -> Option<TokenUsage> {
    let response = value.get("response").unwrap_or(value);
    let usage = response.get("usage").or_else(|| value.get("usage"))?;
    if !usage.is_object() {
        return None;
    }
    Some(TokenUsage {
        prompt_tokens: get_u64(usage, &["input_tokens"])
            .or_else(|| get_u64(usage, &["prompt_tokens"])),
        completion_tokens: get_u64(usage, &["output_tokens"])
            .or_else(|| get_u64(usage, &["completion_tokens"])),
        total_tokens: get_u64(usage, &["total_tokens"]),
        cached_tokens: get_u64(usage, &["input_token_details", "cached_tokens"])
            .or_else(|| get_u64(usage, &["prompt_tokens_details", "cached_tokens"]))
            .or_else(|| get_u64(usage, &["cached_tokens"])),
    })
}

fn get_string(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    match current {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn parse_arguments(value: &Value) -> String {
    let raw = value
        .get("arguments")
        .or_else(|| value.get("item").and_then(|item| item.get("arguments")));
    match raw {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => "{}".to_owned(),
    }
}

/// Parse one server-side JSON text frame into a tolerant [`RealtimeEvent`].
pub fn parse_server_event(raw: &str) -> Result<RealtimeEvent, ProviderError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| ProviderError::Protocol(format!("invalid server event JSON: {error}")))?;
    let event_type = value.get("type").and_then(Value::as_str).ok_or_else(|| {
        ProviderError::Protocol("server event is missing string `type`".to_owned())
    })?;

    let event = match event_type {
        "session.created" => RealtimeEvent::SessionCreated {
            session_id: get_string(&value, &["session", "id"])
                .or_else(|| get_string(&value, &["session_id"])),
        },
        "session.updated" => RealtimeEvent::SessionUpdated {
            session_id: get_string(&value, &["session", "id"])
                .or_else(|| get_string(&value, &["session_id"])),
        },
        "input_audio_buffer.speech_started" | "speech_started" => RealtimeEvent::SpeechStarted,
        "input_audio_buffer.speech_stopped" | "speech_stopped" => RealtimeEvent::SpeechStopped,
        "response.text.delta" => RealtimeEvent::TextDelta {
            delta: get_string(&value, &["delta"]).unwrap_or_default(),
            response_id: get_string(&value, &["response_id"]),
        },
        "response.text.done" => RealtimeEvent::TextDone {
            text: get_string(&value, &["text"])
                .or_else(|| get_string(&value, &["delta"]))
                .unwrap_or_default(),
            response_id: get_string(&value, &["response_id"]),
        },
        "response.audio.delta" => {
            let delta = get_string(&value, &["delta"]).ok_or_else(|| {
                ProviderError::Protocol("response.audio.delta is missing string `delta`".to_owned())
            })?;
            let pcm_bytes = STANDARD.decode(delta.as_bytes()).map_err(|error| {
                ProviderError::Protocol(format!("invalid base64 in response.audio.delta: {error}"))
            })?;
            RealtimeEvent::AudioDelta {
                pcm_bytes,
                response_id: get_string(&value, &["response_id"]),
            }
        }
        "response.audio_transcript.delta" => RealtimeEvent::AudioTranscriptDelta {
            delta: get_string(&value, &["delta"]).unwrap_or_default(),
            response_id: get_string(&value, &["response_id"]),
        },
        "response.function_call_arguments.delta" => RealtimeEvent::FunctionCallArgumentsDelta {
            call_id: get_string(&value, &["call_id"]),
            name: get_string(&value, &["name"]),
            delta: get_string(&value, &["delta"]).unwrap_or_default(),
        },
        "response.function_call_arguments.done" => {
            RealtimeEvent::FunctionCallDone(crate::realtime::FunctionCallRequest {
                call_id: get_string(&value, &["call_id"])
                    .or_else(|| get_string(&value, &["item", "call_id"]))
                    .unwrap_or_default(),
                name: get_string(&value, &["name"])
                    .or_else(|| get_string(&value, &["item", "name"]))
                    .unwrap_or_default(),
                arguments_json: parse_arguments(&value),
                item_id: get_string(&value, &["item_id"]),
                response_id: get_string(&value, &["response_id"]),
            })
        }
        "response.done" => RealtimeEvent::ResponseDone {
            response_id: get_string(&value, &["response_id"])
                .or_else(|| get_string(&value, &["response", "id"])),
            status: get_string(&value, &["status"])
                .or_else(|| get_string(&value, &["response", "status"])),
            usage: parse_response_usage(&value),
        },
        "error" => {
            let code =
                get_string(&value, &["error", "code"]).or_else(|| get_string(&value, &["code"]));
            let message = get_string(&value, &["error", "message"])
                .or_else(|| get_string(&value, &["message"]))
                .or_else(|| get_string(&value, &["error"]))
                .unwrap_or_else(|| "unknown provider error".to_owned());
            RealtimeEvent::Error { code, message }
        }
        other => RealtimeEvent::Unknown {
            event_type: other.to_owned(),
            raw: value.clone(),
        },
    };
    Ok(event)
}

fn sanitize_value(value: &Value, audio_context: bool) -> Value {
    match value {
        Value::Object(map) => {
            let is_audio_event = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|event_type| event_type.contains("audio"));
            let child_audio_context = audio_context || is_audio_event;
            let mut sanitized = Map::new();
            for (key, item) in map {
                let lower = key.to_ascii_lowercase();
                if matches!(lower.as_str(), "api_key" | "authorization" | "workspace_id") {
                    sanitized.insert(key.clone(), Value::String("[REDACTED]".to_owned()));
                    continue;
                }
                if matches!(lower.as_str(), "image" | "audio") {
                    if let Some(text) = item.as_str() {
                        sanitized.insert(
                            key.clone(),
                            Value::String(format!(
                                "[REDACTED_MEDIA:{}_chars]",
                                text.chars().count()
                            )),
                        );
                        continue;
                    }
                }
                if lower == "delta" && child_audio_context {
                    if let Some(text) = item.as_str() {
                        sanitized.insert(
                            key.clone(),
                            Value::String(format!(
                                "[REDACTED_MEDIA:{}_chars]",
                                text.chars().count()
                            )),
                        );
                        continue;
                    }
                }
                sanitized.insert(key.clone(), sanitize_value(item, child_audio_context));
            }
            Value::Object(sanitized)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_value(item, audio_context))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Recursively redact secrets and raw media/base64 payloads from wire JSON.
///
/// * `api_key`, `authorization` and `workspace_id` values become `"[REDACTED]"`;
/// * `image` / `audio` string payloads and audio-event `delta` base64 payloads
///   become `"[REDACTED_MEDIA:<len>_chars]"`.
pub fn sanitize_wire_json(value: &Value) -> Value {
    sanitize_value(value, false)
}

/// Optional bounded in-memory recorder for sanitized wire events.
#[derive(Debug, Clone)]
pub struct WireEventRecorder {
    events: Arc<Mutex<VecDeque<Value>>>,
    capacity: usize,
}

impl WireEventRecorder {
    /// Create a recorder keeping at most `capacity` sanitized events.
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Arc::new(Mutex::new(VecDeque::new())),
            capacity: capacity.max(1),
        }
    }

    /// Parse and record one raw wire JSON text frame (invalid JSON ignored).
    pub fn record(&self, raw: &str) {
        if let Ok(value) = serde_json::from_str::<Value>(raw) {
            self.record_value(&value);
        }
    }

    /// Sanitize and record one already-parsed wire JSON value.
    pub fn record_value(&self, value: &Value) {
        let sanitized = sanitize_wire_json(value);
        if let Ok(mut events) = self.events.lock() {
            if events.len() >= self.capacity {
                events.pop_front();
            }
            events.push_back(sanitized);
        }
    }

    /// Snapshot of recorded sanitized events in chronological order.
    pub fn snapshot(&self) -> Vec<Value> {
        self.events
            .lock()
            .map(|events| events.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Number of recorded events.
    pub fn len(&self) -> usize {
        self.events.lock().map(|events| events.len()).unwrap_or(0)
    }

    /// Whether no events have been recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for WireEventRecorder {
    fn default() -> Self {
        Self::new(256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realtime::{
        FunctionCallOutput, FunctionCallRequest, RealtimeEvent, RealtimeModality,
        RealtimeSessionConfig, ToolDefinition,
    };

    const FAKE_API_KEY: &str = "sk-fake-secret-key-do-not-leak";
    const FAKE_WORKSPACE_ID: &str = "ws-fake-secret-workspace";

    fn provider_with(
        endpoint: &str,
        model: &str,
        workspace_id: &str,
        api_key: &str,
    ) -> DashScopeRealtimeProvider {
        DashScopeRealtimeProvider::new(
            "dashscope".to_owned(),
            RealtimeProviderConfig {
                kind: "qwen_omni_realtime".to_owned(),
                workspace_id: Some(SecretString::new(workspace_id)),
                api_key: SecretString::new(api_key),
                endpoint: endpoint.to_owned(),
                model: model.to_owned(),
                vad_mode: Some(VadMode::SemanticVad),
                voice: Some("Cherry".to_owned()),
                thinking: None,
                session_header: None,
            },
        )
    }

    fn sample_session(vad_mode: VadMode) -> RealtimeSessionConfig {
        RealtimeSessionConfig {
            modalities: vec![RealtimeModality::Text, RealtimeModality::Audio],
            instructions: Some("Be concise.".to_owned()),
            voice: Some("Cherry".to_owned()),
            input_audio_format: None,
            vad_mode,
            tools: vec![ToolDefinition {
                name: "desktop_click".to_owned(),
                description: "Click a UI target".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {"target": {"type": "string"}},
                    "required": ["target"]
                }),
            }],
        }
    }

    #[test]
    fn resolves_workspace_placeholder_and_model_query() {
        let provider = provider_with(
            "wss://{workspace_id}.cn-beijing.example/api-ws/v1/realtime",
            "test-model",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        assert_eq!(
            provider.resolve_ws_url().expect("url resolves"),
            format!(
                "wss://{FAKE_WORKSPACE_ID}.cn-beijing.example/api-ws/v1/realtime?model=test-model"
            )
        );

        let with_query = provider_with(
            "wss://host.example/realtime?region=cn",
            "m1",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        assert_eq!(
            with_query.resolve_ws_url().expect("url resolves"),
            "wss://host.example/realtime?region=cn&model=m1"
        );

        let existing_model = provider_with(
            "ws://127.0.0.1:9000/realtime?model=preset",
            "ignored-model",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        assert_eq!(
            existing_model.resolve_ws_url().expect("url resolves"),
            "ws://127.0.0.1:9000/realtime?model=preset"
        );

        let trailing_question = provider_with(
            "ws://127.0.0.1:9000/realtime?",
            "m2",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        assert_eq!(
            trailing_question.resolve_ws_url().expect("url resolves"),
            "ws://127.0.0.1:9000/realtime?model=m2"
        );
    }

    #[test]
    fn rejects_missing_workspace_empty_model_and_bad_scheme() {
        let missing_workspace = provider_with(
            "wss://{workspace_id}.example/realtime",
            "m1",
            "   ",
            FAKE_API_KEY,
        );
        assert!(matches!(
            missing_workspace.resolve_ws_url(),
            Err(ProviderError::Authentication(_))
        ));

        let empty_model = provider_with(
            "wss://host.example/realtime",
            "   ",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        assert!(matches!(
            empty_model.resolve_ws_url(),
            Err(ProviderError::Protocol(_))
        ));

        let bad_scheme = provider_with(
            "https://host.example/realtime",
            "m1",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        assert!(matches!(
            bad_scheme.resolve_ws_url(),
            Err(ProviderError::Protocol(_))
        ));
    }

    #[test]
    fn redacts_workspace_api_key_in_url_and_debug() {
        let provider = provider_with(
            "wss://{workspace_id}.cn-beijing.example/realtime",
            "test-model",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        let redacted_url = provider.redacted_ws_url().expect("redacted url");
        assert!(redacted_url.contains("[REDACTED]"));
        assert!(redacted_url.contains("model=test-model"));
        assert!(!redacted_url.contains(FAKE_WORKSPACE_ID));
        assert!(!redacted_url.contains(FAKE_API_KEY));

        let debug = format!("{provider:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(FAKE_WORKSPACE_ID));
        assert!(!debug.contains(FAKE_API_KEY));

        // Even if a misconfigured endpoint embeds secrets, diagnostics redact them.
        let embedded = provider_with(
            &format!("wss://{FAKE_WORKSPACE_ID}.example/{FAKE_API_KEY}/realtime"),
            "test-model",
            FAKE_WORKSPACE_ID,
            FAKE_API_KEY,
        );
        let embedded_debug = format!("{embedded:?}");
        assert!(!embedded_debug.contains(FAKE_WORKSPACE_ID));
        assert!(!embedded_debug.contains(FAKE_API_KEY));
        let embedded_redacted = embedded.redacted_ws_url().expect("redacted url");
        assert!(!embedded_redacted.contains(FAKE_WORKSPACE_ID));
        assert!(!embedded_redacted.contains(FAKE_API_KEY));
    }

    #[test]
    fn encodes_session_update_for_all_vad_modes_and_tools() {
        let semantic = encode_session_update(&sample_session(VadMode::SemanticVad));
        assert_eq!(semantic["type"], "session.update");
        assert_eq!(semantic["session"]["modalities"], json!(["text", "audio"]));
        assert_eq!(semantic["session"]["instructions"], "Be concise.");
        assert_eq!(semantic["session"]["voice"], "Cherry");
        assert_eq!(semantic["session"]["input_audio_format"], "pcm");
        assert_eq!(
            semantic["session"]["turn_detection"],
            json!({"type": "semantic_vad"})
        );
        assert_eq!(
            semantic["session"]["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "desktop_click",
                    "description": "Click a UI target",
                    "parameters": {
                        "type": "object",
                        "properties": {"target": {"type": "string"}},
                        "required": ["target"]
                    }
                }
            }])
        );

        let server = encode_session_update(&sample_session(VadMode::ServerVad));
        assert_eq!(
            server["session"]["turn_detection"],
            json!({"type": "server_vad"})
        );
        let manual = encode_session_update(&sample_session(VadMode::Manual));
        assert!(manual["session"]["turn_detection"].is_null());

        let mut minimal = sample_session(VadMode::SemanticVad);
        minimal.modalities = vec![RealtimeModality::Text];
        minimal.instructions = None;
        minimal.voice = None;
        minimal.input_audio_format = Some("pcm16".to_owned());
        minimal.tools.clear();
        let minimal_json = encode_session_update(&minimal);
        assert_eq!(minimal_json["session"]["modalities"], json!(["text"]));
        assert_eq!(minimal_json["session"]["input_audio_format"], "pcm16");
        assert!(minimal_json["session"].get("tools").is_none());
        assert!(minimal_json["session"].get("instructions").is_none());
        assert!(minimal_json["session"].get("voice").is_none());
    }

    #[test]
    fn encodes_media_text_and_control_events() {
        let image = encode_image_append(&[0xFF, 0xD8, 1, 2, 3]);
        assert_eq!(image["type"], "input_image_buffer.append");
        assert_eq!(image["image"], STANDARD.encode([0xFFu8, 0xD8, 1, 2, 3]));

        let audio = encode_audio_append(&[1, 2, 3, 4]);
        assert_eq!(audio["type"], "input_audio_buffer.append");
        assert_eq!(audio["audio"], STANDARD.encode([1u8, 2, 3, 4]));

        let text = encode_text_item("hello world");
        assert_eq!(text["type"], "conversation.item.create");
        assert_eq!(text["item"]["type"], "message");
        assert_eq!(text["item"]["role"], "user");
        assert_eq!(
            text["item"]["content"],
            json!([{"type": "input_text", "text": "hello world"}])
        );

        let output = encode_function_call_output(&FunctionCallOutput {
            call_id: "call_1".to_owned(),
            output: "{\"ok\":true}".to_owned(),
        });
        assert_eq!(
            output,
            json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{\"ok\":true}"
                }
            })
        );
        assert_eq!(encode_response_create(), json!({"type": "response.create"}));
        assert_eq!(encode_response_cancel(), json!({"type": "response.cancel"}));
    }

    #[test]
    fn parses_all_supported_downstream_events() {
        assert_eq!(
            parse_server_event(
                &json!({"type": "session.created", "session": {"id": "sess_1"}}).to_string()
            )
            .expect("session.created"),
            RealtimeEvent::SessionCreated {
                session_id: Some("sess_1".to_owned())
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "session.updated", "session_id": "sess_2", "extra": 1}).to_string()
            )
            .expect("session.updated"),
            RealtimeEvent::SessionUpdated {
                session_id: Some("sess_2".to_owned())
            }
        );
        assert_eq!(
            parse_server_event(r#"{"type":"input_audio_buffer.speech_started"}"#)
                .expect("speech started"),
            RealtimeEvent::SpeechStarted
        );
        assert_eq!(
            parse_server_event(r#"{"type":"input_audio_buffer.speech_stopped"}"#)
                .expect("speech stopped"),
            RealtimeEvent::SpeechStopped
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "response.text.delta", "delta": "Hel", "response_id": "resp_1", "ignored": true})
                    .to_string()
            )
            .expect("text delta"),
            RealtimeEvent::TextDelta {
                delta: "Hel".to_owned(),
                response_id: Some("resp_1".to_owned())
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "response.text.done", "text": "Hello", "response_id": "resp_1"})
                    .to_string()
            )
            .expect("text done"),
            RealtimeEvent::TextDone {
                text: "Hello".to_owned(),
                response_id: Some("resp_1".to_owned())
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "response.audio.delta", "delta": STANDARD.encode([9u8, 8, 7]), "response_id": "resp_a"})
                    .to_string()
            )
            .expect("audio delta"),
            RealtimeEvent::AudioDelta {
                pcm_bytes: vec![9, 8, 7],
                response_id: Some("resp_a".to_owned())
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "response.audio_transcript.delta", "delta": " transcription", "response_id": "resp_t"})
                    .to_string()
            )
            .expect("transcript delta"),
            RealtimeEvent::AudioTranscriptDelta {
                delta: " transcription".to_owned(),
                response_id: Some("resp_t".to_owned())
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "response.function_call_arguments.delta", "call_id": "call_1", "name": "desktop_click", "delta": "{\"target\":"})
                    .to_string()
            )
            .expect("args delta"),
            RealtimeEvent::FunctionCallArgumentsDelta {
                call_id: Some("call_1".to_owned()),
                name: Some("desktop_click".to_owned()),
                delta: "{\"target\":".to_owned()
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "call_1",
                    "name": "desktop_click",
                    "arguments": "{\"target\":\"ok\"}",
                    "item_id": "item_1",
                    "response_id": "resp_1"
                })
                .to_string()
            )
            .expect("args done"),
            RealtimeEvent::FunctionCallDone(FunctionCallRequest {
                call_id: "call_1".to_owned(),
                name: "desktop_click".to_owned(),
                arguments_json: "{\"target\":\"ok\"}".to_owned(),
                item_id: Some("item_1".to_owned()),
                response_id: Some("resp_1".to_owned()),
            })
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "response.done", "response": {"id": "resp_d", "status": "completed"}})
                    .to_string()
            )
            .expect("response done"),
            RealtimeEvent::ResponseDone {
                response_id: Some("resp_d".to_owned()),
                status: Some("completed".to_owned()),
                usage: None
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "error", "error": {"code": "invalid_request", "message": "bad arg"}})
                    .to_string()
            )
            .expect("nested error"),
            RealtimeEvent::Error {
                code: Some("invalid_request".to_owned()),
                message: "bad arg".to_owned()
            }
        );
        assert_eq!(
            parse_server_event(
                &json!({"type": "error", "code": "rate_limit", "message": "slow down"}).to_string()
            )
            .expect("flat error"),
            RealtimeEvent::Error {
                code: Some("rate_limit".to_owned()),
                message: "slow down".to_owned()
            }
        );
    }

    #[test]
    fn parses_unknown_events_and_rejects_bad_payloads() {
        let raw = json!({"type": "custom.vendor.event", "payload": {"x": 1}});
        let event = parse_server_event(&raw.to_string()).expect("unknown event maps");
        match event {
            RealtimeEvent::Unknown { event_type, raw } => {
                assert_eq!(event_type, "custom.vendor.event");
                assert_eq!(raw["payload"]["x"], 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        assert!(matches!(
            parse_server_event("not json"),
            Err(ProviderError::Protocol(_))
        ));
        assert!(matches!(
            parse_server_event(r#"{"no_type": true}"#),
            Err(ProviderError::Protocol(_))
        ));
        assert!(matches!(
            parse_server_event(r#"{"type":"response.audio.delta","delta":"@@@not-base64@@@"}"#),
            Err(ProviderError::Protocol(_))
        ));
    }

    #[test]
    fn sanitizes_secrets_and_media_in_wire_json() {
        let wire = json!({
            "type": "input_image_buffer.append",
            "image": "QUJDREVGRw==",
            "audio": "AAAA",
            "api_key": "sk-raw-secret",
            "nested": {
                "Authorization": "Bearer sk-raw-secret",
                "workspace_id": "ws-raw-secret",
                "keep": 1
            },
            "audio_event": {
                "type": "response.audio.delta",
                "delta": "AQIDBA==",
                "response_id": "resp_1"
            },
            "text_event": {
                "type": "response.text.delta",
                "delta": "hello"
            },
            "items": [{"image": "xyz", "delta": "plain"}]
        });
        let sanitized = sanitize_wire_json(&wire);
        assert_eq!(sanitized["image"], "[REDACTED_MEDIA:12_chars]");
        assert_eq!(sanitized["audio"], "[REDACTED_MEDIA:4_chars]");
        assert_eq!(sanitized["api_key"], "[REDACTED]");
        assert_eq!(sanitized["nested"]["Authorization"], "[REDACTED]");
        assert_eq!(sanitized["nested"]["workspace_id"], "[REDACTED]");
        assert_eq!(sanitized["nested"]["keep"], 1);
        assert_eq!(
            sanitized["audio_event"]["delta"],
            "[REDACTED_MEDIA:8_chars]"
        );
        assert_eq!(sanitized["audio_event"]["response_id"], "resp_1");
        assert_eq!(sanitized["text_event"]["delta"], "hello");
        assert_eq!(sanitized["items"][0]["image"], "[REDACTED_MEDIA:3_chars]");
        assert_eq!(sanitized["items"][0]["delta"], "plain");

        let text = sanitized.to_string();
        assert!(!text.contains("sk-raw-secret"));
        assert!(!text.contains("ws-raw-secret"));
        assert!(!text.contains("QUJDREVGRw=="));
        assert!(!text.contains("AQIDBA=="));

        let recorder = WireEventRecorder::new(2);
        recorder.record(&wire.to_string());
        recorder.record(r#"{"type":"session.created","session":{"id":"s1"}}"#);
        recorder.record(r#"{"type":"session.updated","session":{"id":"s2"}}"#);
        assert_eq!(recorder.len(), 2);
        assert_eq!(recorder.snapshot()[0]["type"], "session.created");
        assert_eq!(recorder.snapshot()[1]["type"], "session.updated");
        recorder.record("invalid json");
        assert_eq!(recorder.len(), 2);
    }
    #[test]
    fn parses_response_done_token_usage() {
        let raw = json!({
            "type": "response.done",
            "response": {
                "id": "resp_u",
                "status": "completed",
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 35,
                    "total_tokens": 155,
                    "input_token_details": {"cached_tokens": 40}
                }
            }
        });
        match parse_server_event(&raw.to_string()).expect("usage event") {
            RealtimeEvent::ResponseDone {
                response_id,
                status,
                usage,
            } => {
                assert_eq!(response_id.as_deref(), Some("resp_u"));
                assert_eq!(status.as_deref(), Some("completed"));
                let usage = usage.expect("usage");
                assert_eq!(usage.prompt_tokens, Some(120));
                assert_eq!(usage.completion_tokens, Some(35));
                assert_eq!(usage.total_tokens, Some(155));
                assert_eq!(usage.cached_tokens, Some(40));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
