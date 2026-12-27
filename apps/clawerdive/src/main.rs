mod bench;
mod check_windows;
mod cli;
mod runtime;
mod ui;

use crate::ui::runtime_host::RunUiOptions;

use anyhow::{anyhow, bail, Context, Result};

use dive_core::config::AppConfig;
use dive_core::logging::init_tracing;

const HELP: &str = "\
ClawerDive - realtime multimodal desktop assistant (Phase 1 MVP)

USAGE:
    clawerdive [--run-ui] [--config <path>] [--provider <name>] [--dry-run] [--no-capture] [--trace-wire]
    clawerdive --check-config [path]
    clawerdive --check-windows
    clawerdive --run-cli [--config <path>] [--provider <name>] [--text-only] [--dry-run] [--no-capture] [--trace-wire]
    clawerdive --bench-capture [frames] [--max-width <u32>] [--quality <u8>]
    clawerdive --ui-preview
    clawerdive --test-overlay
    clawerdive --help

OPTIONS:
    --run-ui                 Launch the desktop UI with the live runtime (also the default when no arguments are given)
    --config <path>          Configuration file for --run-cli / --run-ui (optional; auto-discovered if omitted)
    --provider <name>        Override realtime.active_provider for --run-cli / --run-ui
    --dry-run                Do not execute write tools in --run-cli / --run-ui
    --no-capture             Disable screen capture streaming in --run-cli / --run-ui
    --trace-wire             Enable sanitized wire JSONL capture for --run-cli / --run-ui
    --check-config [path]    Load, validate and summarize a configuration file
                             (auto-discovers config.local.toml, %APPDATA%\\ClawerDive\\config.toml, config.example.toml)
    --check-windows          Read-only Windows diagnostics (DPI, UIPI, UIA, kill switch)
    --run-cli                Interactive realtime CLI session (Windows; requires real API key)
    --text-only              Request text-only realtime modalities for --run-cli
    --bench-capture [frames] Windows capture + resize + JPEG benchmark (default frames: 30)
    --max-width <u32>        Maximum benchmark output width (default: 1280)
    --quality <u8>           Benchmark JPEG quality, 1..=100 (default: 70)
    --ui-preview             Launch offline desktop UI preview (tray, global hotkey, capsule, settings; zero API calls)
    --test-overlay           Run a ~2.2s offline visual self-test of the virtual cursor, comet trail, double-ring ripple and highlight (zero API/keyboard/mouse injection)
    --help                   Print this help message
";

#[derive(Debug)]
enum Command {
    Help,
    RunUi(RunUiOptions),
    CheckConfig(Option<String>),
    CheckWindows,
    RunCli(cli::RunCliOptions),
    BenchCapture {
        frames: usize,
        max_width: u32,
        quality: u8,
    },
    UiPreview,
    TestOverlay,
}

fn parse_command(args: &[String]) -> Result<Command> {
    let Some(command) = args.first().map(String::as_str) else {
        return Ok(Command::RunUi(RunUiOptions::default()));
    };
    match command {
        "--help" | "-h" => Ok(Command::Help),
        "--run-ui" => {
            let options = parse_run_ui_args(&args[1..])?;
            Ok(Command::RunUi(options))
        }
        "--check-config" => {
            if args.len() > 2 {
                bail!("--check-config accepts at most one configuration file path\n\n{HELP}");
            }
            Ok(Command::CheckConfig(args.get(1).cloned()))
        }
        "--check-windows" => {
            if args.len() != 1 {
                bail!("--check-windows does not accept arguments\n\n{HELP}");
            }
            Ok(Command::CheckWindows)
        }
        "--bench-capture" => {
            let (frames, max_width, quality) = parse_bench_args(&args[1..])?;
            Ok(Command::BenchCapture {
                frames,
                max_width,
                quality,
            })
        }
        "--run-cli" => {
            let options = parse_run_cli_args(&args[1..])?;
            Ok(Command::RunCli(options))
        }
        "--ui-preview" => {
            if args.len() != 1 {
                bail!("--ui-preview does not accept arguments\n\n{HELP}");
            }
            Ok(Command::UiPreview)
        }
        "--test-overlay" => {
            if args.len() != 1 {
                bail!("--test-overlay does not accept arguments\n\n{HELP}");
            }
            Ok(Command::TestOverlay)
        }
        other => bail!("unknown argument `{other}`\n\n{HELP}"),
    }
}

fn run_command(command: Command) -> Result<()> {
    match command {
        Command::Help => {
            print!("{HELP}");
            Ok(())
        }
        Command::RunUi(options) => ui::run_live_ui(options),
        Command::CheckConfig(path) => check_config(path.as_deref()),
        Command::CheckWindows => check_windows::run(),
        Command::RunCli(options) => cli::run(options),
        Command::BenchCapture {
            frames,
            max_width,
            quality,
        } => bench::run_capture_bench(frames, max_width, quality),
        Command::UiPreview => ui::run_preview_ui(),
        Command::TestOverlay => run_test_overlay(),
    }
}

fn main() -> Result<()> {
    ensure_workspace_linkage();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = parse_command(&args)?;
    run_command(command)
}

fn parse_bench_args(args: &[String]) -> Result<(usize, u32, u8)> {
    let mut frames: usize = 30;
    let mut max_width: u32 = 1280;
    let mut quality: u8 = 70;
    let mut index = 0;

    if let Some(first) = args.first() {
        if !first.starts_with("--") {
            frames = first
                .parse::<usize>()
                .with_context(|| format!("invalid frame count `{first}`"))?;
            index = 1;
        }
    }

    while index < args.len() {
        let flag = args[index].as_str();
        match flag {
            "--max-width" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| anyhow!("--max-width requires a value"))?;
                max_width = value
                    .parse::<u32>()
                    .with_context(|| format!("invalid --max-width value `{value}`"))?;
                index += 2;
            }
            "--quality" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| anyhow!("--quality requires a value"))?;
                quality = value
                    .parse::<u8>()
                    .with_context(|| format!("invalid --quality value `{value}`"))?;
                index += 2;
            }
            other => bail!("unknown argument `{other}`\n\n{HELP}"),
        }
    }

    if frames == 0 {
        bail!("--bench-capture frame count must be greater than 0");
    }
    if max_width == 0 {
        bail!("--max-width must be greater than 0");
    }
    if !(1..=100).contains(&quality) {
        bail!("--quality must be within 1..=100");
    }

    Ok((frames, max_width, quality))
}

fn parse_run_ui_args(args: &[String]) -> Result<RunUiOptions> {
    let mut options = RunUiOptions::default();
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| anyhow!("--config requires a path"))?;
                options.config_path = Some(value.clone());
                index += 2;
            }
            "--provider" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| anyhow!("--provider requires a name"))?;
                options.provider = Some(value.clone());
                index += 2;
            }
            "--dry-run" => {
                options.dry_run = true;
                index += 1;
            }
            "--no-capture" => {
                options.no_capture = true;
                index += 1;
            }
            "--trace-wire" => {
                options.trace_wire = true;
                index += 1;
            }
            other => bail!("unknown --run-ui argument `{other}`\n\n{HELP}"),
        }
    }
    Ok(options)
}

fn parse_run_cli_args(args: &[String]) -> Result<cli::RunCliOptions> {
    let mut config_path: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut text_only = false;
    let mut dry_run = false;
    let mut no_capture = false;
    let mut trace_wire = false;
    let mut index = 0usize;

    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| anyhow!("--config requires a path"))?;
                config_path = Some(value.clone());
                index += 2;
            }
            "--provider" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| anyhow!("--provider requires a name"))?;
                provider = Some(value.clone());
                index += 2;
            }
            "--text-only" => {
                text_only = true;
                index += 1;
            }
            "--dry-run" => {
                dry_run = true;
                index += 1;
            }
            "--no-capture" => {
                no_capture = true;
                index += 1;
            }
            "--trace-wire" => {
                trace_wire = true;
                index += 1;
            }
            other => bail!("unknown --run-cli argument `{other}`\n\n{HELP}"),
        }
    }

    Ok(cli::RunCliOptions {
        config_path,
        provider,
        text_only,
        dry_run,
        no_capture,
        trace_wire,
    })
}

fn run_test_overlay() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        run_test_overlay_windows()
    }
    #[cfg(not(target_os = "windows"))]
    {
        bail!("--test-overlay is only supported on Windows (Unsupported)")
    }
}

#[cfg(target_os = "windows")]
fn run_test_overlay_windows() -> Result<()> {
    use std::thread;
    use std::time::Duration;

    use dive_windows::win32::dpi::{try_enable_per_monitor_v2_dpi, virtual_desktop_rect};
    use dive_windows::{MonitorRect, OverlayColor, OverlayCommand, PhysicalPoint, Win32Overlay};

    try_enable_per_monitor_v2_dpi()
        .map_err(|error| anyhow!("{error}"))
        .context("failed to enable Per-Monitor V2 DPI awareness")?;
    let desktop = virtual_desktop_rect()
        .map_err(|error| anyhow!("{error}"))
        .context("failed to read virtual desktop rect")?;
    let overlay = Win32Overlay::start()
        .map_err(|error| anyhow!("{error}"))
        .context("failed to start overlay window")?;
    println!(
        "overlay_capture_excluded = {}",
        overlay.is_capture_excluded()
    );
    println!(
        "virtual_desktop = {}x{} at ({}, {})",
        desktop.width, desktop.height, desktop.left, desktop.top
    );

    let demo = (|| -> Result<()> {
        let center_x = desktop.left + i32::try_from(desktop.width / 2).unwrap_or(0);
        let center_y = desktop.top + i32::try_from(desktop.height / 2).unwrap_or(0);
        let span_x = i32::try_from((desktop.width / 6).clamp(180, 360)).unwrap_or(240);
        let span_y = i32::try_from((desktop.height / 6).clamp(120, 220)).unwrap_or(160);
        let start = PhysicalPoint {
            x: center_x - span_x,
            y: center_y - span_y,
        };
        let mid = PhysicalPoint {
            x: center_x + span_x / 2,
            y: center_y + span_y / 2,
        };
        let end = PhysicalPoint {
            x: center_x + span_x,
            y: center_y - span_y / 3,
        };

        overlay
            .send(OverlayCommand::MoveCursor {
                from: Some(start),
                to: mid,
                duration_ms: 360,
                hold_ms: 1300,
            })
            .map_err(|error| anyhow!("failed to send first cursor glide: {error}"))?;
        thread::sleep(Duration::from_millis(360));
        overlay
            .send(OverlayCommand::ShowClickRipple {
                point: mid,
                duration_ms: 700,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
            })
            .map_err(|error| anyhow!("failed to send first ripple: {error}"))?;
        thread::sleep(Duration::from_millis(180));

        overlay
            .send(OverlayCommand::MoveCursor {
                from: Some(mid),
                to: end,
                duration_ms: 360,
                hold_ms: 1300,
            })
            .map_err(|error| anyhow!("failed to send second cursor glide: {error}"))?;
        thread::sleep(Duration::from_millis(360));
        overlay
            .send(OverlayCommand::ShowClickRipple {
                point: end,
                duration_ms: 700,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
            })
            .map_err(|error| anyhow!("failed to send second ripple: {error}"))?;
        overlay
            .send(OverlayCommand::ShowTargetHighlight {
                bounds: MonitorRect {
                    origin_x: end.x - 90,
                    origin_y: end.y - 60,
                    width: 180,
                    height: 120,
                },
                is_high_risk: false,
                duration_ms: 1300,
            })
            .map_err(|error| anyhow!("failed to send target highlight: {error}"))?;
        // Total demo runtime: 360 + 180 + 360 + 1300 = ~2.2s.
        thread::sleep(Duration::from_millis(1300));
        Ok(())
    })();

    // Always clear and shut down cleanly, even if a demo send failed.
    let _ = overlay.send(OverlayCommand::Clear);
    overlay.shutdown();
    demo?;
    println!("test_overlay_completed = true");
    Ok(())
}

fn check_config(path: Option<&str>) -> Result<()> {
    init_tracing("info").context("failed to initialize tracing")?;
    let path = match path {
        Some(path) => std::path::PathBuf::from(path),
        None => AppConfig::discover_config_path().ok_or_else(|| {
            anyhow!(
                "no configuration file found (looked for ./config.local.toml, %APPDATA%\\ClawerDive\\config.toml, ./config.example.toml)"
            )
        })?,
    };
    let (config, dotenv) = AppConfig::load_from_file_with_dotenv(&path)
        .with_context(|| format!("failed to load config `{}`", path.display()))?;

    tracing::info!(
        mode = config.general.mode.as_str(),
        realtime_provider = %config.realtime.active_provider,
        grounding_provider = %config.grounding.active_provider,
        config_path = %path.display(),
        dotenv_loaded = dotenv.is_some(),
        "configuration loaded and validated"
    );

    println!("configuration ok");
    println!("config_path = {}", path.display());
    println!(
        "dotenv = {}",
        if dotenv.is_some() { "loaded" } else { "none" }
    );
    println!("mode = {}", config.general.mode.as_str());
    println!(
        "realtime.active_provider = {}",
        config.realtime.active_provider
    );
    println!(
        "grounding.active_provider = {}",
        config.grounding.active_provider
    );
    Ok(())
}

/// Reference every workspace library crate so the binary links the whole
/// dependency tree and any circular dependency fails the build.
fn ensure_workspace_linkage() {
    let _ = std::any::type_name::<dive_core::CoreError>();
    let _ = std::any::type_name::<dive_providers::ProviderError>();
    let _ = std::any::type_name::<dive_capture::CaptureError>();
    let _ = std::any::type_name::<dive_windows::WindowsError>();
    let _ = std::any::type_name::<dive_mcp::McpError>();
    let _ = std::any::type_name::<dive_safety::SafetyError>();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn help_lists_ui_preview_and_existing_commands() {
        assert!(HELP.contains("--ui-preview"));
        assert!(HELP.contains("--run-cli"));
        assert!(HELP.contains("--check-config"));
        assert!(HELP.contains("--check-windows"));
        assert!(HELP.contains("--bench-capture"));
        assert!(HELP.contains("--test-overlay"));
        assert!(matches!(
            parse_command(&args(&[])).expect("no args"),
            Command::RunUi(_)
        ));
        assert!(matches!(
            parse_command(&args(&["--help"])).expect("help"),
            Command::Help
        ));
        assert!(matches!(
            parse_command(&args(&["-h"])).expect("-h"),
            Command::Help
        ));
    }

    #[test]
    fn test_overlay_argument_parses_and_rejects_extras() {
        assert!(matches!(
            parse_command(&args(&["--test-overlay"])).expect("test overlay"),
            Command::TestOverlay
        ));
        let error = parse_command(&args(&["--test-overlay", "extra"]))
            .expect_err("extras must be rejected");
        assert!(error.to_string().contains("does not accept arguments"));
    }

    #[test]
    fn ui_preview_argument_parses_and_rejects_extras() {
        assert!(matches!(
            parse_command(&args(&["--ui-preview"])).expect("preview"),
            Command::UiPreview
        ));
        let error =
            parse_command(&args(&["--ui-preview", "extra"])).expect_err("extras must be rejected");
        assert!(error.to_string().contains("does not accept arguments"));
    }

    #[test]
    fn run_cli_flags_parse_without_regression() {
        let parsed = parse_command(&args(&[
            "--run-cli",
            "--config",
            "custom.toml",
            "--provider",
            "deepseek",
            "--text-only",
            "--dry-run",
            "--no-capture",
            "--trace-wire",
        ]))
        .expect("run-cli args");
        match parsed {
            Command::RunCli(options) => {
                assert_eq!(options.config_path.as_deref(), Some("custom.toml"));
                assert_eq!(options.provider.as_deref(), Some("deepseek"));
                assert!(options.text_only);
                assert!(options.dry_run);
                assert!(options.no_capture);
                assert!(options.trace_wire);
            }
            other => panic!("expected RunCli, got {other:?}"),
        }
        assert!(parse_command(&args(&["--run-cli", "--bogus"])).is_err());
    }

    #[test]
    fn check_config_and_other_flags_parse_without_regression() {
        assert!(matches!(
            parse_command(&args(&["--check-config"])).expect("check config"),
            Command::CheckConfig(None)
        ));
        match parse_command(&args(&["--check-config", "config.example.toml"]))
            .expect("check config path")
        {
            Command::CheckConfig(Some(path)) => assert_eq!(path, "config.example.toml"),
            other => panic!("expected CheckConfig, got {other:?}"),
        }
        assert!(parse_command(&args(&["--check-config", "a", "b"])).is_err());
        assert!(matches!(
            parse_command(&args(&["--check-windows"])).expect("check windows"),
            Command::CheckWindows
        ));
        match parse_command(&args(&["--bench-capture", "12", "--max-width", "800"]))
            .expect("bench args")
        {
            Command::BenchCapture {
                frames,
                max_width,
                quality,
            } => {
                assert_eq!(frames, 12);
                assert_eq!(max_width, 800);
                assert_eq!(quality, 70);
            }
            other => panic!("expected BenchCapture, got {other:?}"),
        }
        assert!(parse_command(&args(&["--unknown"])).is_err());
    }
    #[test]
    fn default_no_args_launches_live_ui() {
        match parse_command(&args(&[])).expect("no args") {
            Command::RunUi(options) => {
                assert!(options.config_path.is_none());
                assert!(options.provider.is_none());
                assert!(!options.dry_run);
                assert!(!options.no_capture);
                assert!(!options.trace_wire);
            }
            other => panic!("expected RunUi, got {other:?}"),
        }
    }

    #[test]
    fn run_ui_flags_parse_and_reject_invalid_arguments() {
        let parsed = parse_command(&args(&[
            "--run-ui",
            "--config",
            "custom.toml",
            "--provider",
            "deepseek",
            "--dry-run",
            "--no-capture",
            "--trace-wire",
        ]))
        .expect("run-ui args");
        match parsed {
            Command::RunUi(options) => {
                assert_eq!(options.config_path.as_deref(), Some("custom.toml"));
                assert_eq!(options.provider.as_deref(), Some("deepseek"));
                assert!(options.dry_run);
                assert!(options.no_capture);
                assert!(options.trace_wire);
            }
            other => panic!("expected RunUi, got {other:?}"),
        }
        assert!(parse_command(&args(&["--run-ui", "--bogus"])).is_err());
        assert!(parse_command(&args(&["--run-ui", "--config"])).is_err());
        assert!(parse_command(&args(&["--run-ui", "--provider"])).is_err());
    }

    #[test]
    fn help_documents_default_ui_and_run_ui() {
        assert!(HELP.contains("--run-ui"));
        assert!(HELP.contains("default when no arguments"));
        assert!(HELP.contains("--ui-preview"));
        assert!(matches!(
            parse_command(&args(&["--help"])).expect("help"),
            Command::Help
        ));
        assert!(matches!(
            parse_command(&args(&["-h"])).expect("-h"),
            Command::Help
        ));
    }
}
