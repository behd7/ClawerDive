use std::fmt;
use std::fmt::Write as _;

use serde::Deserialize;

/// A string wrapper that never prints its contents via `Debug` or `Display`.
///
/// The raw value is only accessible through [`SecretString::expose`], which is
/// meant for low-level authentication code.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a secret value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicitly reveal the raw secret for authentication or signing code.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Centralized in-memory redactor for logs, metrics and wire captures.
#[derive(Debug, Clone, Default)]
pub struct LogRedactor {
    secrets: Vec<String>,
}

impl LogRedactor {
    /// Build a redactor from registered secret values (empty values ignored).
    pub fn new<I>(secrets: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        let mut secrets: Vec<String> = secrets
            .into_iter()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect();
        secrets.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        secrets.dedup();
        Self { secrets }
    }

    /// Replace registered secret values and common secret patterns with
    /// `[REDACTED]`.
    pub fn redact(&self, input: &str) -> String {
        let mut output = input.to_owned();
        for secret in &self.secrets {
            output = output.replace(secret, "[REDACTED]");
        }
        output = mask_bearer(&output);
        output = mask_assignments(&output, &["api_key=", "apikey=", "api-key="]);
        mask_sk_tokens(&output)
    }
}

fn mask_bearer(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(position) = lower.find("bearer ") else {
            output.push_str(rest);
            break;
        };
        let value_start = position + "bearer ".len();
        output.push_str(&rest[..value_start]);
        let after = &rest[value_start..];
        if let Some(after_redacted) = after.strip_prefix("[REDACTED]") {
            output.push_str("[REDACTED]");
            rest = after_redacted;
            continue;
        }
        let end = after
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | ']' | '}'))
            .unwrap_or(after.len());
        if end > 0 {
            output.push_str("[REDACTED]");
        }
        rest = &after[end..];
    }
    output
}

fn mask_assignments(input: &str, markers: &[&str]) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some((position, marker)) = markers
            .iter()
            .filter_map(|marker| lower.find(marker).map(|position| (position, *marker)))
            .min_by_key(|(position, _)| *position)
        else {
            output.push_str(rest);
            break;
        };
        let value_start = position + marker.len();
        output.push_str(&rest[..value_start]);
        let after = &rest[value_start..];
        if let Some(after_redacted) = after.strip_prefix("[REDACTED]") {
            output.push_str("[REDACTED]");
            rest = after_redacted;
            continue;
        }
        let end = after
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '&' | ';' | ',' | '"' | '\'' | ']' | '}')
            })
            .unwrap_or(after.len());
        if end > 0 {
            output.push_str("[REDACTED]");
        }
        rest = &after[end..];
    }
    output
}

fn mask_sk_tokens(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let boundary = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        if boundary && input[index..].starts_with("sk-") {
            let mut end = index + 3;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            if end > index + 3 {
                output.push_str("[REDACTED]");
                index = end;
                continue;
            }
        }
        if let Some(ch) = input[index..].chars().next() {
            let _ = write!(&mut output, "{ch}");
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    output
}

/// Format user/model text for logs under the sensitive-content policy.
///
/// When `include_sensitive` is false only the character length is retained.
/// When true, secrets are still redacted and the result is truncated to
/// `max_chars` characters.
pub fn format_sensitive_text(
    text: &str,
    include_sensitive: bool,
    max_chars: usize,
    redactor: &LogRedactor,
) -> String {
    if !include_sensitive {
        return format!("[omitted len={}]", text.chars().count());
    }
    let redacted = redactor.redact(text);
    redacted.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redactor_masks_registered_secrets_and_common_patterns() {
        let redactor = LogRedactor::new(vec!["my-secret-key".to_owned(), "ws-secret".to_owned()]);
        let redacted = redactor.redact(
            "key=my-secret-key ws=ws-secret Authorization: Bearer abc.def api_key=plain123 sk-live999",
        );
        assert!(!redacted.contains("my-secret-key"));
        assert!(!redacted.contains("ws-secret"));
        assert!(!redacted.contains("abc.def"));
        assert!(!redacted.contains("plain123"));
        assert!(!redacted.contains("sk-live999"));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn sensitive_text_policy_and_truncation() {
        let redactor = LogRedactor::new(Vec::<String>::new());
        let text = "秘密文本 sk-testsecret";
        assert_eq!(
            format_sensitive_text(text, false, 80, &redactor),
            "[omitted len=18]"
        );
        let included = format_sensitive_text(text, true, 6, &redactor);
        assert_eq!(included.chars().count(), 6);
        let full = format_sensitive_text(text, true, 80, &redactor);
        assert!(!full.contains("sk-testsecret"));
        assert!(full.contains("[REDACTED]"));
    }

    #[test]
    fn redaction_is_idempotent_for_bearer_and_api_key_assignments() {
        let redactor = LogRedactor::new(vec!["secret-value".to_owned()]);
        for input in [
            "Authorization: Bearer token-123",
            "api_key=plain-secret&x=1",
            "key=secret-value Bearer abc.def",
        ] {
            let once = redactor.redact(input);
            let twice = redactor.redact(&once);
            assert_eq!(once, twice);
            assert!(!twice.contains("[REDACTED]]"));
            assert!(twice.contains("[REDACTED]"));
        }
    }
}
