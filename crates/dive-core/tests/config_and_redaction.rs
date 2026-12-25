use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use dive_core::config::{AppConfig, ExecutionMode, VadMode};
use dive_core::error::CoreError;
use dive_core::secret::SecretString;

const FAKE_API_KEY: &str = "sk-unit-test-fake-key-do-not-use";
const FAKE_WORKSPACE_ID: &str = "ws-unit-test-fake-workspace";

fn example_config_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml")
}

fn load_example_with_fake_env() -> AppConfig {
    let raw =
        std::fs::read_to_string(example_config_path()).expect("config.example.toml is readable");
    AppConfig::from_toml_str_with_env(&raw, |name| match name {
        "DASHSCOPE_API_KEY" => Some(FAKE_API_KEY.to_owned()),
        "DASHSCOPE_WORKSPACE_ID" => Some(FAKE_WORKSPACE_ID.to_owned()),
        _ => None,
    })
    .expect("config.example.toml should parse with the fake environment")
}

#[test]
fn parses_repo_example_config_with_env_substitution() {
    let config = load_example_with_fake_env();

    assert_eq!(config.general.mode, ExecutionMode::Drive);
    assert_eq!(config.general.hotkey_toggle, "Ctrl+Shift+Space");
    assert_eq!(config.general.language, "zh-CN");

    assert_eq!(config.realtime.active_provider, "dashscope");
    let realtime = &config.realtime.providers["dashscope"];
    assert_eq!(realtime.kind, "qwen_omni_realtime");
    assert_eq!(
        realtime.workspace_id.as_ref().map(SecretString::expose),
        Some(FAKE_WORKSPACE_ID)
    );
    assert_eq!(realtime.api_key.expose(), FAKE_API_KEY);
    assert_eq!(
        realtime.endpoint,
        "wss://{workspace_id}.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime"
    );
    assert_eq!(realtime.model, "qwen3.8-omni-flash-realtime");
    assert_eq!(realtime.vad_mode, Some(VadMode::SemanticVad));
    assert_eq!(realtime.voice.as_deref(), Some("Cherry"));

    assert_eq!(config.grounding.active_provider, "dashscope_gui");
    let grounding = &config.grounding.providers["dashscope_gui"];
    assert_eq!(grounding.kind, "openai_compat_grounding");
    assert_eq!(
        grounding.base_url,
        "https://dashscope.aliyuncs.com/compatible-mode/v1"
    );
    assert_eq!(grounding.api_key.expose(), FAKE_API_KEY);
    assert_eq!(grounding.model, "gui-plus");
    assert_eq!(grounding.coord_scale, 1000);

    assert!((config.capture.idle_fps - 0.5).abs() < f64::EPSILON);
    assert!((config.capture.active_fps - 1.5).abs() < f64::EPSILON);
    assert_eq!(config.capture.verify_delays_ms, vec![250, 700, 1400]);
    assert_eq!(config.capture.stream_max_width, 1280);
    assert_eq!(config.capture.grounding_max_width, 1920);
    assert_eq!(config.capture.jpeg_quality, 70);

    assert!(config.safety.double_esc_abort);
    assert_eq!(config.safety.mouse_override_px, 15);
    assert!(config.safety.confirm_high_risk);
    assert_eq!(
        config.safety.privacy_window_patterns,
        vec!["(?i)1password", "(?i)bitwarden", "(?i)keepass"]
    );
}

#[test]
fn missing_env_var_returns_explicit_error_without_leaking_other_secrets() {
    let raw =
        std::fs::read_to_string(example_config_path()).expect("config.example.toml is readable");

    let missing_workspace = AppConfig::from_toml_str_with_env(&raw, |name| match name {
        "DASHSCOPE_API_KEY" => Some(FAKE_API_KEY.to_owned()),
        _ => None,
    })
    .expect_err("missing workspace id must fail");
    match &missing_workspace {
        CoreError::MissingEnvVar(name) => assert_eq!(name, "DASHSCOPE_WORKSPACE_ID"),
        other => panic!("unexpected error: {other}"),
    }
    assert!(!missing_workspace.to_string().contains(FAKE_API_KEY));

    let missing_key = AppConfig::from_toml_str_with_env(&raw, |name| match name {
        "DASHSCOPE_WORKSPACE_ID" => Some(FAKE_WORKSPACE_ID.to_owned()),
        _ => None,
    })
    .expect_err("missing api key must fail");
    match &missing_key {
        CoreError::MissingEnvVar(name) => assert_eq!(name, "DASHSCOPE_API_KEY"),
        other => panic!("unexpected error: {other}"),
    }
    assert!(!missing_key.to_string().contains(FAKE_WORKSPACE_ID));
}

#[test]
fn debug_and_display_never_expose_secret_values() {
    let config = load_example_with_fake_env();
    let debug_output = format!("{config:?}");

    assert!(!debug_output.contains(FAKE_API_KEY));
    assert!(!debug_output.contains(FAKE_WORKSPACE_ID));
    assert!(debug_output.contains("[REDACTED]"));

    let secret = SecretString::new(FAKE_API_KEY);
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    assert_eq!(format!("{secret}"), "[REDACTED]");
}

#[derive(Clone, Default)]
struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("capture buffer lock is not poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn tracing_output_never_contains_secret_values() {
    let config = load_example_with_fake_env();
    let writer = CaptureWriter::default();

    let subscriber = tracing_subscriber::fmt()
        .with_writer(writer.clone())
        .with_ansi(false)
        .without_time()
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(
            config = ?config,
            api_key = %config.realtime.providers["dashscope"].api_key,
            workspace_id = ?config.realtime.providers["dashscope"].workspace_id,
            "loaded configuration"
        );
    });

    let bytes = writer
        .0
        .lock()
        .expect("capture buffer lock is not poisoned")
        .clone();
    let output = String::from_utf8(bytes).expect("tracing output is UTF-8");

    assert!(output.contains("loaded configuration"));
    assert!(output.contains("[REDACTED]"));
    assert!(!output.contains(FAKE_API_KEY));
    assert!(!output.contains(FAKE_WORKSPACE_ID));
}

#[test]
fn session_header_and_grounding_thinking_load_validate_and_debug_cleanly() {
    let input = r#"
[general]
mode = "drive"
hotkey_toggle = "Ctrl+Shift+Space"
language = "zh-CN"

[realtime]
active_provider = "opencode"

[realtime.providers.opencode]
kind = "openai_compat_vlm"
api_key = "sk-opencode-session-test"
endpoint = "https://example.invalid/openai/v1"
model = "deepseek-test"
session_header = "x-opencode-session"

[grounding]
active_provider = "opencode_gui"

[grounding.providers.opencode_gui]
kind = "openai_compat_grounding"
base_url = "https://example.invalid/openai/v1"
api_key = "sk-opencode-session-test"
model = "gui-test"
coord_scale = 1000
thinking = "disabled"
session_header = "x-opencode-session"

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
"#;
    let config = AppConfig::from_toml_str_with_env(input, |_| None)
        .expect("config with session headers should parse");
    config
        .validate()
        .expect("config with session headers is valid");
    assert_eq!(
        config.realtime.providers["opencode"]
            .session_header
            .as_deref(),
        Some("x-opencode-session")
    );
    assert_eq!(
        config.grounding.providers["opencode_gui"]
            .thinking
            .as_deref(),
        Some("disabled")
    );
    assert_eq!(
        config.grounding.providers["opencode_gui"]
            .session_header
            .as_deref(),
        Some("x-opencode-session")
    );
    let debug_output = format!("{config:?}");
    assert!(debug_output.contains("x-opencode-session"));
    assert!(debug_output.contains("disabled"));
    assert!(!debug_output.contains("sk-opencode-session-test"));
}
