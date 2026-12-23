use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::Deserialize;

use crate::error::CoreError;
use crate::secret::SecretString;

/// Top-level application configuration, aligned with PLAN.md §7.1.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub realtime: RealtimeConfig,
    pub grounding: GroundingConfig,
    pub capture: CaptureConfig,
    pub safety: SafetyConfig,
}

/// General application behavior.
#[derive(Debug, Clone, Deserialize)]
pub struct GeneralConfig {
    pub mode: ExecutionMode,
    pub hotkey_toggle: String,
    pub language: String,
}

/// Execution mode selects how much autonomy the agent has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    /// Automatically execute L0/L1 actions; confirm L2.
    Drive,
    /// Confirm L1 and L2 actions; allow L0.
    Ask,
    /// Never execute directly; only guide the user.
    Guide,
}

impl ExecutionMode {
    /// Lowercase configuration representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::Ask => "ask",
            Self::Guide => "guide",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration of the realtime (fast brain) provider section.
#[derive(Debug, Clone, Deserialize)]
pub struct RealtimeConfig {
    pub active_provider: String,
    pub providers: BTreeMap<String, RealtimeProviderConfig>,
}

/// A single realtime provider entry.
#[derive(Debug, Clone, Deserialize)]
pub struct RealtimeProviderConfig {
    pub kind: String,
    pub workspace_id: SecretString,
    pub api_key: SecretString,
    pub endpoint: String,
    pub model: String,
    pub vad_mode: VadMode,
    pub voice: String,
}

/// Voice activity detection mode for realtime sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VadMode {
    SemanticVad,
    ServerVad,
    Manual,
}

/// Configuration of the grounding (visual localization) provider section.
#[derive(Debug, Clone, Deserialize)]
pub struct GroundingConfig {
    pub active_provider: String,
    pub providers: BTreeMap<String, GroundingProviderConfig>,
}

/// A single grounding provider entry.
#[derive(Debug, Clone, Deserialize)]
pub struct GroundingProviderConfig {
    pub kind: String,
    pub base_url: String,
    pub api_key: SecretString,
    pub model: String,
    pub coord_scale: u32,
}

/// Screen capture and frame streaming settings.
#[derive(Debug, Clone, Deserialize)]
pub struct CaptureConfig {
    pub idle_fps: f64,
    pub active_fps: f64,
    pub verify_delays_ms: Vec<u64>,
    pub stream_max_width: u32,
    pub grounding_max_width: u32,
    pub jpeg_quality: u8,
}

/// Safety and human-in-the-loop settings.
#[derive(Debug, Clone, Deserialize)]
pub struct SafetyConfig {
    pub double_esc_abort: bool,
    pub mouse_override_px: u32,
    pub confirm_high_risk: bool,
    pub privacy_window_patterns: Vec<String>,
}

impl AppConfig {
    /// Load a configuration file, resolving placeholders from the process environment.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&contents)
    }

    /// Parse a TOML string, resolving placeholders from the process environment.
    pub fn from_toml_str(input: &str) -> Result<Self, CoreError> {
        Self::from_toml_str_with_env(input, |name| std::env::var(name).ok())
    }

    /// Parse a TOML string using an injected environment lookup.
    ///
    /// The lookup closure receives the variable name without `${` or `}` and
    /// returns `None` when the variable is not set. Validation is performed
    /// after placeholders are resolved.
    pub fn from_toml_str_with_env<F>(input: &str, lookup: F) -> Result<Self, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let raw: toml::Value =
            toml::from_str(input).map_err(|error| CoreError::ConfigParse(error.to_string()))?;
        let resolved = resolve_env_placeholders(raw, &lookup)?;
        let config: Self = resolved
            .try_into()
            .map_err(|error: toml::de::Error| CoreError::ConfigParse(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Validate semantic constraints that TOML deserialization cannot catch.
    pub fn validate(&self) -> Result<(), CoreError> {
        if !self
            .realtime
            .providers
            .contains_key(&self.realtime.active_provider)
        {
            return Err(CoreError::ConfigValidation(format!(
                "realtime.active_provider `{}` is not defined under [realtime.providers]",
                self.realtime.active_provider
            )));
        }

        if !self
            .grounding
            .providers
            .contains_key(&self.grounding.active_provider)
        {
            return Err(CoreError::ConfigValidation(format!(
                "grounding.active_provider `{}` is not defined under [grounding.providers]",
                self.grounding.active_provider
            )));
        }

        if !self.capture.idle_fps.is_finite() || self.capture.idle_fps <= 0.0 {
            return Err(CoreError::ConfigValidation(format!(
                "capture.idle_fps must be a finite number greater than 0, got {}",
                self.capture.idle_fps
            )));
        }

        if !self.capture.active_fps.is_finite() || self.capture.active_fps <= 0.0 {
            return Err(CoreError::ConfigValidation(format!(
                "capture.active_fps must be a finite number greater than 0, got {}",
                self.capture.active_fps
            )));
        }

        if !(1..=100).contains(&self.capture.jpeg_quality) {
            return Err(CoreError::ConfigValidation(format!(
                "capture.jpeg_quality must be within 1..=100, got {}",
                self.capture.jpeg_quality
            )));
        }

        if self.capture.stream_max_width == 0 {
            return Err(CoreError::ConfigValidation(
                "capture.stream_max_width must be greater than 0".to_owned(),
            ));
        }

        if self.capture.grounding_max_width == 0 {
            return Err(CoreError::ConfigValidation(
                "capture.grounding_max_width must be greater than 0".to_owned(),
            ));
        }

        for (name, provider) in &self.grounding.providers {
            if provider.coord_scale == 0 {
                return Err(CoreError::ConfigValidation(format!(
                    "grounding.providers.{name}.coord_scale must be greater than 0"
                )));
            }
        }

        Ok(())
    }
}

fn resolve_env_placeholders<F>(value: toml::Value, lookup: &F) -> Result<toml::Value, CoreError>
where
    F: Fn(&str) -> Option<String>,
{
    match value {
        toml::Value::String(raw) => Ok(toml::Value::String(resolve_string(&raw, lookup)?)),
        toml::Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(resolve_env_placeholders(item, lookup)?);
            }
            Ok(toml::Value::Array(resolved))
        }
        toml::Value::Table(table) => {
            let mut resolved = toml::map::Map::new();
            for (key, item) in table {
                resolved.insert(key, resolve_env_placeholders(item, lookup)?);
            }
            Ok(toml::Value::Table(resolved))
        }
        other => Ok(other),
    }
}

fn resolve_string<F>(input: &str, lookup: &F) -> Result<String, CoreError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut output = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                if name.is_empty() {
                    return Err(CoreError::ConfigValidation(
                        "empty environment variable placeholder".to_owned(),
                    ));
                }
                let value =
                    lookup(name).ok_or_else(|| CoreError::MissingEnvVar(name.to_owned()))?;
                output.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                // Leave an unclosed placeholder untouched so schema validation
                // can still report a meaningful configuration error.
                output.push_str(&rest[start..]);
                rest = "";
            }
        }
    }

    output.push_str(rest);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> &'static str {
        r#"
[general]
mode = "ask"
hotkey_toggle = "Ctrl+Shift+Space"
language = "zh-CN"

[realtime]
active_provider = "dashscope"

[realtime.providers.dashscope]
kind = "qwen_omni_realtime"
workspace_id = "ws-123"
api_key = "sk-123"
endpoint = "wss://example.invalid/realtime"
model = "test-model"
vad_mode = "server_vad"
voice = "Cherry"

[grounding]
active_provider = "dashscope_gui"

[grounding.providers.dashscope_gui]
kind = "openai_compat_grounding"
base_url = "https://example.invalid/v1"
api_key = "sk-456"
model = "test-grounding"
coord_scale = 1000

[capture]
idle_fps = 0.5
active_fps = 1.5
verify_delays_ms = [250, 700, 1400]
stream_max_width = 1280
grounding_max_width = 1920
jpeg_quality = 70

[safety]
double_esc_abort = true
mouse_override_px = 15
confirm_high_risk = true
privacy_window_patterns = []
"#
    }

    #[test]
    fn parses_sample_config() {
        let config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("sample config should parse");
        assert_eq!(config.general.mode, ExecutionMode::Ask);
        assert_eq!(
            config.realtime.providers["dashscope"].vad_mode,
            VadMode::ServerVad
        );
        assert_eq!(
            config.realtime.providers["dashscope"].api_key.expose(),
            "sk-123"
        );
        assert_eq!(config.capture.verify_delays_ms, vec![250, 700, 1400]);
        assert_eq!(
            config.grounding.providers["dashscope_gui"].coord_scale,
            1000
        );
    }

    #[test]
    fn rejects_unknown_active_provider() {
        let mut config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("sample config should parse");
        config.realtime.active_provider = "missing".to_owned();
        let error = config
            .validate()
            .expect_err("missing provider must be rejected");
        assert!(matches!(error, CoreError::ConfigValidation(_)));
    }

    #[test]
    fn rejects_out_of_range_values() {
        let mut config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("sample config should parse");
        config.capture.idle_fps = 0.0;
        assert!(matches!(
            config.validate(),
            Err(CoreError::ConfigValidation(_))
        ));

        config.capture.idle_fps = 0.5;
        config.capture.jpeg_quality = 0;
        assert!(matches!(
            config.validate(),
            Err(CoreError::ConfigValidation(_))
        ));

        config.capture.jpeg_quality = 101;
        assert!(matches!(
            config.validate(),
            Err(CoreError::ConfigValidation(_))
        ));

        config.capture.jpeg_quality = 70;
        config
            .grounding
            .providers
            .get_mut("dashscope_gui")
            .expect("provider exists")
            .coord_scale = 0;
        assert!(matches!(
            config.validate(),
            Err(CoreError::ConfigValidation(_))
        ));
    }

    #[test]
    fn substitutes_placeholders_and_reports_missing_vars() {
        let input = r#"
[general]
mode = "drive"
hotkey_toggle = "Ctrl+Shift+Space"
language = "zh-CN"

[realtime]
active_provider = "p"

[realtime.providers.p]
kind = "k"
workspace_id = "${WS}"
api_key = "${KEY}"
endpoint = "wss://example.invalid"
model = "m"
vad_mode = "manual"
voice = "v"

[grounding]
active_provider = "g"

[grounding.providers.g]
kind = "k"
base_url = "https://example.invalid"
api_key = "${KEY}"
model = "m"
coord_scale = 1000

[capture]
idle_fps = 1.0
active_fps = 2.0
verify_delays_ms = []
stream_max_width = 640
grounding_max_width = 1280
jpeg_quality = 50

[safety]
double_esc_abort = true
mouse_override_px = 15
confirm_high_risk = true
privacy_window_patterns = []
"#;

        let config = AppConfig::from_toml_str_with_env(input, |name| match name {
            "WS" => Some("ws-test".to_owned()),
            "KEY" => Some("sk-test".to_owned()),
            _ => None,
        })
        .expect("placeholders should resolve");
        assert_eq!(
            config.realtime.providers["p"].workspace_id.expose(),
            "ws-test"
        );
        assert_eq!(config.realtime.providers["p"].api_key.expose(), "sk-test");
        assert_eq!(config.grounding.providers["g"].api_key.expose(), "sk-test");

        let error = AppConfig::from_toml_str_with_env(input, |name| match name {
            "WS" => Some("ws-test".to_owned()),
            _ => None,
        })
        .expect_err("missing KEY must fail");
        match error {
            CoreError::MissingEnvVar(name) => assert_eq!(name, "KEY"),
            other => panic!("unexpected error: {other}"),
        }
    }
}
