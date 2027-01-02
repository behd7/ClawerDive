//! Protocol helpers for OpenAI-compatible Chat Completions streaming.

use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::realtime::{ExtraImage, TokenUsage, ToolDefinition};

/// Hysteresis watermark: trigger one block trim only above 200 messages.
pub(crate) const HISTORY_HIGH_WATERMARK: usize = 200;
/// Block trim target: after trimming keep at most 120 recent messages.
pub(crate) const HISTORY_LOW_WATERMARK: usize = 120;
/// Defensive maximum number of non-system history messages retained.
pub(crate) const MAX_HISTORY_MESSAGES: usize = HISTORY_HIGH_WATERMARK;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletedToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolCallDelta {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SseChunk {
    pub text_delta: Option<String>,
    /// DeepSeek/OpenCode Go `delta.reasoning_content` streamed when
    /// `thinking` is enabled. Kept out of user-visible text events; only
    /// persisted on the same-turn assistant history message.
    pub reasoning_delta: Option<String>,
    pub tool_call_deltas: Vec<ToolCallDelta>,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SsePayload {
    Done,
    Chunk(SseChunk),
    Error {
        code: Option<String>,
        message: String,
    },
    Ignored,
}

#[derive(Debug, Clone, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Accumulates incremental text and tool-call fragments from SSE chunks.
#[derive(Debug, Default)]
pub(crate) struct SseAccumulator {
    text: String,
    reasoning_content: String,
    saw_text: bool,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    usage: Option<TokenUsage>,
}

impl SseAccumulator {
    pub(crate) fn apply(&mut self, chunk: SseChunk) -> Option<String> {
        if let Some(reasoning) = chunk.reasoning_delta.filter(|text| !text.is_empty()) {
            self.reasoning_content.push_str(&reasoning);
        }
        let delta = chunk.text_delta.filter(|text| !text.is_empty());
        if let Some(text) = &delta {
            self.saw_text = true;
            self.text.push_str(text);
        }
        if chunk.usage.is_some() {
            self.usage = chunk.usage;
        }
        for tool in chunk.tool_call_deltas {
            let entry = self.tool_calls.entry(tool.index).or_default();
            if let Some(id) = tool.id {
                entry.id.push_str(&id);
            }
            if let Some(name) = tool.name {
                entry.name.push_str(&name);
            }
            if let Some(arguments) = tool.arguments {
                entry.arguments.push_str(&arguments);
            }
        }
        delta
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Accumulated hidden reasoning (`delta.reasoning_content`); never emitted
    /// as a `RealtimeEvent::TextDelta` / `TextDone`.
    pub(crate) fn reasoning_content(&self) -> &str {
        &self.reasoning_content
    }

    pub(crate) fn saw_text(&self) -> bool {
        self.saw_text
    }

    pub(crate) fn usage(&self) -> Option<&TokenUsage> {
        self.usage.as_ref()
    }

    pub(crate) fn finish(self) -> Vec<CompletedToolCall> {
        self.tool_calls
            .into_iter()
            .map(|(index, call)| CompletedToolCall {
                call_id: if call.id.is_empty() {
                    format!("call_{index}")
                } else {
                    call.id
                },
                name: call.name,
                arguments_json: if call.arguments.trim().is_empty() {
                    "{}".to_owned()
                } else {
                    call.arguments
                },
            })
            .collect()
    }
}

fn value_to_code(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Parse one SSE `data:` payload (the text after `data:`).
pub(crate) fn parse_sse_data(payload: &str) -> SsePayload {
    let payload = payload.trim();
    if payload == "[DONE]" {
        return SsePayload::Done;
    }
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return SsePayload::Ignored;
    };
    if let Some(error) = value.get("error") {
        let code = error
            .get("code")
            .and_then(value_to_code)
            .or_else(|| value.get("code").and_then(value_to_code));
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string());
        return SsePayload::Error { code, message };
    }
    if value.get("choices").is_none() {
        if let Some(message) = value.get("message").and_then(Value::as_str) {
            return SsePayload::Error {
                code: value.get("code").and_then(value_to_code),
                message: message.to_owned(),
            };
        }
        return SsePayload::Ignored;
    }
    let usage = parse_usage(&value);
    let delta = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"));
    let Some(delta) = delta else {
        return match usage {
            Some(usage) => SsePayload::Chunk(SseChunk {
                text_delta: None,
                reasoning_delta: None,
                tool_call_deltas: Vec::new(),
                usage: Some(usage),
            }),
            None => SsePayload::Ignored,
        };
    };
    let text_delta = delta
        .get("content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let reasoning_delta = delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let mut tool_call_deltas = Vec::new();
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let function = call.get("function");
            let name = function
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            let arguments = function
                .and_then(|function| function.get("arguments"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if id.is_some() || name.is_some() || arguments.is_some() {
                tool_call_deltas.push(ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments,
                });
            }
        }
    }
    if text_delta.is_none()
        && reasoning_delta.is_none()
        && tool_call_deltas.is_empty()
        && usage.is_none()
    {
        SsePayload::Ignored
    } else {
        SsePayload::Chunk(SseChunk {
            text_delta,
            reasoning_delta,
            tool_call_deltas,
            usage,
        })
    }
}

pub(crate) fn parse_usage(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usage")?;
    if !usage.is_object() {
        return None;
    }
    let cached_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64));
    Some(TokenUsage {
        prompt_tokens: usage.get("prompt_tokens").and_then(Value::as_u64),
        completion_tokens: usage.get("completion_tokens").and_then(Value::as_u64),
        total_tokens: usage.get("total_tokens").and_then(Value::as_u64),
        cached_tokens,
    })
}

/// Sanitize a wire JSON value for optional `--trace-wire` output.
pub(crate) fn sanitize_wire_value(value: &Value, secrets: &[&str]) -> Value {
    match value {
        Value::Object(map) => {
            let mut sanitized = Map::new();
            for (key, item) in map {
                let lower = key.to_ascii_lowercase();
                if matches!(lower.as_str(), "api_key" | "authorization" | "workspace_id") {
                    sanitized.insert(key.clone(), json!("[REDACTED]"));
                    continue;
                }
                if matches!(lower.as_str(), "image" | "audio" | "screenshot") {
                    if let Some(text) = item.as_str() {
                        sanitized.insert(
                            key.clone(),
                            json!(format!("[REDACTED_MEDIA:{}_chars]", text.chars().count())),
                        );
                        continue;
                    }
                }
                if lower == "url" {
                    if let Some(text) = item.as_str() {
                        if text.starts_with("data:") {
                            sanitized.insert(
                                key.clone(),
                                json!(format!("[REDACTED_MEDIA:{}_chars]", text.chars().count())),
                            );
                            continue;
                        }
                    }
                }
                sanitized.insert(key.clone(), sanitize_wire_value(item, secrets));
            }
            Value::Object(sanitized)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_wire_value(item, secrets))
                .collect(),
        ),
        Value::String(text) => {
            let mut redacted = text.clone();
            for secret in secrets {
                if !secret.is_empty() {
                    redacted = redacted.replace(secret, "[REDACTED]");
                }
            }
            if redacted.starts_with("data:") {
                redacted = format!("[REDACTED_MEDIA:{}_chars]", redacted.chars().count());
            }
            Value::String(redacted)
        }
        other => other.clone(),
    }
}

/// Extract a human-readable error message and code from a non-streaming body.
pub(crate) fn summarize_error_body(body: &str) -> (Option<String>, String) {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(error) = value.get("error") {
            let code = error
                .get("code")
                .and_then(value_to_code)
                .or_else(|| value.get("code").and_then(value_to_code));
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| error.to_string());
            return (code, message);
        }
        if let Some(message) = value.get("message").and_then(Value::as_str) {
            return (
                value.get("code").and_then(value_to_code),
                message.to_owned(),
            );
        }
    }
    (None, trimmed.to_owned())
}

fn message_has_image(message: &Value) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(is_image_part))
}

fn is_image_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("image_url")
}

fn replace_images_with_placeholder(message: &mut Value) {
    if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
        for part in parts {
            if is_image_part(part) {
                *part = json!({"type": "text", "text": "[previous screenshot omitted]"});
            }
        }
    }
}

/// Keep the image only in the latest image-bearing message and replace older
/// images with a short placeholder to avoid re-uploading stale screenshots.
pub(crate) fn compress_old_images(messages: &[Value]) -> Vec<Value> {
    let mut result = messages.to_vec();
    let Some(keep_index) = result.iter().rposition(message_has_image) else {
        return result;
    };
    for (index, message) in result.iter_mut().enumerate() {
        if index != keep_index {
            replace_images_with_placeholder(message);
        }
    }
    result
}

/// Block-level history trim with hysteresis to preserve KV prefix cache.
pub(crate) fn trim_history_if_needed(history: &mut Vec<Value>) {
    if history.len() <= HISTORY_HIGH_WATERMARK {
        return;
    }
    let mut drain_count = history.len().saturating_sub(HISTORY_LOW_WATERMARK);
    while drain_count < history.len()
        && history[drain_count].get("role").and_then(Value::as_str) == Some("tool")
    {
        drain_count += 1;
    }
    history.drain(..drain_count);
}

pub(crate) fn build_chat_request(
    model: &str,
    instructions: Option<&str>,
    messages: &[Value],
    tools: &[ToolDefinition],
    thinking: Option<&str>,
) -> Value {
    let mut start = messages.len().saturating_sub(MAX_HISTORY_MESSAGES);
    while start < messages.len()
        && messages[start].get("role").and_then(Value::as_str) == Some("tool")
    {
        start += 1;
    }
    let compressed = compress_old_images(&messages[start..]);
    let mut wire_messages = Vec::with_capacity(compressed.len() + 1);
    if let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) {
        wire_messages.push(json!({"role": "system", "content": instructions}));
    }
    wire_messages.extend(compressed);

    let mut body = json!({
        "model": model,
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": wire_messages,
    });
    if let Some(thinking) = thinking {
        if let Some(object) = body.as_object_mut() {
            object.insert("thinking".to_owned(), json!({"type": thinking}));
        }
    }
    if !tools.is_empty() {
        let wire_tools: Vec<Value> = tools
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
        if let Some(object) = body.as_object_mut() {
            object.insert("tools".to_owned(), Value::Array(wire_tools));
        }
    }
    body
}

pub(crate) fn user_message(text: &str, jpeg: Option<&[u8]>) -> Value {
    user_message_with_extra_images(text, jpeg, &[])
}

/// Build a user/observation message with an optional primary screenshot and
/// additional high-resolution images (for example zoomed region crops).
///
/// Order of content parts when images are present:
/// 1. main annotated text (with `[当前截图尺寸: ...]` when the primary JPEG
///    carries readable dimensions);
/// 2. primary `image_url` part (when `primary_jpeg` is set);
/// 3. for each non-empty extra image: a caption text part (caption plus
///    `[局部放大图分辨率: ...]` clarifying the zoom-image coordinates must NOT
///    be used as full-screen `image_xy` when dimensions are readable) followed
///    by its `image_url` part.
///
/// Empty `jpeg_bytes` entries are skipped safely. Without any usable image
/// this returns the legacy plain string content message.
pub(crate) fn user_message_with_extra_images(
    text: &str,
    primary_jpeg: Option<&[u8]>,
    extra_images: &[ExtraImage],
) -> Value {
    let usable_extras: Vec<&ExtraImage> = extra_images
        .iter()
        .filter(|image| !image.jpeg_bytes.is_empty())
        .collect();
    let Some(primary) = primary_jpeg else {
        if usable_extras.is_empty() {
            return json!({"role": "user", "content": text});
        }
        let mut parts = Vec::with_capacity(1 + usable_extras.len() * 2);
        parts.push(json!({"type": "text", "text": text}));
        for image in usable_extras {
            parts.push(extra_image_caption_part(image));
            parts.push(extra_image_url_part(&image.jpeg_bytes));
        }
        return json!({"role": "user", "content": parts});
    };
    let mut annotated = text.to_owned();
    if let Some((width, height)) = dive_core::jpeg_dimensions(primary) {
        annotated.push_str(&format!(
            "\n[当前截图尺寸: {width}x{height} 像素，使用 desktop_click 的 image_xy 可直接填图上像素坐标 [x, y]]"
        ));
    }
    let mut parts = Vec::with_capacity(2 + usable_extras.len() * 2);
    parts.push(json!({"type": "text", "text": annotated}));
    parts.push(extra_image_url_part(primary));
    for image in usable_extras {
        parts.push(extra_image_caption_part(image));
        parts.push(extra_image_url_part(&image.jpeg_bytes));
    }
    json!({"role": "user", "content": parts})
}

fn extra_image_caption_part(image: &ExtraImage) -> Value {
    let mut caption = image.caption.trim().to_owned();
    if let Some((width, height)) = dive_core::jpeg_dimensions(&image.jpeg_bytes) {
        if !caption.is_empty() {
            caption.push('\n');
        }
        caption.push_str(&format!(
            "[局部放大图分辨率: {width}x{height} 像素，仅供看清细节与核对编号；调用 desktop_click/desktop_scroll 时请勿填局部图坐标，务必填写全屏 image_xy 或工具返回的 marks 坐标]"
        ));
    }
    if caption.is_empty() {
        caption.push_str("附加局部放大图（仅供看清细节，点击请使用全屏 image_xy 或 marks 坐标）");
    }
    json!({"type": "text", "text": caption})
}

fn extra_image_url_part(jpeg: &[u8]) -> Value {
    let url = format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg));
    json!({"type": "image_url", "image_url": {"url": url}})
}

pub(crate) fn tool_message(call_id: &str, content: &str) -> Value {
    json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": content,
    })
}

pub(crate) fn assistant_message(
    text: &str,
    tool_calls: &[CompletedToolCall],
    reasoning_content: &str,
) -> Value {
    let mut message = if tool_calls.is_empty() {
        json!({"role": "assistant", "content": text})
    } else {
        let calls: Vec<Value> = tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.call_id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": call.arguments_json,
                    }
                })
            })
            .collect();
        let content = if text.is_empty() {
            Value::Null
        } else {
            json!(text)
        };
        json!({
            "role": "assistant",
            "content": content,
            "tool_calls": calls,
        })
    };
    if !reasoning_content.is_empty() {
        if let Some(object) = message.as_object_mut() {
            object.insert(
                "reasoning_content".to_owned(),
                Value::String(reasoning_content.to_owned()),
            );
        }
    }
    message
}

/// Remove `reasoning_content` from every historical assistant message.
///
/// DeepSeek's multi-turn thinking + tool-call contract requires
/// `reasoning_content` to be replayed on same-turn assistant tool-call
/// messages but not across user turns, so a new user turn strips it from the
/// accumulated history while the static system prompt stays untouched.
pub(crate) fn strip_reasoning_content(history: &mut [Value]) {
    for message in history.iter_mut() {
        if message.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(object) = message.as_object_mut() {
                object.remove("reasoning_content");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_core::config::RealtimeProviderConfig;
    use dive_core::secret::SecretString;

    use crate::openai_compat::OpenAiCompatVlmProvider;

    fn sample_provider() -> OpenAiCompatVlmProvider {
        OpenAiCompatVlmProvider::new(
            "vlm".to_owned(),
            RealtimeProviderConfig {
                kind: "openai_compat_vlm".to_owned(),
                workspace_id: Some(SecretString::new("ws-secret-xyz")),
                api_key: SecretString::new("sk-secret-xyz"),
                endpoint: "https://example.invalid/v1/{workspace_id}/".to_owned(),
                model: "test-vlm".to_owned(),
                vad_mode: None,
                voice: None,
                thinking: None,
                session_header: None,
            },
        )
    }

    #[test]
    fn resolves_url_and_redacts_credentials() {
        let provider = sample_provider();
        let url = provider
            .resolve_chat_completions_url()
            .expect("url resolves");
        assert_eq!(
            url,
            "https://example.invalid/v1/ws-secret-xyz/chat/completions"
        );
        let redacted = provider.redacted_url().expect("redacted url");
        assert!(!redacted.contains("ws-secret-xyz"));
        assert!(!redacted.contains("sk-secret-xyz"));
        assert!(redacted.contains("[REDACTED]"));
        let debug = format!("{provider:?}");
        assert!(!debug.contains("ws-secret-xyz"));
        assert!(!debug.contains("sk-secret-xyz"));

        let already = OpenAiCompatVlmProvider::new(
            "vlm".to_owned(),
            RealtimeProviderConfig {
                kind: "openai_compat_vlm".to_owned(),
                workspace_id: None,
                api_key: SecretString::new("k"),
                endpoint: "http://127.0.0.1:9/v1/chat/completions".to_owned(),
                model: "m".to_owned(),
                vad_mode: None,
                voice: None,
                thinking: None,
                session_header: None,
            },
        );
        assert_eq!(
            already
                .resolve_chat_completions_url()
                .expect("already joined"),
            "http://127.0.0.1:9/v1/chat/completions"
        );
    }

    #[test]
    fn missing_workspace_id_with_placeholder_is_authentication_error() {
        let provider = OpenAiCompatVlmProvider::new(
            "vlm".to_owned(),
            RealtimeProviderConfig {
                kind: "openai_compat_vlm".to_owned(),
                workspace_id: None,
                api_key: SecretString::new("k"),
                endpoint: "https://example.invalid/{workspace_id}/v1".to_owned(),
                model: "m".to_owned(),
                vad_mode: None,
                voice: None,
                thinking: None,
                session_header: None,
            },
        );
        assert!(matches!(
            provider.resolve_chat_completions_url(),
            Err(crate::ProviderError::Authentication(_))
        ));
    }

    #[test]
    fn parses_sse_captures_reasoning_without_text_events_and_accumulates_parallel_tools() {
        match parse_sse_data(r#"{"choices":[{"delta":{"reasoning_content":"hidden"}}]}"#) {
            SsePayload::Chunk(chunk) => {
                assert_eq!(chunk.reasoning_delta.as_deref(), Some("hidden"));
                assert!(chunk.text_delta.is_none());
                assert!(chunk.tool_call_deltas.is_empty());
            }
            other => panic!("expected reasoning chunk, got {other:?}"),
        }
        let mut acc = SseAccumulator::default();
        if let SsePayload::Chunk(chunk) =
            parse_sse_data(r#"{"choices":[{"delta":{"reasoning_content":"hidden"}}]}"#)
        {
            // Reasoning-only chunks must never surface as TextDelta.
            assert_eq!(acc.apply(chunk), None);
        } else {
            panic!("expected reasoning chunk");
        }
        assert_eq!(acc.reasoning_content(), "hidden");
        assert!(!acc.saw_text());
        let chunks = [
            r#"{"choices":[{"delta":{"content":"你"}}]}"#,
            r#"{"choices":[{"delta":{"content":"好"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_","function":{"name":"desk","arguments":"{\"a\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_2","function":{"name":"click","arguments":"{\"b\":2}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"1","function":{"name":"top_click","arguments":"1}"}}]}}]}"#,
        ];
        let mut deltas = Vec::new();
        for payload in chunks {
            if let SsePayload::Chunk(chunk) = parse_sse_data(payload) {
                if let Some(delta) = acc.apply(chunk) {
                    deltas.push(delta);
                }
            }
        }
        assert_eq!(deltas, vec!["你", "好"]);
        assert!(acc.saw_text());
        assert_eq!(acc.text(), "你好");
        assert_eq!(acc.reasoning_content(), "hidden");
        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].call_id, "call_1");
        assert_eq!(calls[0].name, "desktop_click");
        assert_eq!(calls[0].arguments_json, "{\"a\":1}");
        assert_eq!(calls[1].call_id, "call_2");
        assert_eq!(calls[1].name, "click");
        assert_eq!(calls[1].arguments_json, "{\"b\":2}");
        assert!(matches!(parse_sse_data("[DONE]"), SsePayload::Done));
    }

    #[test]
    fn parses_usage_only_tail_chunk_and_usage_variants() {
        let tail = r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"prompt_tokens_details":{"cached_tokens":30}}}"#;
        let mut acc = SseAccumulator::default();
        match parse_sse_data(tail) {
            SsePayload::Chunk(chunk) => {
                assert!(chunk.text_delta.is_none());
                assert!(chunk.tool_call_deltas.is_empty());
                assert!(chunk.usage.is_some());
                acc.apply(chunk);
            }
            other => panic!("expected usage chunk, got {other:?}"),
        }
        let usage = acc.usage().expect("usage captured").clone();
        assert_eq!(usage.prompt_tokens, Some(100));
        assert_eq!(usage.completion_tokens, Some(20));
        assert_eq!(usage.total_tokens, Some(120));
        assert_eq!(usage.cached_tokens, Some(30));

        let deepseek = r#"{"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":5,"total_tokens":55,"prompt_cache_hit_tokens":12}}"#;
        match parse_sse_data(deepseek) {
            SsePayload::Chunk(chunk) => {
                assert_eq!(chunk.usage.expect("deepseek usage").cached_tokens, Some(12));
            }
            other => panic!("expected deepseek usage chunk, got {other:?}"),
        }
        assert!(matches!(
            parse_sse_data(r#"{"choices":[{"delta":{"content":"x"}}]}"#),
            SsePayload::Chunk(_)
        ));
        let body = build_chat_request("test-vlm", None, &[], &[], None);
        assert_eq!(body["stream_options"]["include_usage"], true);
        let debug = format!("{:?}", parse_sse_data(tail));
        assert!(!debug.is_empty());
    }

    #[test]
    fn history_cut_never_starts_with_orphan_tool_message() {
        let mut messages = vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "assistant", "content": "b"}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "{}"}),
            json!({"role": "user", "content": "c"}),
            json!({"role": "tool", "tool_call_id": "call_2", "content": "{}"}),
        ];
        for index in 0..199 {
            messages.push(json!({"role": "user", "content": format!("m{index}")}));
        }
        assert_eq!(messages.len(), 204);
        let body = build_chat_request("test-vlm", None, &messages, &[], None);
        let wire = body["messages"].as_array().expect("messages");
        // The cut start (index 4) lands on a tool message, so it is skipped.
        assert_eq!(wire.len(), 199);
        assert_eq!(wire[0]["role"], "user");
        assert!(!wire.iter().any(|message| message["role"] == "tool"));
    }

    #[test]
    fn thinking_mode_is_emitted_only_when_configured() {
        let disabled = build_chat_request("test-vlm", None, &[], &[], Some("disabled"));
        assert_eq!(disabled["thinking"]["type"], "disabled");
        let none = build_chat_request("test-vlm", None, &[], &[], None);
        assert!(none.get("thinking").is_none());
    }

    #[test]
    fn build_chat_request_omits_tools_when_disabled_and_keeps_system_prompt_stable() {
        let tools = vec![ToolDefinition {
            name: "desktop_click".to_owned(),
            description: "click".to_owned(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![user_message("hi", None)];
        let with_tools = build_chat_request(
            "test-vlm",
            Some("static system"),
            &messages,
            &tools,
            Some("disabled"),
        );
        let without_tools = build_chat_request(
            "test-vlm",
            Some("static system"),
            &messages,
            &[],
            Some("enabled"),
        );
        assert!(with_tools.get("tools").is_some());
        assert!(without_tools.get("tools").is_none());
        assert_eq!(with_tools["messages"][0], without_tools["messages"][0]);
        assert_eq!(without_tools["messages"][0]["content"], "static system");
        assert_eq!(without_tools["thinking"]["type"], "enabled");
    }

    #[test]
    fn reasoning_content_stays_on_same_turn_messages_and_is_stripped_for_new_turns() {
        let mut acc = SseAccumulator::default();
        let mut emitted = Vec::new();
        for payload in [
            r#"{"choices":[{"delta":{"reasoning_content":"先想"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"再想"}}]}"#,
            r#"{"choices":[{"delta":{"content":"好"}}]}"#,
        ] {
            match parse_sse_data(payload) {
                SsePayload::Chunk(chunk) => {
                    if let Some(delta) = acc.apply(chunk) {
                        emitted.push(delta);
                    }
                }
                other => panic!("expected chunk, got {other:?}"),
            }
        }
        assert_eq!(emitted, vec!["好".to_owned()]);
        assert_eq!(acc.text(), "好");
        assert_eq!(acc.reasoning_content(), "先想再想");
        let reasoning = acc.reasoning_content().to_owned();
        let calls = acc.finish();
        let final_message = assistant_message("好", &calls, &reasoning);
        assert_eq!(final_message["reasoning_content"], "先想再想");

        // Same-turn assistant tool-call message keeps reasoning_content.
        let tool_call_message = assistant_message(
            "",
            &[CompletedToolCall {
                call_id: "call_1".to_owned(),
                name: "desktop_click".to_owned(),
                arguments_json: "{}".to_owned(),
            }],
            "思考中",
        );
        assert_eq!(tool_call_message["reasoning_content"], "思考中");
        assert!(tool_call_message["tool_calls"].is_array());
        // Empty reasoning never adds the field.
        let plain = assistant_message("普通", &[], "");
        assert!(plain.get("reasoning_content").is_none());

        // New user turn strips reasoning_content from assistant messages only.
        let mut history = vec![
            json!({"role": "user", "content": "开始"}),
            tool_call_message,
            json!({"role": "tool", "tool_call_id": "call_1", "content": "{}"}),
            final_message,
            json!({"role": "user", "content": "下一轮", "reasoning_content": "untouched"}),
        ];
        strip_reasoning_content(&mut history);
        assert!(history[0].get("reasoning_content").is_none());
        assert!(history[1].get("reasoning_content").is_none());
        assert!(history[1]["tool_calls"].is_array());
        assert!(history[2].get("reasoning_content").is_none());
        assert!(history[3].get("reasoning_content").is_none());
        assert_eq!(history[4]["reasoning_content"], "untouched");

        // History trim keeps whole messages, so retained assistant messages
        // keep their same-turn reasoning_content and tool-call pairing.
        let mut trimmed: Vec<Value> = (0..201)
            .map(|index| json!({"role": "user", "content": format!("m{index}")}))
            .collect();
        trimmed[190] = json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": "turn-thought",
            "tool_calls": [{"id": "call_9", "type": "function", "function": {"name": "desktop_click", "arguments": "{}"}}]
        });
        trimmed[191] = json!({"role": "tool", "tool_call_id": "call_9", "content": "{}"});
        trim_history_if_needed(&mut trimmed);
        assert!(trimmed.len() <= HISTORY_LOW_WATERMARK);
        let retained = trimmed
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("assistant tool-call message retained");
        assert_eq!(retained["reasoning_content"], "turn-thought");
        assert!(trimmed
            .iter()
            .any(|message| message["role"] == "tool" && message["tool_call_id"] == "call_9"));
    }

    #[test]
    fn block_trim_preserves_prefix_until_high_watermark() {
        let mut history: Vec<Value> = (0..200)
            .map(|index| json!({"role": "user", "content": format!("m{index}")}))
            .collect();
        let first_before = history[0].clone();
        trim_history_if_needed(&mut history);
        assert_eq!(history.len(), 200);
        assert_eq!(history[0], first_before);

        history.push(json!({"role": "assistant", "content": "extra"}));
        assert_eq!(history.len(), 201);
        trim_history_if_needed(&mut history);
        assert!(history.len() <= HISTORY_LOW_WATERMARK);
        assert_ne!(history[0]["role"], "tool");
        let stable_prefix = history[0].clone();
        while history.len() < 200 {
            history.push(json!({"role": "user", "content": "steady"}));
        }
        trim_history_if_needed(&mut history);
        assert_eq!(history.len(), 200);
        assert_eq!(history[0], stable_prefix);

        // Boundary whose low-watermark head is a tool message skips it.
        let mut boundary: Vec<Value> = (0..201)
            .map(|index| {
                if index == 81 {
                    json!({"role": "tool", "tool_call_id": "c1", "content": "{}"})
                } else {
                    json!({"role": "user", "content": format!("u{index}")})
                }
            })
            .collect();
        trim_history_if_needed(&mut boundary);
        assert!(boundary.len() <= HISTORY_LOW_WATERMARK);
        assert_ne!(boundary[0]["role"], "tool");
    }

    #[test]
    fn mid_sized_history_of_150_messages_is_not_trimmed() {
        let mut history: Vec<Value> = (0..150)
            .map(|index| json!({"role": "user", "content": format!("m{index}")}))
            .collect();
        let first_before = history[0].clone();
        trim_history_if_needed(&mut history);
        assert_eq!(history.len(), 150);
        assert_eq!(history[0], first_before);
    }

    #[test]
    fn empty_tool_arguments_default_to_empty_object() {
        let mut acc = SseAccumulator::default();
        if let SsePayload::Chunk(chunk) = parse_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"desktop_inspect_ui"}}]}}]}"#,
        ) {
            acc.apply(chunk);
        } else {
            panic!("expected tool call chunk");
        }
        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments_json, "{}");
        assert_eq!(calls[0].name, "desktop_inspect_ui");
    }

    #[test]
    fn compresses_old_images_and_limits_history() {
        let mut messages = vec![
            user_message("first", Some(&[1, 2, 3])),
            json!({"role": "assistant", "content": "ok"}),
            user_message("second", Some(&[4, 5, 6])),
        ];
        for index in 0..67 {
            messages.push(json!({"role": "user", "content": format!("msg {index}")}));
        }
        let messages_a = vec![
            user_message("first", Some(&[1, 2, 3])),
            json!({"role": "assistant", "content": "ok"}),
            user_message("second", Some(&[4, 5, 6])),
        ];
        let compressed = compress_old_images(&messages_a);
        let first_json = compressed[0].to_string();
        assert!(first_json.contains("[previous screenshot omitted]"));
        assert!(!first_json.contains("data:image/jpeg"));
        let second_json = compressed[2].to_string();
        assert!(second_json.contains("data:image/jpeg;base64,"));

        let tools = vec![ToolDefinition {
            name: "desktop_click".to_owned(),
            description: "click".to_owned(),
            parameters: json!({"type": "object"}),
        }];
        let body = build_chat_request("test-vlm", Some("be helpful"), &messages, &tools, None);
        assert_eq!(body["model"], "test-vlm");
        assert_eq!(body["stream"], true);
        let wire = body["messages"].as_array().expect("messages");
        // 70 messages stay below the enlarged 200-message cap: no trim.
        assert_eq!(wire.len(), 71);
        assert_eq!(wire[0]["role"], "system");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "desktop_click");
        // With the enlarged cap nothing is cut, so only the latest
        // image-bearing message keeps its screenshot.
        let wire_text = body.to_string();
        assert!(wire_text.contains("[previous screenshot omitted]"));
        assert_eq!(wire_text.matches("data:image/jpeg;base64,").count(), 1);

        // Exceeding the hard cap keeps only the newest 200 messages.
        let mut many = messages.clone();
        for index in 0..140 {
            many.push(json!({"role": "user", "content": format!("extra {index}")}));
        }
        assert_eq!(many.len(), 210);
        let body = build_chat_request("test-vlm", None, &many, &[], None);
        let wire = body["messages"].as_array().expect("messages");
        assert_eq!(wire.len(), 200);
        assert_ne!(wire[0]["role"], "tool");
        assert!(wire.iter().any(|message| message["content"]
            .as_str()
            .unwrap_or("")
            .contains("extra 139")));
    }

    /// Build a minimal structurally-valid JPEG whose SOF0 declares the given
    /// pixel size.
    fn synthetic_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8]; // SOI
                                          // APP0 (JFIF) segment.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        bytes.extend_from_slice(&[0u8; 14]);
        // DQT segment.
        bytes.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x45]);
        bytes.extend_from_slice(&[0u8; 67]);
        // SOF0: precision 8, height, width, one component.
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B]);
        bytes.push(8);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0x01, 0x11, 0x00]);
        bytes.extend_from_slice(&[0xFF, 0xD9]); // EOI
        bytes
    }

    #[test]
    fn user_message_annotates_real_jpeg_dimensions_only() {
        let jpeg = synthetic_jpeg(1280, 800);
        let message = user_message("看这张图", Some(&jpeg));
        let parts = message["content"].as_array().expect("content parts");
        let text = parts[0]["text"].as_str().expect("text");
        assert!(text.contains("看这张图"));
        assert!(text.contains("1280x800"));
        assert!(text.contains("image_xy"));
        assert!(parts[1]["image_url"]["url"]
            .as_str()
            .expect("url")
            .starts_with("data:image/jpeg;base64,"));

        // Non-JPEG placeholder bytes stay unannotated.
        let plain = user_message("占位", Some(b"FAKE"));
        let text = plain["content"][0]["text"].as_str().expect("text");
        assert_eq!(text, "占位");

        // Text-only messages keep the plain string content shape.
        let no_image = user_message("纯文本", None);
        assert_eq!(no_image["content"], "纯文本");
    }

    #[test]
    fn user_message_with_extra_images_orders_captions_and_skips_empty_extras() {
        let primary = synthetic_jpeg(1280, 800);
        let zoom = synthetic_jpeg(600, 900);
        let extra = vec![
            ExtraImage {
                caption: "SoM 局部放大：色块 1".to_owned(),
                jpeg_bytes: zoom.clone(),
            },
            ExtraImage {
                caption: "empty should be skipped".to_owned(),
                jpeg_bytes: Vec::new(),
            },
            ExtraImage {
                caption: "   ".to_owned(),
                jpeg_bytes: vec![1, 2, 3],
            },
        ];
        let message = user_message_with_extra_images("请看主图与局部放大", Some(&primary), &extra);
        let parts = message["content"].as_array().expect("content parts");
        // main text + primary image + extra1 caption + extra1 image + extra3 caption + extra3 image
        assert_eq!(parts.len(), 6);
        let main_text = parts[0]["text"].as_str().expect("main text");
        assert!(main_text.contains("请看主图与局部放大"));
        assert!(main_text.contains("1280x800"));
        assert!(main_text.contains("使用 desktop_click 的 image_xy 可直接填图上像素坐标 [x, y]"));
        assert!(parts[1]["image_url"]["url"]
            .as_str()
            .expect("primary url")
            .starts_with("data:image/jpeg;base64,"));
        let caption_text = parts[2]["text"].as_str().expect("extra caption");
        assert!(caption_text.contains("SoM 局部放大：色块 1"));
        assert!(caption_text.contains("600x900"));
        assert!(caption_text.contains("局部放大图分辨率"));
        assert!(caption_text.contains("仅供看清细节与核对编号"));
        assert!(caption_text.contains("请勿填局部图坐标"));
        assert!(caption_text.contains("全屏 image_xy 或工具返回的 marks 坐标"));
        assert!(!caption_text.contains("可直接填图上像素坐标"));
        assert!(parts[3]["image_url"]["url"]
            .as_str()
            .expect("zoom url")
            .starts_with("data:image/jpeg;base64,"));
        // Empty-bytes entry skipped; caption-only entry falls back safely.
        let fallback_caption = parts[4]["text"].as_str().expect("fallback caption");
        assert_eq!(
            fallback_caption,
            "附加局部放大图（仅供看清细节，点击请使用全屏 image_xy 或 marks 坐标）"
        );
        assert!(fallback_caption.contains("全屏 image_xy 或 marks 坐标"));
        assert!(!fallback_caption.contains("可直接填图上像素坐标"));
        assert!(parts[5]["image_url"]["url"]
            .as_str()
            .expect("third url")
            .starts_with("data:image/jpeg;base64,"));

        // No primary image but extra images: text part + extras still sent.
        let without_primary = user_message_with_extra_images("仅局部图", None, &extra[..1]);
        let parts = without_primary["content"]
            .as_array()
            .expect("parts without primary");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], "仅局部图");
        assert!(parts[1]["text"].as_str().expect("caption").contains("SoM"));

        // Legacy shape when extras are empty or all empty.
        let legacy = user_message_with_extra_images("纯文本", None, &extra[1..2]);
        assert_eq!(legacy["content"], "纯文本");
        let legacy_image = user_message_with_extra_images("占位", Some(b"FAKE"), &[]);
        let parts = legacy_image["content"].as_array().expect("legacy parts");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "占位");

        let debug = format!("{:?}", extra[0]);
        assert!(debug.contains("caption_len"));
        assert!(!debug.contains("色块 1"));
    }

    #[test]
    fn compress_old_images_omits_old_zoom_extras_and_keeps_latest_multi_image_message() {
        let primary = synthetic_jpeg(1280, 800);
        let zoom = synthetic_jpeg(600, 900);
        let old_message = user_message_with_extra_images(
            "旧请求",
            Some(&primary),
            &[ExtraImage {
                caption: "旧局部图".to_owned(),
                jpeg_bytes: zoom.clone(),
            }],
        );
        let latest_message = user_message_with_extra_images(
            "新请求",
            Some(&primary),
            &[ExtraImage {
                caption: "新局部图".to_owned(),
                jpeg_bytes: zoom.clone(),
            }],
        );
        let assistant = json!({"role": "assistant", "content": "ok"});
        let messages = vec![old_message, assistant, latest_message];
        let compressed = compress_old_images(&messages);
        let old_json = compressed[0].to_string();
        assert!(old_json.contains("[previous screenshot omitted]"));
        assert!(!old_json.contains("data:image/jpeg"));
        assert!(old_json.contains("旧局部图"));
        let latest_json = compressed[2].to_string();
        assert!(!latest_json.contains("[previous screenshot omitted]"));
        assert_eq!(latest_json.matches("data:image/jpeg;base64,").count(), 2);
        let latest_parts = compressed[2]["content"].as_array().expect("parts");
        assert_eq!(latest_parts.len(), 4);
    }

    #[test]
    fn sanitize_wire_value_redacts_all_extra_image_data_urls() {
        let primary = synthetic_jpeg(1280, 800);
        let zoom = synthetic_jpeg(600, 900);
        let message = user_message_with_extra_images(
            "看这些图",
            Some(&primary),
            &[ExtraImage {
                caption: "局部放大".to_owned(),
                jpeg_bytes: zoom.clone(),
            }],
        );
        let body = json!({
            "model": "test-vlm",
            "messages": [
                {"role": "system", "content": "static"},
                message,
            ],
        });
        let sanitized = sanitize_wire_value(&body, &["sk-secret"]);
        let serialized = sanitized.to_string();
        assert!(!serialized.contains("data:image/jpeg"));
        assert!(!serialized.contains("base64,"));
        assert_eq!(serialized.matches("[REDACTED_MEDIA:").count(), 2);
        assert_eq!(sanitized["messages"][1]["content"][0]["text"], "看这些图\n[当前截图尺寸: 1280x800 像素，使用 desktop_click 的 image_xy 可直接填图上像素坐标 [x, y]]");
        assert!(sanitized["messages"][1]["content"][2]["text"]
            .as_str()
            .expect("caption")
            .contains("局部放大"));
    }
}
