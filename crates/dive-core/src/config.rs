use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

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
    #[serde(default)]
    pub logging: LoggingConfig,
}

/// Tolerant, non-secret configuration metadata used to open the desktop UI
/// even when strict `${ENV}` / DPAPI resolution is not yet possible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfigMetadata {
    pub mode: ExecutionMode,
    pub hotkey_toggle: String,
    pub active_realtime: String,
    pub available_realtime: Vec<String>,
    pub active_grounding: String,
    pub available_grounding: Vec<String>,
    pub confirm_high_risk: bool,
}

/// Default per-turn tool-call round limit (see `GeneralConfig::max_tool_rounds`).
///
/// Counts model decision rounds: one `desktop_batch` call is one round, so
/// 25 rounds comfortably cover 100+ real GUI actions.
pub const DEFAULT_MAX_TOOL_ROUNDS: usize = 25;
/// Largest accepted `general.max_tool_rounds` value.
const MAX_TOOL_ROUNDS_UPPER_BOUND: usize = 200;

fn default_max_tool_rounds() -> usize {
    DEFAULT_MAX_TOOL_ROUNDS
}

/// General application behavior.
#[derive(Debug, Clone, Deserialize)]
pub struct GeneralConfig {
    pub mode: ExecutionMode,
    pub hotkey_toggle: String,
    pub language: String,
    /// Maximum tool-call rounds per user turn (guards against runaway
    /// loops burning quota).
    #[serde(default = "default_max_tool_rounds")]
    pub max_tool_rounds: usize,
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
    #[serde(default)]
    pub workspace_id: Option<SecretString>,
    pub api_key: SecretString,
    pub endpoint: String,
    pub model: String,
    #[serde(default)]
    pub vad_mode: Option<VadMode>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    /// Optional session-affinity header name (e.g. `x-opencode-session`)
    /// whose value stays stable across all requests of one session.
    #[serde(default)]
    pub session_header: Option<String>,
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
    /// Optional model thinking mode: `"disabled"` or `"enabled"`.
    #[serde(default)]
    pub thinking: Option<String>,
    /// Optional session-affinity header name attached to every request.
    #[serde(default)]
    pub session_header: Option<String>,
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

/// Local runtime logging and telemetry output settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub dir: String,
    pub console_level: String,
    pub file_level: String,
    pub retention_days: u32,
    pub enable_metrics_jsonl: bool,
    pub include_sensitive_content: bool,
    pub trace_wire: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            dir: "./logs".to_owned(),
            console_level: "warn".to_owned(),
            file_level: "info".to_owned(),
            retention_days: 7,
            enable_metrics_jsonl: true,
            include_sensitive_content: false,
            trace_wire: false,
        }
    }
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

    /// Load a configuration file and auto-discover `.env` for placeholder
    /// fallback. Process environment variables take precedence over `.env`.
    pub fn load_from_file_with_dotenv(
        path: impl AsRef<Path>,
    ) -> Result<(Self, Option<PathBuf>), CoreError> {
        Self::load_from_file_with_dotenv_and_provider(path, None)
    }

    /// Same as [`Self::load_from_file_with_dotenv`], optionally overriding
    /// `realtime.active_provider` before strict placeholder resolution.
    pub fn load_from_file_with_dotenv_and_provider(
        path: impl AsRef<Path>,
        realtime_provider_override: Option<&str>,
    ) -> Result<(Self, Option<PathBuf>), CoreError> {
        Self::load_from_file_with_secret_lookup(path, realtime_provider_override, |_| None)
    }

    /// Load a configuration file resolving `${VAR}` placeholders with the
    /// priority **process environment > `.env` file > `fallback_lookup`**.
    ///
    /// `fallback_lookup` lets Windows callers plug in the DPAPI-encrypted
    /// secret vault without changing the `.env` workflow: it is only consulted
    /// when neither the process environment nor the discovered `.env` file
    /// defines the variable. Active-provider placeholders remain mandatory
    /// and inactive providers keep unresolved placeholders as before.
    pub fn load_from_file_with_secret_lookup<F>(
        path: impl AsRef<Path>,
        realtime_provider_override: Option<&str>,
        fallback_lookup: F,
    ) -> Result<(Self, Option<PathBuf>), CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::load_from_file_with_providers_and_secret_lookup(
            path,
            realtime_provider_override,
            None,
            fallback_lookup,
        )
    }

    /// Same as [`Self::load_from_file_with_secret_lookup`], optionally
    /// overriding `grounding.active_provider` before strict placeholder
    /// resolution and validation.
    pub fn load_from_file_with_providers_and_secret_lookup<F>(
        path: impl AsRef<Path>,
        realtime_provider_override: Option<&str>,
        grounding_provider_override: Option<&str>,
        fallback_lookup: F,
    ) -> Result<(Self, Option<PathBuf>), CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;

        let mut dotenv_path = None;
        let mut dotenv = BTreeMap::new();
        let mut candidates = Vec::new();
        if let Some(parent) = path.parent() {
            candidates.push(parent.join(".env"));
        } else {
            candidates.push(PathBuf::from(".env"));
        }
        candidates.push(PathBuf::from(".env"));
        for candidate in candidates {
            if candidate.is_file() {
                if let Ok(dotenv_contents) = std::fs::read_to_string(&candidate) {
                    dotenv = crate::dotenv::parse_dotenv(&dotenv_contents);
                    dotenv_path = Some(candidate);
                    break;
                }
            }
        }

        let config = Self::from_toml_str_with_env_and_providers(
            &contents,
            realtime_provider_override,
            grounding_provider_override,
            |name| {
                std::env::var(name)
                    .ok()
                    .or_else(|| dotenv.get(name).cloned())
                    .or_else(|| fallback_lookup(name))
            },
        )?;
        Ok((config, dotenv_path))
    }

    /// Read tolerant UI metadata from a TOML file without resolving
    /// `${ENV}` placeholders, so the desktop UI can still launch and let the
    /// user store missing secrets in DPAPI.
    pub fn inspect_ui_metadata_from_file(
        path: impl AsRef<Path>,
    ) -> Result<UiConfigMetadata, CoreError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        inspect_ui_metadata_from_toml_str(&contents)
    }

    /// Discover the default local configuration path in priority order:
    /// `./config.local.toml`, `%APPDATA%\ClawerDive\config.toml`,
    /// `./config.example.toml`.
    pub fn discover_config_path() -> Option<PathBuf> {
        let local = PathBuf::from("config.local.toml");
        if local.is_file() {
            return Some(local);
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let appdata_path = PathBuf::from(appdata)
                .join("ClawerDive")
                .join("config.toml");
            if appdata_path.is_file() {
                return Some(appdata_path);
            }
        }
        let example = PathBuf::from("config.example.toml");
        if example.is_file() {
            return Some(example);
        }
        None
    }

    /// Parse a TOML string, resolving placeholders from the process environment.
    pub fn from_toml_str(input: &str) -> Result<Self, CoreError> {
        Self::from_toml_str_with_env(input, |name| std::env::var(name).ok())
    }

    /// Parse a TOML string using an injected environment lookup.
    ///
    /// Only placeholders in the active realtime and grounding providers are
    /// mandatory; inactive providers resolve variables when present and keep
    /// unresolved placeholders otherwise.
    pub fn from_toml_str_with_env<F>(input: &str, lookup: F) -> Result<Self, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_toml_str_with_env_and_provider(input, None, lookup)
    }

    /// Parse a TOML string with an optional realtime provider override applied
    /// before active-provider placeholder resolution and validation.
    pub fn from_toml_str_with_env_and_provider<F>(
        input: &str,
        realtime_provider_override: Option<&str>,
        lookup: F,
    ) -> Result<Self, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_toml_str_with_env_and_providers(input, realtime_provider_override, None, lookup)
    }

    /// Parse a TOML string with optional realtime and grounding provider
    /// overrides applied before strict active-provider placeholder resolution
    /// and validation.
    pub fn from_toml_str_with_env_and_providers<F>(
        input: &str,
        realtime_provider_override: Option<&str>,
        grounding_provider_override: Option<&str>,
        lookup: F,
    ) -> Result<Self, CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let raw: toml::Value =
            toml::from_str(input).map_err(|error| CoreError::ConfigParse(error.to_string()))?;
        let realtime_active = realtime_provider_override.map(str::to_owned).or_else(|| {
            raw.get("realtime")
                .and_then(|value| value.get("active_provider"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        });
        let grounding_active = grounding_provider_override.map(str::to_owned).or_else(|| {
            raw.get("grounding")
                .and_then(|value| value.get("active_provider"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        });
        let mut resolved = resolve_root(
            raw,
            &lookup,
            realtime_active.as_deref(),
            grounding_active.as_deref(),
        )?;
        if let Some(override_name) = realtime_provider_override {
            if let Some(realtime) = resolved
                .get_mut("realtime")
                .and_then(toml::Value::as_table_mut)
            {
                realtime.insert(
                    "active_provider".to_owned(),
                    toml::Value::String(override_name.to_owned()),
                );
            }
        }
        if let Some(override_name) = grounding_provider_override {
            if let Some(grounding) = resolved
                .get_mut("grounding")
                .and_then(toml::Value::as_table_mut)
            {
                grounding.insert(
                    "active_provider".to_owned(),
                    toml::Value::String(override_name.to_owned()),
                );
            }
        }
        let config: Self = resolved
            .try_into()
            .map_err(|error: toml::de::Error| CoreError::ConfigParse(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Collect all non-empty configured secret values for centralized
    /// redaction. Values are returned only for in-memory replacement.
    pub fn collect_secret_values(&self) -> Vec<String> {
        let mut values = Vec::new();
        for provider in self.realtime.providers.values() {
            values.push(provider.api_key.expose().to_owned());
            if let Some(workspace_id) = &provider.workspace_id {
                values.push(workspace_id.expose().to_owned());
            }
        }
        for provider in self.grounding.providers.values() {
            values.push(provider.api_key.expose().to_owned());
        }
        values.retain(|value| !value.trim().is_empty());
        values.sort();
        values.dedup();
        values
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

        if self.general.max_tool_rounds == 0 {
            return Err(CoreError::ConfigValidation(
                "general.max_tool_rounds must be at least 1".to_owned(),
            ));
        }

        if self.general.max_tool_rounds > MAX_TOOL_ROUNDS_UPPER_BOUND {
            return Err(CoreError::ConfigValidation(format!(
                "general.max_tool_rounds must be at most {MAX_TOOL_ROUNDS_UPPER_BOUND}"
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

        for (name, provider) in &self.realtime.providers {
            if let Some(thinking) = &provider.thinking {
                if !matches!(thinking.as_str(), "disabled" | "enabled") {
                    return Err(CoreError::ConfigValidation(format!(
                        "realtime.providers.{name}.thinking must be \"disabled\" or \"enabled\", got `{thinking}`"
                    )));
                }
            }
            if let Some(header) = &provider.session_header {
                validate_session_header_name(
                    &format!("realtime.providers.{name}.session_header"),
                    header,
                )?;
            }
        }

        for (name, provider) in &self.grounding.providers {
            if provider.coord_scale == 0 {
                return Err(CoreError::ConfigValidation(format!(
                    "grounding.providers.{name}.coord_scale must be greater than 0"
                )));
            }
            if let Some(thinking) = &provider.thinking {
                if !matches!(thinking.as_str(), "disabled" | "enabled") {
                    return Err(CoreError::ConfigValidation(format!(
                        "grounding.providers.{name}.thinking must be \"disabled\" or \"enabled\", got `{thinking}`"
                    )));
                }
            }
            if let Some(header) = &provider.session_header {
                validate_session_header_name(
                    &format!("grounding.providers.{name}.session_header"),
                    header,
                )?;
            }
        }

        if self.logging.dir.trim().is_empty() {
            return Err(CoreError::ConfigValidation(
                "logging.dir must not be empty".to_owned(),
            ));
        }
        if self.logging.retention_days == 0 {
            return Err(CoreError::ConfigValidation(
                "logging.retention_days must be at least 1".to_owned(),
            ));
        }
        for (field, value) in [
            ("logging.console_level", &self.logging.console_level),
            ("logging.file_level", &self.logging.file_level),
        ] {
            if tracing_subscriber::EnvFilter::try_new(value).is_err() {
                return Err(CoreError::ConfigValidation(format!(
                    "{field} is not a valid tracing filter: `{value}`"
                )));
            }
        }

        Ok(())
    }
}

fn inspect_ui_metadata_from_toml_str(input: &str) -> Result<UiConfigMetadata, CoreError> {
    let raw: toml::Value =
        toml::from_str(input).map_err(|error| CoreError::ConfigParse(error.to_string()))?;
    let general = raw.get("general").and_then(toml::Value::as_table);
    let mode = general
        .and_then(|table| table.get("mode"))
        .and_then(toml::Value::as_str)
        .and_then(parse_execution_mode)
        .unwrap_or(ExecutionMode::Drive);
    let hotkey_toggle = general
        .and_then(|table| table.get("hotkey_toggle"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Ctrl+Shift+Space")
        .to_owned();
    let confirm_high_risk = raw
        .get("safety")
        .and_then(toml::Value::as_table)
        .and_then(|table| table.get("confirm_high_risk"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);

    let (active_realtime, mut available_realtime) = inspect_provider_section(&raw, "realtime");
    available_realtime.sort();
    let (active_grounding, mut available_grounding) = inspect_provider_section(&raw, "grounding");
    available_grounding.sort();

    Ok(UiConfigMetadata {
        mode,
        hotkey_toggle,
        active_realtime,
        available_realtime,
        active_grounding,
        available_grounding,
        confirm_high_risk,
    })
}

fn inspect_provider_section(raw: &toml::Value, section: &str) -> (String, Vec<String>) {
    let Some(table) = raw.get(section).and_then(toml::Value::as_table) else {
        return (String::new(), Vec::new());
    };
    let available = table
        .get("providers")
        .and_then(toml::Value::as_table)
        .map(|providers| providers.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let active = table
        .get("active_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| available.first().cloned())
        .unwrap_or_default();
    (active, available)
}

fn parse_execution_mode(raw: &str) -> Option<ExecutionMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "drive" => Some(ExecutionMode::Drive),
        "ask" => Some(ExecutionMode::Ask),
        "guide" => Some(ExecutionMode::Guide),
        _ => None,
    }
}

/// Validate a session-affinity header name: trimmed non-empty and limited
/// to ASCII letters, digits, `-` and `_` (a safe HTTP header token subset).
fn validate_session_header_name(field: &str, header: &str) -> Result<(), CoreError> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return Err(CoreError::ConfigValidation(format!(
            "{field} must not be empty or whitespace when set"
        )));
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(CoreError::ConfigValidation(format!(
            "{field} must contain only ASCII letters, digits, `-` or `_`, got `{trimmed}`"
        )));
    }
    Ok(())
}

fn resolve_root<F>(
    value: toml::Value,
    lookup: &F,
    realtime_active: Option<&str>,
    grounding_active: Option<&str>,
) -> Result<toml::Value, CoreError>
where
    F: Fn(&str) -> Option<String>,
{
    let toml::Value::Table(table) = value else {
        return resolve_env_placeholders(value, lookup, true);
    };
    let mut resolved = toml::map::Map::new();
    for (key, item) in table {
        let item = match key.as_str() {
            "realtime" => resolve_section(item, lookup, realtime_active)?,
            "grounding" => resolve_section(item, lookup, grounding_active)?,
            _ => resolve_env_placeholders(item, lookup, true)?,
        };
        resolved.insert(key, item);
    }
    Ok(toml::Value::Table(resolved))
}

fn resolve_section<F>(
    value: toml::Value,
    lookup: &F,
    active_provider: Option<&str>,
) -> Result<toml::Value, CoreError>
where
    F: Fn(&str) -> Option<String>,
{
    let toml::Value::Table(table) = value else {
        return resolve_env_placeholders(value, lookup, true);
    };
    let mut resolved = toml::map::Map::new();
    for (key, item) in table {
        if key == "providers" {
            let toml::Value::Table(providers) = item else {
                resolved.insert(key, resolve_env_placeholders(item, lookup, true)?);
                continue;
            };
            let mut resolved_providers = toml::map::Map::new();
            for (name, provider) in providers {
                let strict = active_provider.is_some_and(|active| active == name);
                resolved_providers
                    .insert(name, resolve_env_placeholders(provider, lookup, strict)?);
            }
            resolved.insert(key, toml::Value::Table(resolved_providers));
        } else {
            resolved.insert(key, resolve_env_placeholders(item, lookup, true)?);
        }
    }
    Ok(toml::Value::Table(resolved))
}

fn resolve_env_placeholders<F>(
    value: toml::Value,
    lookup: &F,
    strict: bool,
) -> Result<toml::Value, CoreError>
where
    F: Fn(&str) -> Option<String>,
{
    match value {
        toml::Value::String(raw) => Ok(toml::Value::String(resolve_string(&raw, lookup, strict)?)),
        toml::Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(resolve_env_placeholders(item, lookup, strict)?);
            }
            Ok(toml::Value::Array(resolved))
        }
        toml::Value::Table(table) => {
            let mut resolved = toml::map::Map::new();
            for (key, item) in table {
                resolved.insert(key, resolve_env_placeholders(item, lookup, strict)?);
            }
            Ok(toml::Value::Table(resolved))
        }
        other => Ok(other),
    }
}

fn resolve_string<F>(input: &str, lookup: &F, strict: bool) -> Result<String, CoreError>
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
                match lookup(name) {
                    Some(value) => output.push_str(&value),
                    None if strict => {
                        return Err(CoreError::MissingEnvVar(name.to_owned()));
                    }
                    None => {
                        output.push_str("${");
                        output.push_str(name);
                        output.push('}');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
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
            Some(VadMode::ServerVad)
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
    fn max_tool_rounds_defaults_customizes_and_validates() {
        assert_eq!(DEFAULT_MAX_TOOL_ROUNDS, 25);

        // Legacy configs that omit `max_tool_rounds` fall back to the default.
        let config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("sample config should parse");
        assert_eq!(config.general.max_tool_rounds, DEFAULT_MAX_TOOL_ROUNDS);
        assert_eq!(config.general.max_tool_rounds, 25);
        config.validate().expect("default max_tool_rounds is valid");

        let mut customized = AppConfig::from_toml_str_with_env(
            &sample_config().replace(
                "language = \"zh-CN\"",
                "language = \"zh-CN\"\nmax_tool_rounds = 30",
            ),
            |_| None,
        )
        .expect("customized config should parse");
        assert_eq!(customized.general.max_tool_rounds, 30);
        customized
            .validate()
            .expect("custom max_tool_rounds is valid");

        // 1..=200 is accepted (boundary values included).
        customized.general.max_tool_rounds = 1;
        customized.validate().expect("min max_tool_rounds is valid");
        customized.general.max_tool_rounds = 200;
        customized
            .validate()
            .expect("upper bound max_tool_rounds is valid");

        customized.general.max_tool_rounds = 0;
        let error = customized
            .validate()
            .expect_err("zero max_tool_rounds must be rejected");
        assert!(matches!(error, CoreError::ConfigValidation(_)));
        assert!(error
            .to_string()
            .contains("general.max_tool_rounds must be at least 1"));

        customized.general.max_tool_rounds = 201;
        let error = customized
            .validate()
            .expect_err("max_tool_rounds above 200 must be rejected");
        assert!(matches!(error, CoreError::ConfigValidation(_)));
        assert!(error
            .to_string()
            .contains("general.max_tool_rounds must be at most 200"));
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
    fn validates_session_header_and_grounding_thinking() {
        let mut config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("sample config should parse");
        config
            .realtime
            .providers
            .get_mut("dashscope")
            .expect("realtime provider exists")
            .session_header = Some("x-opencode-session".to_owned());
        let grounding = config
            .grounding
            .providers
            .get_mut("dashscope_gui")
            .expect("grounding provider exists");
        grounding.thinking = Some("disabled".to_owned());
        grounding.session_header = Some("x-opencode-session".to_owned());
        config.validate().expect("valid extensions accepted");

        config
            .grounding
            .providers
            .get_mut("dashscope_gui")
            .expect("grounding provider exists")
            .thinking = Some("sometimes".to_owned());
        assert!(matches!(
            config.validate(),
            Err(CoreError::ConfigValidation(_))
        ));

        let grounding = config
            .grounding
            .providers
            .get_mut("dashscope_gui")
            .expect("grounding provider exists");
        grounding.thinking = Some("enabled".to_owned());
        grounding.session_header = Some("   ".to_owned());
        assert!(matches!(
            config.validate(),
            Err(CoreError::ConfigValidation(_))
        ));

        for invalid in ["bad header", "bad:header", "bad\nheader", "bad\tname"] {
            config
                .realtime
                .providers
                .get_mut("dashscope")
                .expect("realtime provider exists")
                .session_header = Some(invalid.to_owned());
            assert!(
                matches!(config.validate(), Err(CoreError::ConfigValidation(_))),
                "session header {invalid:?} must be rejected"
            );
        }

        config
            .realtime
            .providers
            .get_mut("dashscope")
            .expect("realtime provider exists")
            .session_header = Some("x_opencode_session".to_owned());
        config
            .grounding
            .providers
            .get_mut("dashscope_gui")
            .expect("grounding provider exists")
            .session_header = Some("X-Opencode-Session".to_owned());
        config.validate().expect("valid header names accepted");
    }

    #[test]
    fn old_configs_without_new_fields_stay_compatible() {
        let config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("old config should parse");
        config.validate().expect("old config stays valid");
        assert_eq!(config.realtime.providers["dashscope"].session_header, None);
        assert_eq!(config.grounding.providers["dashscope_gui"].thinking, None);
        assert_eq!(
            config.grounding.providers["dashscope_gui"].session_header,
            None
        );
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
            config.realtime.providers["p"]
                .workspace_id
                .as_ref()
                .map(SecretString::expose),
            Some("ws-test")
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

    #[test]
    fn only_active_provider_placeholders_are_required() {
        let input = r#"
[general]
mode = "drive"
hotkey_toggle = "Ctrl+Shift+Space"
language = "zh-CN"

[realtime]
active_provider = "dashscope_vlm"

[realtime.providers.dashscope]
kind = "qwen_omni_realtime"
workspace_id = "${MISSING_WS}"
api_key = "${KEY}"
endpoint = "wss://example.invalid"
model = "m"

[realtime.providers.dashscope_vlm]
kind = "openai_compat_vlm"
api_key = "${KEY}"
endpoint = "https://example.invalid/v1"
model = "vlm"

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
            "KEY" => Some("sk-test".to_owned()),
            _ => None,
        })
        .expect("inactive provider placeholder must not fail");
        assert_eq!(
            config.realtime.providers["dashscope_vlm"]
                .workspace_id
                .as_ref()
                .map(SecretString::expose),
            None
        );
        assert_eq!(
            config.realtime.providers["dashscope"]
                .workspace_id
                .as_ref()
                .map(SecretString::expose),
            Some("${MISSING_WS}")
        );

        let active_missing = input.replace(
            "active_provider = \"dashscope_vlm\"",
            "active_provider = \"dashscope\"",
        );
        let error = AppConfig::from_toml_str_with_env(&active_missing, |name| match name {
            "KEY" => Some("sk-test".to_owned()),
            _ => None,
        })
        .expect_err("active provider missing variable must fail");
        match error {
            CoreError::MissingEnvVar(name) => assert_eq!(name, "MISSING_WS"),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn dotenv_loading_prefers_process_env_and_fills_missing_vars() {
        let dir =
            std::env::temp_dir().join(format!("clawerdive-dotenv-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("config.toml");
        let env_path = dir.join(".env");
        std::fs::write(
            &env_path,
            "CLAWERDIVE_TEST_FROM_DOTENV=from-dotenv\nPATH=from-dotenv\n",
        )
        .expect("write .env");
        std::fs::write(
            &config_path,
            sample_config()
                .replace("ws-123", "${PATH}")
                .replace("sk-123", "${CLAWERDIVE_TEST_FROM_DOTENV}"),
        )
        .expect("write config");
        let (config, loaded_env) =
            AppConfig::load_from_file_with_dotenv(&config_path).expect("config should load");
        assert_eq!(loaded_env.as_deref(), Some(env_path.as_path()));
        assert_eq!(
            config.realtime.providers["dashscope"]
                .workspace_id
                .as_ref()
                .map(SecretString::expose)
                .map(str::to_owned),
            std::env::var("PATH").ok()
        );
        assert_eq!(
            config.realtime.providers["dashscope"].api_key.expose(),
            "from-dotenv"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_lookup_fallback_priority_is_env_over_dotenv_over_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "clawerdive-secret-lookup-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("config.toml");
        let env_path = dir.join(".env");

        // Unique variable names so parallel tests cannot interfere.
        const ENV_ONLY: &str = "CLAWERDIVE_P3B_SECRET_ENV_ONLY";
        const FALLBACK_ONLY: &str = "CLAWERDIVE_P3B_SECRET_FALLBACK_ONLY";
        const DOTENV_WINS: &str = "CLAWERDIVE_P3B_SECRET_DOTENV_WINS";
        const ENV_WINS: &str = "CLAWERDIVE_P3B_SECRET_ENV_WINS";
        for name in [ENV_ONLY, FALLBACK_ONLY, DOTENV_WINS, ENV_WINS] {
            std::env::remove_var(name);
        }

        std::fs::write(
            &env_path,
            format!("{DOTENV_WINS}=from-dotenv\n{ENV_WINS}=from-dotenv\n"),
        )
        .expect("write .env");
        let base = sample_config().replace("sk-123", "${SECRET_TOKEN}");
        std::fs::write(&config_path, &base).expect("write config");

        let fallback = |name: &str| match name {
            "SECRET_TOKEN" => Some("from-fallback".to_owned()),
            _ => None,
        };

        // 1. No process env and no .env entry for SECRET_TOKEN -> fallback wins.
        let (config, loaded_env) =
            AppConfig::load_from_file_with_secret_lookup(&config_path, None, fallback)
                .expect("fallback lookup should satisfy the placeholder");
        assert_eq!(loaded_env.as_deref(), Some(env_path.as_path()));
        assert_eq!(
            config.realtime.providers["dashscope"].api_key.expose(),
            "from-fallback"
        );

        // 2. .env entry present -> .env wins over the fallback.
        std::fs::write(
            &config_path,
            base.replace("${SECRET_TOKEN}", &format!("${{{DOTENV_WINS}}}")),
        )
        .expect("write config with dotenv var");
        let (config, _) =
            AppConfig::load_from_file_with_secret_lookup(&config_path, None, |name| match name {
                DOTENV_WINS => Some("from-fallback".to_owned()),
                _ => None,
            })
            .expect("dotenv should win over fallback");
        assert_eq!(
            config.realtime.providers["dashscope"].api_key.expose(),
            "from-dotenv"
        );

        // 3. Process env present -> process env wins over both .env and fallback.
        std::env::set_var(ENV_WINS, "from-process-env");
        std::fs::write(
            &config_path,
            base.replace("${SECRET_TOKEN}", &format!("${{{ENV_WINS}}}")),
        )
        .expect("write config with process env var");
        let (config, _) =
            AppConfig::load_from_file_with_secret_lookup(&config_path, None, |name| match name {
                ENV_WINS => Some("from-fallback".to_owned()),
                _ => None,
            })
            .expect("process env should win over dotenv and fallback");
        assert_eq!(
            config.realtime.providers["dashscope"].api_key.expose(),
            "from-process-env"
        );

        // 4. Process env alone satisfies the placeholder without any fallback.
        std::fs::write(
            &config_path,
            base.replace("${SECRET_TOKEN}", &format!("${{{ENV_ONLY}}}")),
        )
        .expect("write config with env-only var");
        let error = AppConfig::load_from_file_with_secret_lookup(&config_path, None, |_| None)
            .expect_err("missing var must still fail without any lookup source");
        match error {
            CoreError::MissingEnvVar(name) => assert_eq!(name, ENV_ONLY),
            other => panic!("unexpected error: {other}"),
        }
        std::env::set_var(ENV_ONLY, "from-env-only");
        let (config, _) =
            AppConfig::load_from_file_with_secret_lookup(&config_path, None, |_| None)
                .expect("process env resolves alone");
        assert_eq!(
            config.realtime.providers["dashscope"].api_key.expose(),
            "from-env-only"
        );

        for name in [ENV_ONLY, FALLBACK_ONLY, DOTENV_WINS, ENV_WINS] {
            std::env::remove_var(name);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_override_is_applied_before_strict_placeholder_resolution() {
        let input = sample_config().replacen(
            "[grounding]",
            "[realtime.providers.dashscope_vlm]\nkind = \"openai_compat_vlm\"\napi_key = \"${KEY}\"\nendpoint = \"https://example.invalid/v1\"\nmodel = \"vlm\"\n\n[grounding]",
            1,
        );
        let input = input
            .replace("ws-123", "${MISSING_WS}")
            .replace("sk-123", "${KEY}");
        let config =
            AppConfig::from_toml_str_with_env_and_provider(&input, Some("dashscope_vlm"), |name| {
                match name {
                    "KEY" => Some("sk-test".to_owned()),
                    _ => None,
                }
            })
            .expect("override provider must avoid missing workspace error");
        assert_eq!(config.realtime.active_provider, "dashscope_vlm");
        assert_eq!(
            config.realtime.providers["dashscope_vlm"]
                .workspace_id
                .as_ref()
                .map(SecretString::expose),
            None
        );
    }
    #[test]
    fn logging_config_defaults_backcompat_and_validation() {
        let config = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("old config without [logging] must stay compatible");
        assert_eq!(config.logging.dir, "./logs");
        assert_eq!(config.logging.console_level, "warn");
        assert_eq!(config.logging.file_level, "info");
        assert_eq!(config.logging.retention_days, 7);
        assert!(config.logging.enable_metrics_jsonl);
        assert!(!config.logging.include_sensitive_content);
        assert!(!config.logging.trace_wire);
        let secrets = config.collect_secret_values();
        assert!(secrets.iter().any(|value| value == "sk-123"));
        assert!(secrets.iter().any(|value| value == "ws-123"));
        assert!(secrets.iter().any(|value| value == "sk-456"));

        let with_logging = format!(
            "{}\n[logging]\ndir = \"./custom-logs\"\nconsole_level = \"info\"\nfile_level = \"debug\"\nretention_days = 3\nenable_metrics_jsonl = false\ninclude_sensitive_content = true\ntrace_wire = true\n",
            sample_config()
        );
        let parsed = AppConfig::from_toml_str_with_env(&with_logging, |_| None)
            .expect("custom logging config");
        assert_eq!(parsed.logging.dir, "./custom-logs");
        assert_eq!(parsed.logging.retention_days, 3);
        assert!(parsed.logging.include_sensitive_content);
        assert!(parsed.logging.trace_wire);

        let mut bad = config.clone();
        bad.logging.retention_days = 0;
        assert!(matches!(
            bad.validate(),
            Err(CoreError::ConfigValidation(_))
        ));
        bad = config.clone();
        bad.logging.dir = "   ".to_owned();
        assert!(matches!(
            bad.validate(),
            Err(CoreError::ConfigValidation(_))
        ));
        bad = config.clone();
        bad.logging.file_level = "[[[".to_owned();
        assert!(matches!(
            bad.validate(),
            Err(CoreError::ConfigValidation(_))
        ));
    }
    #[test]
    fn validates_thinking_mode_configuration() {
        let input = sample_config().replace(
            "voice = \"Cherry\"",
            "voice = \"Cherry\"\nthinking = \"disabled\"",
        );
        let config = AppConfig::from_toml_str_with_env(&input, |_| None)
            .expect("thinking disabled must parse");
        assert_eq!(
            config.realtime.providers["dashscope"].thinking.as_deref(),
            Some("disabled")
        );
        let enabled = input.replace("thinking = \"disabled\"", "thinking = \"enabled\"");
        let config = AppConfig::from_toml_str_with_env(&enabled, |_| None)
            .expect("thinking enabled must parse");
        assert_eq!(
            config.realtime.providers["dashscope"].thinking.as_deref(),
            Some("enabled")
        );
        let legacy = AppConfig::from_toml_str_with_env(sample_config(), |_| None)
            .expect("old config without thinking must parse");
        assert_eq!(legacy.realtime.providers["dashscope"].thinking, None);
        let invalid = input.replace("thinking = \"disabled\"", "thinking = \"auto\"");
        let error = AppConfig::from_toml_str_with_env(&invalid, |_| None)
            .expect_err("invalid thinking must be rejected");
        assert!(matches!(error, CoreError::ConfigValidation(_)));
    }
    #[test]
    fn grounding_override_applies_before_strict_env_resolution() {
        let input = r#"
[general]
mode = "drive"
hotkey_toggle = "Ctrl+Shift+Space"
language = "zh-CN"

[realtime]
active_provider = "p"
[realtime.providers.p]
kind = "k"
api_key = "literal"
endpoint = "wss://example.invalid"
model = "m"

[grounding]
active_provider = "g1"
[grounding.providers.g1]
kind = "openai_compat_grounding"
base_url = "https://example.invalid/v1"
api_key = "${G1_KEY}"
model = "m"
coord_scale = 1000
[grounding.providers.g2]
kind = "openai_compat_grounding"
base_url = "https://example.invalid/v1"
api_key = "${G2_KEY}"
model = "m"
coord_scale = 1000

[capture]
idle_fps = 0.5
active_fps = 1.5
verify_delays_ms = []
stream_max_width = 1280
grounding_max_width = 1920
jpeg_quality = 70

[safety]
double_esc_abort = true
mouse_override_px = 15
confirm_high_risk = true
privacy_window_patterns = []
"#;
        // Without override g1 is strict and fails on missing G1_KEY.
        let error = AppConfig::from_toml_str_with_env_and_provider(input, None, |name| {
            (name == "G2_KEY").then(|| "secret-g2".to_owned())
        })
        .expect_err("missing active grounding key must fail");
        assert!(matches!(error, CoreError::MissingEnvVar(ref name) if name == "G1_KEY"));

        // Overriding grounding to g2 makes G2 strict and leaves g1 non-strict.
        let config =
            AppConfig::from_toml_str_with_env_and_providers(input, None, Some("g2"), |name| {
                (name == "G2_KEY").then(|| "secret-g2".to_owned())
            })
            .expect("g2 override should resolve strict key");
        assert_eq!(config.grounding.active_provider, "g2");
        assert_eq!(
            config.grounding.providers["g2"].api_key.expose(),
            "secret-g2"
        );
        assert_eq!(
            config.grounding.providers["g1"].api_key.expose(),
            "${G1_KEY}"
        );

        // Overriding to g1 requires G1_KEY even if G2_KEY exists.
        let error =
            AppConfig::from_toml_str_with_env_and_providers(input, None, Some("g1"), |name| {
                (name == "G2_KEY").then(|| "secret-g2".to_owned())
            })
            .expect_err("g1 override must require G1_KEY");
        assert!(matches!(error, CoreError::MissingEnvVar(ref name) if name == "G1_KEY"));
    }

    #[test]
    fn load_from_file_with_providers_applies_both_overrides_before_strict_env() {
        let path = std::env::temp_dir().join(format!(
            "clawerdive-config-override-test-{}.toml",
            std::process::id()
        ));
        let input = sample_config()
            .replace(
                "[realtime]
active_provider = \"dashscope\"",
                "[realtime]
active_provider = \"dashscope\"\n[realtime.providers.alt]\nkind = \"openai_compat_vlm\"\napi_key = \"${ALT_KEY}\"\nendpoint = \"https://example.invalid\"\nmodel = \"alt-model\"",
            )
            .replace(
                "[grounding]\nactive_provider = \"dashscope_gui\"",
                "[grounding]\nactive_provider = \"dashscope_gui\"\n[grounding.providers.alt_gui]\nkind = \"openai_compat_grounding\"\nbase_url = \"https://example.invalid/v1\"\napi_key = \"${ALT_GUI_KEY}\"\nmodel = \"alt-gui\"\ncoord_scale = 1000",
            );
        std::fs::write(&path, input).expect("write temp config");
        let (config, _dotenv) = AppConfig::load_from_file_with_providers_and_secret_lookup(
            &path,
            Some("alt"),
            Some("alt_gui"),
            |name| match name {
                "ALT_KEY" => Some("alt-secret".to_owned()),
                "ALT_GUI_KEY" => Some("alt-gui-secret".to_owned()),
                _ => None,
            },
        )
        .expect("override config parses");
        assert_eq!(config.realtime.active_provider, "alt");
        assert_eq!(config.grounding.active_provider, "alt_gui");
        assert_eq!(
            config.realtime.providers["alt"].api_key.expose(),
            "alt-secret"
        );
        assert_eq!(
            config.grounding.providers["alt_gui"].api_key.expose(),
            "alt-gui-secret"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn inspect_ui_metadata_tolerates_missing_env_placeholders() {
        let input = r#"
[general]
mode = "ask"
hotkey_toggle = "Ctrl+Alt+K"
language = "zh-CN"

[realtime]
active_provider = "zeta"
[realtime.providers.zeta]
kind = "openai_compat_vlm"
api_key = "${MISSING_KEY}"
endpoint = "https://example.invalid"
model = "z-model"
[realtime.providers.alpha]
kind = "qwen_omni_realtime"
api_key = "${MISSING_KEY_2}"
endpoint = "wss://example.invalid"
model = "a-model"

[grounding]
active_provider = "gui_b"
[grounding.providers.gui_b]
kind = "openai_compat_grounding"
base_url = "https://example.invalid"
api_key = "${MISSING_GUI_KEY}"
model = "g-model"
coord_scale = 1000
[grounding.providers.gui_a]
kind = "openai_compat_grounding"
base_url = "https://example.invalid"
api_key = "${MISSING_GUI_KEY_2}"
model = "g-model"
coord_scale = 1000

[capture]
idle_fps = 0.5
active_fps = 1.5
verify_delays_ms = []
stream_max_width = 1280
grounding_max_width = 1920
jpeg_quality = 70

[safety]
double_esc_abort = true
mouse_override_px = 15
confirm_high_risk = false
privacy_window_patterns = []
"#;
        let path = std::env::temp_dir().join(format!(
            "clawerdive-ui-metadata-test-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, input).expect("write temp metadata config");
        let metadata =
            AppConfig::inspect_ui_metadata_from_file(&path).expect("metadata inspection succeeds");
        assert_eq!(metadata.mode, ExecutionMode::Ask);
        assert_eq!(metadata.hotkey_toggle, "Ctrl+Alt+K");
        assert_eq!(metadata.active_realtime, "zeta");
        assert_eq!(
            metadata.available_realtime,
            vec!["alpha".to_owned(), "zeta".to_owned()]
        );
        assert_eq!(metadata.active_grounding, "gui_b");
        assert_eq!(
            metadata.available_grounding,
            vec!["gui_a".to_owned(), "gui_b".to_owned()]
        );
        assert!(!metadata.confirm_high_risk);
        let _ = std::fs::remove_file(&path);
    }
}
