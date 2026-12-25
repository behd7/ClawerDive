//! OpenAI-compatible visual grounding client (non-streaming Chat Completions).
//!
//! One generic implementation covers every OpenAI-compatible multimodal
//! endpoint (DashScope `gui-plus` / `qwen3-vl-plus`, DeepSeek, UI-TARS, ...).
//! All model names, endpoints and credentials come from configuration.

use std::fmt;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use dive_core::config::GroundingProviderConfig;
use dive_core::secret::SecretString;
use dive_core::telemetry::SessionId;
use reqwest::{header::HeaderName, Client};
use serde_json::{json, Map, Value};

use crate::error::ProviderError;
use crate::grounding::{
    GroundingBBox, GroundingProvider, GroundingRequest, GroundingResult, NormalizedPoint,
};
use crate::realtime::{BoxFuture, TokenUsage, WireTraceSink};

use super::client::{ensure_rustls_crypto_provider, truncate_chars};
use super::protocol::{parse_usage, sanitize_wire_value, summarize_error_body};

/// Default per-request timeout for one grounding call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
/// Hard cap (in chars) for the final `Display` output of any
/// `ProviderError` produced by this module.
const ERROR_MESSAGE_MAX_CHARS: usize = 600;
/// Longest `ProviderError` variant `Display` prefix used here
/// ("provider returned an invalid response: " = 39 chars); inner text is
/// capped so the final `Display` output stays within
/// `ERROR_MESSAGE_MAX_CHARS`.
const ERROR_INNER_MAX_CHARS: usize = ERROR_MESSAGE_MAX_CHARS - 39;
/// Confidence assumed when the model omits the field.
const DEFAULT_CONFIDENCE: f64 = 0.8;

/// Parsed grounding coordinates extracted from model output.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedGrounding {
    pub(crate) point: NormalizedPoint,
    pub(crate) bbox: Option<GroundingBBox>,
    pub(crate) confidence: f64,
}

/// Assistant text and token usage extracted from a Chat Completions body.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GroundingCompletion {
    pub(crate) content_text: String,
    pub(crate) usage: Option<TokenUsage>,
}

/// OpenAI-compatible grounding provider.
#[derive(Clone)]
pub struct OpenAiCompatGroundingProvider {
    provider_name: String,
    kind: String,
    api_key: SecretString,
    base_url: String,
    model: String,
    coord_scale: f64,
    thinking: Option<String>,
    session_header: Option<String>,
    session_id: String,
    timeout: Duration,
    wire_sink: Option<WireTraceSink>,
}

impl fmt::Debug for OpenAiCompatGroundingProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatGroundingProvider")
            .field("provider_name", &self.provider_name)
            .field("kind", &self.kind)
            .field("api_key", &"[REDACTED]")
            .field("base_url", &self.redact_text(&self.base_url))
            .field("model", &self.model)
            .field("coord_scale", &self.coord_scale)
            .field("thinking", &self.thinking)
            .field("session_header", &self.session_header)
            .field("session_id", &self.session_id)
            .field("timeout", &self.timeout)
            .field("wire_sink", &self.wire_sink.is_some())
            .finish()
    }
}

impl OpenAiCompatGroundingProvider {
    /// Create a provider from `dive-core` grounding configuration.
    pub fn new(provider_name: String, config: GroundingProviderConfig) -> Self {
        Self {
            provider_name,
            kind: config.kind,
            api_key: config.api_key,
            base_url: config.base_url,
            model: config.model,
            coord_scale: f64::from(config.coord_scale),
            thinking: config.thinking,
            session_header: config
                .session_header
                .as_ref()
                .map(|value| value.trim().to_owned()),
            session_id: SessionId::generate().to_string(),
            timeout: DEFAULT_TIMEOUT,
            wire_sink: None,
        }
    }

    /// Override the per-request timeout (default: 15 s).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Attach an optional sanitized wire trace callback.
    pub fn with_wire_sink(mut self, sink: WireTraceSink) -> Self {
        self.wire_sink = Some(sink);
        self
    }

    /// Replace occurrences of the API key with `[REDACTED]`.
    fn redact_text(&self, text: &str) -> String {
        let api_key = self.api_key.expose();
        if api_key.is_empty() {
            text.to_owned()
        } else {
            text.replace(api_key, "[REDACTED]")
        }
    }

    fn redact_and_truncate(&self, text: &str) -> String {
        truncate_chars(&self.redact_text(text), ERROR_INNER_MAX_CHARS)
    }

    /// Rebuild an error with the same variant but a redacted, length-capped
    /// message, so parsing-layer text can never leak secrets or overflow the
    /// `Display` budget.
    fn sanitize_error(&self, error: ProviderError) -> ProviderError {
        let redacted =
            |message: &str| truncate_chars(&self.redact_text(message), ERROR_INNER_MAX_CHARS);
        match error {
            ProviderError::Connection(message) => ProviderError::Connection(redacted(&message)),
            ProviderError::Authentication(message) => {
                ProviderError::Authentication(redacted(&message))
            }
            ProviderError::Protocol(message) => ProviderError::Protocol(redacted(&message)),
            ProviderError::Unsupported(message) => ProviderError::Unsupported(redacted(&message)),
            ProviderError::InvalidResponse(message) => {
                ProviderError::InvalidResponse(redacted(&message))
            }
        }
    }

    /// Resolve the configured base URL into a concrete `/chat/completions`
    /// URL, appending the suffix when missing.
    pub fn resolve_chat_completions_url(&self) -> Result<String, ProviderError> {
        let url = self.base_url.trim().to_owned();
        if url.is_empty() {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible grounding base_url must not be empty".to_owned(),
            ));
        }
        let lower = url.to_ascii_lowercase();
        let rest = if lower.starts_with("https://") {
            &url["https://".len()..]
        } else if lower.starts_with("http://") {
            &url["http://".len()..]
        } else {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible grounding base_url must use http:// or https://".to_owned(),
            ));
        };
        if rest.is_empty() || rest.starts_with('/') {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible grounding base_url has no host".to_owned(),
            ));
        }
        let mut normalized = url.trim_end_matches('/').to_owned();
        if !normalized.ends_with("/chat/completions") {
            normalized.push_str("/chat/completions");
        }
        Ok(normalized)
    }

    fn build_request_body(&self, request: &GroundingRequest) -> Value {
        let scale = self.coord_scale;
        let system_prompt = format!(
            "You are a precise GUI grounding model. The screenshot uses a normalized coordinate system where the top-left corner is (0, 0) and the bottom-right corner is ({scale}, {scale}); every coordinate is a number in [0, {scale}]. Locate the requested UI target in the screenshot and reply with ONLY one JSON object and no other text, in the form {{\"found\": true, \"point\": [x, y], \"bbox\": [x_min, y_min, x_max, y_max], \"confidence\": 0.95}} where point is the clickable center of the target. If the target is not visible, reply {{\"found\": false}}."
        );
        let mut user_text = format!("Target: {}", request.target_description.trim());
        if let Some(context) = request
            .window_context
            .as_deref()
            .map(str::trim)
            .filter(|context| !context.is_empty())
        {
            user_text.push_str("\nWindow context: ");
            user_text.push_str(context);
        }
        user_text.push_str("\nRespond with the JSON object only.");
        let image_url = format!(
            "data:image/jpeg;base64,{}",
            STANDARD.encode(&request.image_jpeg)
        );
        let mut body = json!({
            "model": self.model.as_str(),
            "stream": false,
            "temperature": 0.0,
            "max_tokens": 256,
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": [
                    {"type": "text", "text": user_text},
                    {"type": "image_url", "image_url": {"url": image_url}}
                ]}
            ]
        });
        if let Some(mode) = self.thinking.as_deref() {
            if let Some(object) = body.as_object_mut() {
                object.insert("thinking".to_owned(), json!({"type": mode}));
            }
        }
        body
    }

    async fn ground_once(
        &self,
        request: &GroundingRequest,
    ) -> Result<GroundingResult, ProviderError> {
        ensure_rustls_crypto_provider();
        let url = self.resolve_chat_completions_url()?;
        let api_key = self.api_key.expose();
        if api_key.trim().is_empty() {
            return Err(ProviderError::Authentication(
                "OpenAI-compatible grounding api_key must not be empty".to_owned(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible grounding model must not be empty".to_owned(),
            ));
        }
        if !self.coord_scale.is_finite() || self.coord_scale <= 0.0 {
            return Err(ProviderError::Protocol(
                "OpenAI-compatible grounding coord_scale must be greater than 0".to_owned(),
            ));
        }
        let session_header = match self.session_header.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => Some(HeaderName::from_bytes(name.as_bytes()).map_err(
                |error| {
                    ProviderError::Protocol(format!(
                        "OpenAI-compatible grounding session_header `{name}` is not a valid HTTP header name: {error}"
                    ))
                },
            )?),
            _ => None,
        };
        if request.image_jpeg.is_empty() {
            return Err(ProviderError::Protocol(
                "grounding request image_jpeg must not be empty".to_owned(),
            ));
        }
        if request.image_width == 0 || request.image_height == 0 {
            return Err(ProviderError::Protocol(
                "grounding request image dimensions must be greater than 0".to_owned(),
            ));
        }
        if request.target_description.trim().is_empty() {
            return Err(ProviderError::Protocol(
                "grounding request target_description must not be empty".to_owned(),
            ));
        }

        let body = self.build_request_body(request);
        if let Some(sink) = &self.wire_sink {
            let sanitized = sanitize_wire_value(&body, &[api_key]);
            sink("request", &sanitized);
        }

        let client = Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|error| {
                ProviderError::Connection(
                    self.redact_and_truncate(&format!("failed to build HTTP client: {error}")),
                )
            })?;
        let mut request = client.post(&url).bearer_auth(api_key).json(&body);
        if let Some(header) = &session_header {
            request = request.header(header, self.session_id.as_str());
        }
        let response = request.send().await.map_err(|error| {
            ProviderError::Connection(
                self.redact_and_truncate(&format!("HTTP request failed: {error}")),
            )
        })?;
        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            let (body_code, body_message) = summarize_error_body(&body_text);
            let code = body_code.unwrap_or_else(|| format!("http_{}", status.as_u16()));
            let message = self
                .redact_and_truncate(&format!("grounding HTTP {status}: [{code}] {body_message}"));
            return Err(match status.as_u16() {
                401 | 403 => ProviderError::Authentication(message),
                _ => ProviderError::Connection(message),
            });
        }
        let body_text =
            response.text().await.map_err(|error| {
                ProviderError::Connection(self.redact_and_truncate(&format!(
                    "failed to read grounding response body: {error}"
                )))
            })?;
        if let Some(sink) = &self.wire_sink {
            if let Ok(raw_value) = serde_json::from_str::<Value>(&body_text) {
                let sanitized = sanitize_wire_value(&raw_value, &[api_key]);
                sink("response", &sanitized);
            }
        }
        let completion =
            parse_grounding_completion(&body_text).map_err(|error| self.sanitize_error(error))?;
        let parsed = parse_grounding_text(&completion.content_text, self.coord_scale)
            .map_err(|error| self.sanitize_error(error))?;
        Ok(GroundingResult {
            point: parsed.point,
            bbox: parsed.bbox,
            coord_scale: self.coord_scale,
            confidence: parsed.confidence,
            raw_text: Some(completion.content_text),
            usage: completion.usage,
        })
    }
}

impl GroundingProvider for OpenAiCompatGroundingProvider {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn ground<'a>(
        &'a self,
        request: &'a GroundingRequest,
    ) -> BoxFuture<'a, Result<GroundingResult, ProviderError>> {
        Box::pin(self.ground_once(request))
    }
}

/// Extract assistant text and token usage from a non-streaming Chat
/// Completions response body.
///
/// `choices[0].message.content` may be a plain string or a segmented array
/// of `{"type": "text", "text": ...}` parts.
pub(crate) fn parse_grounding_completion(body: &str) -> Result<GroundingCompletion, ProviderError> {
    let value: Value = serde_json::from_str(body).map_err(|error| {
        ProviderError::InvalidResponse(format!(
            "failed to parse grounding response body: {}",
            truncate_chars(&error.to_string(), 200)
        ))
    })?;
    if value.get("error").is_some() {
        let (_, message) = summarize_error_body(body);
        return Err(ProviderError::InvalidResponse(format!(
            "grounding response reported an error: {}",
            truncate_chars(&message, 200)
        )));
    }
    let usage = parse_usage(&value);
    let content = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"));
    let content_text = match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => {
            let mut text = String::new();
            for part in parts {
                let is_text = part.get("type").and_then(Value::as_str) == Some("text");
                let chunk = part.get("text").and_then(Value::as_str);
                if let (true, Some(chunk)) = (is_text, chunk) {
                    text.push_str(chunk);
                }
            }
            text
        }
        _ => String::new(),
    };
    if content_text.trim().is_empty() {
        return Err(ProviderError::InvalidResponse(
            "grounding response has no message content".to_owned(),
        ));
    }
    Ok(GroundingCompletion {
        content_text,
        usage,
    })
}

/// Tolerantly parse grounding coordinates from raw model text.
///
/// Handles plain JSON and fenced ```json blocks containing `point`,
/// `coordinate`, flat `x`/`y`, `bbox` or `bbox_2d`, explicit
/// `{"found": false}` rejections, and textual fallbacks such as
/// `<box>(x1,y1),(x2,y2)</box>`, `[x1, y1, x2, y2]`, `[x, y]` and `(x, y)`.
pub(crate) fn parse_grounding_text(
    raw: &str,
    coord_scale: f64,
) -> Result<ParsedGrounding, ProviderError> {
    if !coord_scale.is_finite() || coord_scale <= 0.0 {
        return Err(ProviderError::Protocol(
            "grounding coord_scale must be a finite number greater than 0".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::Protocol(
            "grounding response text is empty".to_owned(),
        ));
    }
    for candidate in extraction_candidates(trimmed) {
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            if let Some(parsed) = parse_grounding_json(&value, coord_scale)? {
                return Ok(parsed);
            }
        }
    }
    parse_grounding_text_fallback(trimmed, coord_scale)
}

/// JSON extraction candidates: the whole text, the first fenced code block,
/// and the span between the first `{` and the last `}`.
fn extraction_candidates(trimmed: &str) -> Vec<&str> {
    let mut candidates = vec![trimmed];
    if let (Some(start), Some(end)) = (trimmed.find("```"), trimmed.rfind("```")) {
        if start < end {
            let inner = &trimmed[start + 3..end];
            let inner = match inner.split_once('\n') {
                Some((_, rest)) => rest,
                None => inner,
            };
            candidates.push(inner.trim());
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            candidates.push(&trimmed[start..=end]);
        }
    }
    candidates
}

fn parse_grounding_json(
    value: &Value,
    coord_scale: f64,
) -> Result<Option<ParsedGrounding>, ProviderError> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    if object.get("found") == Some(&Value::Bool(false)) {
        return Err(ProviderError::Protocol(
            "grounding target not found".to_owned(),
        ));
    }
    let bbox = parse_bbox_value(
        object.get("bbox").or_else(|| object.get("bbox_2d")),
        coord_scale,
    )?;
    let mut point = parse_point_value(
        object.get("point").or_else(|| object.get("coordinate")),
        coord_scale,
    )?;
    if point.is_none() {
        point = parse_flat_xy(object, coord_scale)?;
    }
    let (point, bbox) = match (point, bbox) {
        (Some(point), bbox) => (point, bbox),
        (None, Some(bbox)) => (bbox.center(), Some(bbox)),
        (None, None) => return Ok(None),
    };
    let confidence = object
        .get("confidence")
        .and_then(number_from_value)
        .filter(|confidence| confidence.is_finite())
        .map(|confidence| confidence.clamp(0.0, 1.0))
        .unwrap_or(DEFAULT_CONFIDENCE);
    Ok(Some(ParsedGrounding {
        point,
        bbox,
        confidence,
    }))
}

fn parse_point_value(
    value: Option<&Value>,
    coord_scale: f64,
) -> Result<Option<NormalizedPoint>, ProviderError> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Array(items) if items.len() == 2 => point_from_xy(
            number_from_value(&items[0]),
            number_from_value(&items[1]),
            coord_scale,
        ),
        Value::Object(map) => point_from_xy(
            map.get("x").and_then(number_from_value),
            map.get("y").and_then(number_from_value),
            coord_scale,
        ),
        _ => Ok(None),
    }
}

fn parse_flat_xy(
    object: &Map<String, Value>,
    coord_scale: f64,
) -> Result<Option<NormalizedPoint>, ProviderError> {
    point_from_xy(
        object.get("x").and_then(number_from_value),
        object.get("y").and_then(number_from_value),
        coord_scale,
    )
}

fn point_from_xy(
    x: Option<f64>,
    y: Option<f64>,
    coord_scale: f64,
) -> Result<Option<NormalizedPoint>, ProviderError> {
    let (Some(x), Some(y)) = (x, y) else {
        return Ok(None);
    };
    Ok(Some(NormalizedPoint {
        x: validate_coord(x, "point x", coord_scale)?,
        y: validate_coord(y, "point y", coord_scale)?,
    }))
}

fn parse_bbox_value(
    value: Option<&Value>,
    coord_scale: f64,
) -> Result<Option<GroundingBBox>, ProviderError> {
    let Some(Value::Array(items)) = value else {
        return Ok(None);
    };
    if items.len() != 4 {
        return Ok(None);
    }
    let mut numbers = [0.0; 4];
    for (index, item) in items.iter().enumerate() {
        let Some(number) = number_from_value(item) else {
            return Ok(None);
        };
        numbers[index] = number;
    }
    validate_bbox(numbers[0], numbers[1], numbers[2], numbers[3], coord_scale).map(Some)
}

fn validate_coord(value: f64, axis: &str, coord_scale: f64) -> Result<f64, ProviderError> {
    if !value.is_finite() || value < 0.0 || value > coord_scale {
        return Err(ProviderError::Protocol(format!(
            "grounding coordinate {axis} must be a finite number within [0, {coord_scale}], got {value}"
        )));
    }
    Ok(value)
}

fn validate_bbox(
    x_min: f64,
    y_min: f64,
    x_max: f64,
    y_max: f64,
    coord_scale: f64,
) -> Result<GroundingBBox, ProviderError> {
    let x_min = validate_coord(x_min, "bbox x_min", coord_scale)?;
    let y_min = validate_coord(y_min, "bbox y_min", coord_scale)?;
    let x_max = validate_coord(x_max, "bbox x_max", coord_scale)?;
    let y_max = validate_coord(y_max, "bbox y_max", coord_scale)?;
    if x_max < x_min || y_max < y_min {
        return Err(ProviderError::Protocol(format!(
            "grounding bbox is inverted: x=[{x_min}, {x_max}], y=[{y_min}, {y_max}]"
        )));
    }
    Ok(GroundingBBox {
        x_min,
        y_min,
        x_max,
        y_max,
    })
}

fn number_from_value(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<f64>().ok())
    })
}

/// Textual fallbacks: `<box>...</box>` content, the first `[...]` group and
/// the first `(...)` group, each parsed as a list of 2 or 4 numbers.
fn parse_grounding_text_fallback(
    trimmed: &str,
    coord_scale: f64,
) -> Result<ParsedGrounding, ProviderError> {
    let candidates = [
        extract_tag_inner(trimmed, "<box"),
        extract_delimited(trimmed, '[', ']'),
        extract_delimited(trimmed, '(', ')'),
    ];
    for inner in candidates.into_iter().flatten() {
        if let Some(parsed) = parsed_from_number_list(&inner, coord_scale)? {
            return Ok(parsed);
        }
    }
    Err(ProviderError::Protocol(format!(
        "grounding response contains no recognizable coordinates: {}",
        truncate_chars(trimmed, 200)
    )))
}

fn extract_tag_inner(text: &str, tag: &str) -> Option<String> {
    let tag_start = text.find(tag)?;
    let after_tag = tag_start + tag.len();
    let open_end = after_tag + text[after_tag..].find('>')? + 1;
    let close_tag = format!("</{}>", tag.trim_start_matches('<'));
    let close = text[open_end..].find(&close_tag)? + open_end;
    Some(text[open_end..close].to_owned())
}

fn extract_delimited(text: &str, open: char, close: char) -> Option<String> {
    let start = text.find(open)?;
    let end = text[start + 1..].find(close)? + start + 1;
    Some(text[start + 1..end].to_owned())
}

fn parsed_from_number_list(
    text: &str,
    coord_scale: f64,
) -> Result<Option<ParsedGrounding>, ProviderError> {
    let Some(numbers) = split_numbers(text) else {
        return Ok(None);
    };
    match numbers.as_slice() {
        [x, y] => Ok(Some(ParsedGrounding {
            point: NormalizedPoint {
                x: validate_coord(*x, "point x", coord_scale)?,
                y: validate_coord(*y, "point y", coord_scale)?,
            },
            bbox: None,
            confidence: DEFAULT_CONFIDENCE,
        })),
        [x_min, y_min, x_max, y_max] => {
            let bbox = validate_bbox(*x_min, *y_min, *x_max, *y_max, coord_scale)?;
            Ok(Some(ParsedGrounding {
                point: bbox.center(),
                bbox: Some(bbox),
                confidence: DEFAULT_CONFIDENCE,
            }))
        }
        _ => Ok(None),
    }
}

fn split_numbers(text: &str) -> Option<Vec<f64>> {
    let mut numbers = Vec::new();
    for token in text.split([',', ' ', ';', '(', ')', '[', ']']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        numbers.push(token.parse::<f64>().ok()?);
    }
    Some(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_core::config::GroundingProviderConfig;
    use dive_core::secret::SecretString;

    fn provider_with(
        base_url: &str,
        api_key: &str,
        model: &str,
        coord_scale: u32,
    ) -> OpenAiCompatGroundingProvider {
        OpenAiCompatGroundingProvider::new(
            "dashscope_gui".to_owned(),
            GroundingProviderConfig {
                kind: "openai_compat_grounding".to_owned(),
                base_url: base_url.to_owned(),
                api_key: SecretString::new(api_key),
                model: model.to_owned(),
                coord_scale,
                thinking: None,
                session_header: None,
            },
        )
    }

    fn sample_provider() -> OpenAiCompatGroundingProvider {
        provider_with(
            "https://example.invalid/compatible-mode/v1/",
            "sk-secret-grounding",
            "gui-plus",
            1000,
        )
    }

    fn provider_with_options(
        thinking: Option<&str>,
        session_header: Option<&str>,
    ) -> OpenAiCompatGroundingProvider {
        OpenAiCompatGroundingProvider::new(
            "dashscope_gui".to_owned(),
            GroundingProviderConfig {
                kind: "openai_compat_grounding".to_owned(),
                base_url: "https://example.invalid/v1".to_owned(),
                api_key: SecretString::new("sk-session-test"),
                model: "gui-plus".to_owned(),
                coord_scale: 1000,
                thinking: thinking.map(str::to_owned),
                session_header: session_header.map(str::to_owned),
            },
        )
    }

    fn sample_request() -> GroundingRequest {
        GroundingRequest {
            image_jpeg: vec![0xFF, 0xD8, 0x00, 0x01, 0xFF, 0xD9],
            image_width: 1920,
            image_height: 1080,
            target_description: "关闭按钮".to_owned(),
            window_context: Some("设置窗口".to_owned()),
        }
    }

    #[test]
    fn resolves_base_url_and_appends_chat_completions() {
        let provider = sample_provider();
        assert_eq!(
            provider
                .resolve_chat_completions_url()
                .expect("url resolves"),
            "https://example.invalid/compatible-mode/v1/chat/completions"
        );
        let direct = provider_with("http://127.0.0.1:9/v1/chat/completions", "k", "m", 1000);
        assert_eq!(
            direct
                .resolve_chat_completions_url()
                .expect("already joined"),
            "http://127.0.0.1:9/v1/chat/completions"
        );
    }

    #[test]
    fn rejects_invalid_base_urls() {
        for base_url in ["", "  ", "ftp://example.invalid/v1", "https:///v1"] {
            let provider = provider_with(base_url, "k", "m", 1000);
            assert!(
                matches!(
                    provider.resolve_chat_completions_url(),
                    Err(ProviderError::Protocol(_))
                ),
                "base_url {base_url:?} must be rejected"
            );
        }
    }

    #[test]
    fn debug_redacts_api_key() {
        let debug = format!("{:?}", sample_provider());
        assert!(!debug.contains("sk-secret-grounding"));
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("gui-plus"));
    }

    #[test]
    fn request_body_includes_thinking_only_when_configured() {
        let disabled = provider_with_options(Some("disabled"), None);
        let body = disabled.build_request_body(&sample_request());
        assert_eq!(body["thinking"]["type"], "disabled");
        let unset = provider_with_options(None, None);
        let body = unset.build_request_body(&sample_request());
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn debug_shows_session_fields_but_redacts_secrets() {
        let provider = provider_with_options(Some("disabled"), Some("x-opencode-session"));
        let debug = format!("{provider:?}");
        assert!(debug.contains("x-opencode-session"));
        assert!(debug.contains("disabled"));
        assert!(debug.contains("sess-"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("sk-session-test"));
    }

    #[tokio::test]
    async fn invalid_session_header_fails_as_protocol_error_before_http() {
        let provider = provider_with_options(None, Some("bad header"));
        let error = provider
            .ground(&sample_request())
            .await
            .expect_err("invalid header name must fail");
        assert!(matches!(error, ProviderError::Protocol(_)));
        assert!(error.to_string().contains("session_header"));
    }

    #[tokio::test]
    async fn validates_config_and_request_before_any_http() {
        let provider = provider_with("https://example.invalid/v1", "sk-key", "gui-plus", 1000);

        let mut request = sample_request();
        request.image_jpeg.clear();
        assert!(matches!(
            provider.ground(&request).await,
            Err(ProviderError::Protocol(_))
        ));
        let mut request = sample_request();
        request.image_width = 0;
        assert!(matches!(
            provider.ground(&request).await,
            Err(ProviderError::Protocol(_))
        ));
        let mut request = sample_request();
        request.target_description = "   ".to_owned();
        assert!(matches!(
            provider.ground(&request).await,
            Err(ProviderError::Protocol(_))
        ));

        let no_key = provider_with("https://example.invalid/v1", "", "gui-plus", 1000);
        assert!(matches!(
            no_key.ground(&sample_request()).await,
            Err(ProviderError::Authentication(_))
        ));
        let no_model = provider_with("https://example.invalid/v1", "sk-key", "  ", 1000);
        assert!(matches!(
            no_model.ground(&sample_request()).await,
            Err(ProviderError::Protocol(_))
        ));
        let zero_scale = provider_with("https://example.invalid/v1", "sk-key", "gui-plus", 0);
        assert!(matches!(
            zero_scale.ground(&sample_request()).await,
            Err(ProviderError::Protocol(_))
        ));
    }

    #[test]
    fn parses_json_point_bbox_and_confidence() {
        let parsed = parse_grounding_text(
            r#"{"found":true,"point":[512,300],"bbox":[480,280,544,320],"confidence":0.93}"#,
            1000.0,
        )
        .expect("parses");
        assert_eq!(parsed.point, NormalizedPoint { x: 512.0, y: 300.0 });
        assert_eq!(
            parsed.bbox,
            Some(GroundingBBox {
                x_min: 480.0,
                y_min: 280.0,
                x_max: 544.0,
                y_max: 320.0
            })
        );
        assert!((parsed.confidence - 0.93).abs() < 1e-9);
    }

    #[test]
    fn parses_flat_xy_and_coordinate_variants() {
        let flat = parse_grounding_text(r#"{"x":250,"y":750}"#, 1000.0).expect("flat xy");
        assert_eq!(flat.point, NormalizedPoint { x: 250.0, y: 750.0 });
        assert_eq!(flat.bbox, None);
        assert!((flat.confidence - DEFAULT_CONFIDENCE).abs() < 1e-9);
        let coordinate =
            parse_grounding_text(r#"{"coordinate":[120,80]}"#, 1000.0).expect("coordinate");
        assert_eq!(coordinate.point, NormalizedPoint { x: 120.0, y: 80.0 });
        let point_object =
            parse_grounding_text(r#"{"point":{"x":6,"y":9}}"#, 1000.0).expect("point object");
        assert_eq!(point_object.point, NormalizedPoint { x: 6.0, y: 9.0 });
        let string_coords =
            parse_grounding_text(r#"{"point":["512","300"]}"#, 1000.0).expect("string coords");
        assert_eq!(string_coords.point, NormalizedPoint { x: 512.0, y: 300.0 });
    }

    #[test]
    fn parses_bbox_2d_and_computes_center() {
        let parsed =
            parse_grounding_text(r#"{"bbox_2d":[100,100,300,260]}"#, 1000.0).expect("bbox_2d");
        assert_eq!(parsed.point, NormalizedPoint { x: 200.0, y: 180.0 });
        assert_eq!(
            parsed.bbox,
            Some(GroundingBBox {
                x_min: 100.0,
                y_min: 100.0,
                x_max: 300.0,
                y_max: 260.0
            })
        );
    }

    #[test]
    fn parses_markdown_fenced_json_with_surrounding_text() {
        let raw = "定位结果：\n```json\n{\"found\":true,\"point\":[42,64]}\n```\n请查收";
        let parsed = parse_grounding_text(raw, 1000.0).expect("fenced json");
        assert_eq!(parsed.point, NormalizedPoint { x: 42.0, y: 64.0 });
    }

    #[test]
    fn parses_box_tag_and_bracket_fallbacks() {
        let boxed = parse_grounding_text("目标在 <box>(100,100),(300,260)</box> 附近", 1000.0)
            .expect("box tag");
        assert_eq!(boxed.point, NormalizedPoint { x: 200.0, y: 180.0 });
        assert!(boxed.bbox.is_some());
        let bracket4 = parse_grounding_text("[10, 20, 30, 40]", 1000.0).expect("bracket bbox");
        assert_eq!(bracket4.point, NormalizedPoint { x: 20.0, y: 30.0 });
        let bracket2 = parse_grounding_text("[640, 480]", 1000.0).expect("bracket point");
        assert_eq!(bracket2.point, NormalizedPoint { x: 640.0, y: 480.0 });
        let paren = parse_grounding_text("坐标是 (640, 480)", 1000.0).expect("paren point");
        assert_eq!(paren.point, NormalizedPoint { x: 640.0, y: 480.0 });
    }

    #[test]
    fn found_false_returns_not_found_protocol_error() {
        let error = parse_grounding_text(r#"{"found":false}"#, 1000.0).expect_err("not found");
        assert!(matches!(
            error,
            ProviderError::Protocol(ref message) if message == "grounding target not found"
        ));
    }

    #[test]
    fn rejects_out_of_range_nan_and_reversed_bbox() {
        assert!(parse_grounding_text(r#"{"point":[1200,300]}"#, 1000.0).is_err());
        assert!(parse_grounding_text(r#"{"point":[-5,300]}"#, 1000.0).is_err());
        assert!(parse_grounding_text(r#"{"point":["NaN","300"]}"#, 1000.0).is_err());
        assert!(parse_grounding_text(r#"{"bbox":[300,260,100,100]}"#, 1000.0).is_err());
        assert!(parse_grounding_text("[1200, 300]", 1000.0).is_err());
        assert!(parse_grounding_text("完全没有坐标信息", 1000.0).is_err());
        assert!(parse_grounding_text("   ", 1000.0).is_err());
    }

    #[test]
    fn confidence_defaults_and_clamps() {
        let missing = parse_grounding_text(r#"{"point":[1,2]}"#, 1000.0).expect("missing");
        assert!((missing.confidence - 0.8).abs() < 1e-9);
        let high =
            parse_grounding_text(r#"{"point":[1,2],"confidence":1.7}"#, 1000.0).expect("high");
        assert!((high.confidence - 1.0).abs() < 1e-9);
        let low =
            parse_grounding_text(r#"{"point":[1,2],"confidence":-0.5}"#, 1000.0).expect("low");
        assert!(low.confidence.abs() < 1e-9);
        let nan = parse_grounding_text(r#"{"point":[1,2],"confidence":"NaN"}"#, 1000.0)
            .expect("nan confidence");
        assert!((nan.confidence - 0.8).abs() < 1e-9);
    }

    #[test]
    fn parses_completion_string_content_and_deepseek_usage() {
        let body = r#"{"id":"chatcmpl-1","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"{\"found\":true,\"point\":[500,250],\"confidence\":0.9}"}}],"usage":{"prompt_tokens":50,"completion_tokens":5,"total_tokens":55,"prompt_cache_hit_tokens":12}}"#;
        let completion = parse_grounding_completion(body).expect("completion");
        assert_eq!(
            completion.content_text,
            "{\"found\":true,\"point\":[500,250],\"confidence\":0.9}"
        );
        let usage = completion.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, Some(50));
        assert_eq!(usage.completion_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(55));
        assert_eq!(usage.cached_tokens, Some(12));
        let parsed = parse_grounding_text(&completion.content_text, 1000.0).expect("coords");
        assert_eq!(parsed.point, NormalizedPoint { x: 500.0, y: 250.0 });
    }

    #[test]
    fn parses_completion_segmented_content_and_cached_tokens() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,AAA"}},{"type":"text","text":"{\"bbox_2d\":"},{"type":"text","text":"[10,20,110,220]}"}]}}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3,"prompt_tokens_details":{"cached_tokens":4}}}"#;
        let completion = parse_grounding_completion(body).expect("completion");
        assert_eq!(completion.content_text, "{\"bbox_2d\":[10,20,110,220]}");
        assert_eq!(completion.usage.expect("usage").cached_tokens, Some(4));
        let parsed = parse_grounding_text(&completion.content_text, 1000.0).expect("coords");
        assert_eq!(parsed.point, NormalizedPoint { x: 60.0, y: 120.0 });
    }

    #[test]
    fn rejects_completion_without_text_content() {
        assert!(parse_grounding_completion("not json at all").is_err());
        assert!(
            parse_grounding_completion(r#"{"choices":[{"message":{"content":null}}]}"#).is_err()
        );
        assert!(parse_grounding_completion(r#"{"choices":[]}"#).is_err());
        assert!(parse_grounding_completion("{}").is_err());
        let error_body = r#"{"error":{"message":"boom"}}"#;
        assert!(matches!(
            parse_grounding_completion(error_body),
            Err(ProviderError::InvalidResponse(_))
        ));
    }
}
