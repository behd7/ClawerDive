mod bench;
mod check_windows;
mod cli;
mod runtime;

use anyhow::{anyhow, bail, Context, Result};

use dive_core::config::AppConfig;
use dive_core::logging::init_tracing;

const HELP: &str = "\
ClawerDive - realtime multimodal desktop assistant (Phase 1 MVP)

USAGE:
    clawerdive --check-config [path]
    clawerdive --check-windows
    clawerdive --run-cli [--config <path>] [--provider <name>] [--text-only] [--dry-run] [--no-capture] [--trace-wire]
    clawerdive --bench-capture [frames] [--max-width <u32>] [--quality <u8>]
    clawerdive --help

OPTIONS:
    --check-config [path]    Load, validate and summarize a configuration file
                             (auto-discovers config.local.toml, %APPDATA%\\ClawerDive\\config.toml, config.example.toml)
    --check-windows          Read-only Windows diagnostics (DPI, UIPI, UIA, kill switch)
    --run-cli                Interactive realtime CLI session (Windows; requires real API key)
    --config <path>          Configuration file for --run-cli (optional; auto-discovered if omitted)
    --provider <name>        Override realtime.active_provider for --run-cli
    --text-only              Request text-only realtime modalities for --run-cli
    --dry-run                Do not execute write tools in --run-cli
    --no-capture             Disable screen capture streaming in --run-cli
    --trace-wire             Enable sanitized wire JSONL capture for --run-cli
    --bench-capture [frames] Windows capture + resize + JPEG benchmark (default frames: 30)
    --max-width <u32>        Maximum benchmark output width (default: 1280)
    --quality <u8>           Benchmark JPEG quality, 1..=100 (default: 70)
    --help                   Print this help message
";

fn main() -> Result<()> {
    ensure_workspace_linkage();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        print!("{HELP}");
        return Ok(());
    };

    match command {
        "--help" | "-h" => {
            print!("{HELP}");
            Ok(())
        }
        "--check-config" => {
            if args.len() > 2 {
                bail!("--check-config accepts at most one configuration file path\n\n{HELP}");
            }
            check_config(args.get(1).map(String::as_str))
        }
        "--check-windows" => {
            if args.len() != 1 {
                bail!("--check-windows does not accept arguments\n\n{HELP}");
            }
            check_windows::run()
        }
        "--bench-capture" => {
            let (frames, max_width, quality) = parse_bench_args(&args[1..])?;
            bench::run_capture_bench(frames, max_width, quality)
        }
        "--run-cli" => {
            let options = parse_run_cli_args(&args[1..])?;
            cli::run(options)
        }
        other => bail!("unknown argument `{other}`\n\n{HELP}"),
    }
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
