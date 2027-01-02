//! Interactive CLI (`--run-cli`) for the Phase 1D end-to-end session engine.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use dive_core::config::{
    AppConfig, ExecutionMode, GroundingProviderConfig, RealtimeProviderConfig, VadMode,
};
use dive_core::events::RuntimeEvent;
use dive_core::logging::init_logging_with_counter;
use dive_core::metrics::MetricsRegistry;
use dive_core::secret::LogRedactor;
use dive_core::telemetry::TelemetryWriter;
use dive_mcp::{McpServerStatus, McpServersFile, McpToolRouter, DEFAULT_MAX_PINNED_TOOLS};
use dive_providers::grounding::GroundingProvider;
use dive_providers::realtime::{
    RealtimeModality, RealtimeProvider, RealtimeSessionConfig, WireTraceSink,
};
use dive_providers::{
    BoxFuture, DashScopeRealtimeProvider, OpenAiCompatGroundingProvider, OpenAiCompatVlmProvider,
};
use dive_safety::PrivacyFilter;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::runtime::{
    core_tool_definitions, ConfirmationHandler, EngineDependencies, EngineOptions, SessionEngine,
};

/// Options parsed from `--run-cli`.
#[derive(Debug, Clone)]
pub struct RunCliOptions {
    pub config_path: Option<String>,
    pub provider: Option<String>,
    pub text_only: bool,
    pub dry_run: bool,
    pub no_capture: bool,
    pub trace_wire: bool,
}

/// Result of loading the application configuration from disk.
pub struct LoadedAppConfig {
    pub path: PathBuf,
    pub dotenv_path: Option<PathBuf>,
    pub config: AppConfig,
}

/// Load the app configuration, resolving `${VAR}` placeholders from process
/// environment > `.env` > Windows DPAPI secret vault (as a quiet fallback).
///
/// The DPAPI vault is only consulted for variables neither the process
/// environment nor `.env` defines; a missing or unreadable vault quietly
/// falls back to `None`. Shared by the CLI and the Phase 3C desktop UI.
pub fn load_app_config_with_dpapi(
    config_path: Option<&str>,
    provider_override: Option<&str>,
) -> Result<LoadedAppConfig> {
    load_app_config_with_dpapi_overrides(config_path, provider_override, None)
}

/// Shared loader used by both `--run-cli` and the desktop UI runtime host.
/// Supports optional realtime/grounding provider overrides applied before
/// strict `${ENV}` resolution, with DPAPI vault as a quiet fallback.
pub(crate) fn load_app_config_with_dpapi_overrides(
    config_path: Option<&str>,
    realtime_provider_override: Option<&str>,
    grounding_provider_override: Option<&str>,
) -> Result<LoadedAppConfig> {
    let path = match config_path {
        Some(path) => PathBuf::from(path),
        None => AppConfig::discover_config_path().ok_or_else(|| {
            anyhow!(
                "no configuration file found (looked for ./config.local.toml, %APPDATA%\\ClawerDive\\config.toml, ./config.example.toml)"
            )
        })?,
    };
    #[cfg(target_os = "windows")]
    let fallback = crate::runtime::win_adapter::dpapi_secret_lookup();
    #[cfg(not(target_os = "windows"))]
    let fallback = |_: &str| -> Option<String> { None };
    let (config, dotenv_path) = AppConfig::load_from_file_with_providers_and_secret_lookup(
        &path,
        realtime_provider_override,
        grounding_provider_override,
        fallback,
    )
    .with_context(|| format!("failed to load config `{}`", path.display()))?;
    Ok(LoadedAppConfig {
        path,
        dotenv_path,
        config,
    })
}

/// Shared realtime provider builder for CLI and desktop UI host.
pub(crate) fn build_realtime_provider(
    provider_name: &str,
    provider_config: RealtimeProviderConfig,
    wire_sink: Option<WireTraceSink>,
) -> Result<Arc<dyn RealtimeProvider>> {
    let kind = provider_config.kind.clone();
    match kind.as_str() {
        "qwen_omni_realtime" => {
            let mut built =
                DashScopeRealtimeProvider::new(provider_name.to_owned(), provider_config);
            if let Some(sink) = wire_sink {
                built = built.with_wire_sink(sink);
            }
            Ok(Arc::new(built))
        }
        "openai_compat_vlm" => {
            let mut built = OpenAiCompatVlmProvider::new(provider_name.to_owned(), provider_config);
            if let Some(sink) = wire_sink {
                built = built.with_wire_sink(sink);
            }
            Ok(Arc::new(built))
        }
        other => bail!("unsupported realtime provider kind `{other}`"),
    }
}

/// Shared grounding provider builder for CLI and desktop UI host.
pub(crate) fn build_grounding_provider(
    grounding_name: &str,
    grounding_config: Option<GroundingProviderConfig>,
    wire_sink: Option<WireTraceSink>,
) -> Option<Arc<dyn GroundingProvider>> {
    match grounding_config {
        Some(grounding_config) if grounding_config.kind == "openai_compat_grounding" => {
            let mut built =
                OpenAiCompatGroundingProvider::new(grounding_name.to_owned(), grounding_config);
            if let Some(sink) = wire_sink {
                built = built.with_wire_sink(sink);
            }
            Some(Arc::new(built))
        }
        Some(grounding_config) => {
            tracing::warn!(
                kind = %grounding_config.kind,
                provider = %grounding_name,
                "unsupported grounding provider kind; L2 grounding disabled"
            );
            None
        }
        None => None,
    }
}

/// Optional MCP router plus status snapshot and legacy CLI summary line.
pub(crate) struct LoadedMcpRouter {
    pub router: Option<Arc<tokio::sync::Mutex<McpToolRouter>>>,
    pub summary: Option<String>,
    pub statuses: Vec<McpServerStatus>,
}

/// Shared optional MCP router loader for CLI and desktop UI host.
pub(crate) async fn load_optional_mcp_router() -> LoadedMcpRouter {
    match McpServersFile::discover_config_path() {
        Some(path) => match McpServersFile::load_from_file(&path) {
            Ok(file) => {
                let router = McpToolRouter::connect_all(&file, DEFAULT_MAX_PINNED_TOOLS).await;
                let statuses = router.statuses().to_vec();
                let connected = statuses.iter().filter(|status| status.connected).count();
                let total = statuses.len();
                let active = router.active_tools().len();
                let summary = Some(format!(
                    "  mcp_servers: {connected}/{total} (active_tools={active})"
                ));
                LoadedMcpRouter {
                    router: Some(Arc::new(tokio::sync::Mutex::new(router))),
                    summary,
                    statuses,
                }
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "failed to load MCP server config; MCP servers disabled"
                );
                LoadedMcpRouter {
                    router: None,
                    summary: None,
                    statuses: Vec::new(),
                }
            }
        },
        None => LoadedMcpRouter {
            router: None,
            summary: None,
            statuses: Vec::new(),
        },
    }
}

pub(crate) fn build_system_prompt(confirm_high_risk: bool) -> String {
    let mut prompt = String::from(
        "\
你是 ClawerDive，一个运行在 Windows 桌面上的实时多模态助手。你可以看到当前屏幕画面，并可使用 17 个桌面工具：desktop_click、desktop_type、desktop_hotkey、desktop_scroll、desktop_batch、desktop_inspect_ui、desktop_zoom_region、desktop_read_screen_text、desktop_find_and_act、task_update_plan、desktop_focus_window、system_open_app、system_clipboard、system_shell、discover_mcp_tools、ppt_inspect_slide、ppt_edit_slide。\
工作原则：\
1. 截图消息会附带当前图片的真实像素尺寸（如 1280x800）；使用 desktop_click/desktop_scroll 坐标时直接填写截图上的像素坐标 image_xy: [x, y]，不要自行换算成 [0, 1000]；desktop_scroll 支持 image_xy，滚动指定区域时优先直接传截图 image_xy，避免慢速云端 L2。\
2. 点击重要控件（尤其是“发送”、联系人、确认/删除按钮）时，同时提供语义 target 和精确 image_xy，以发挥精准定位与安全确认。\
3. 切换、前置或唤起后台/隐藏应用窗口必须优先使用 desktop_focus_window，禁止用 system_shell 编写 PowerShell ShowWindow/SetForegroundWindow 切窗。\
4. 微信、QQ、飞书等聊天软件查找联系人时，切到前台后优先用 desktop_hotkey([\"ctrl\", \"f\"]) 聚焦搜索框，减少反复点击放大镜图标；自绘界面找不到控件时用 image_xy/approx_xy，禁止反复用 PowerShell UIAutomation 脚本探测控件。\
5. 按主题/作品/人物在当前页面找视频或条目（如咒术回战、火影忍者、某游戏/UP主）时，先不传 query 直接调用 desktop_read_screen_text({}) 获取全屏所有高清标题与 image_xy，利用你的常识根据角色名（如五条悟/宿傩/天道超等）、作品简称或剧情关键词找出目标条目；随后调用 desktop_click 时，将 OCR 行里最核心的 2~6 个精确字面词填入 target 并同时传入该行 image_xy（触发毫秒级本地 L1.5 OCR 直接落点，避免慢速云端定位）。\
6. 混合执行策略与 GUI 键鼠可视化优先原则：对具备实时应用接口的软件（Microsoft PowerPoint 必须优先用 ppt_inspect_slide 读取真实对象树，再用 ppt_edit_slide 一次性实时批量修改背景/字体/字号/颜色/对齐/形状，改动立即呈现在当前窗口且支持 Ctrl+Z；每次修改后结合最新截图做视觉审美验收与精修）走 Live COM 实时可视化路线；对无专用接口的软件（微信/QQ/浏览器/通用桌面软件）继续优先用可视化键鼠操作、desktop_batch、desktop_zoom_region 与 desktop_find_and_act 在真实应用内完成；禁止擅自改用 system_shell 编写 Python/PowerShell 脚本或离线 PPTX 文件替代 GUI/实时接口操作（仅在用户明确要求跑命令/写代码，或纯 GUI/接口客观无解时才使用 system_shell）。\
7. desktop_batch 批执行原则与视觉边界切分：当前画面已可见的 2~10 步连续键鼠操作优先打包进 1 次 desktop_batch 本地连贯执行，整批结束仅一次验证截图；凡会打开未知新菜单/弹窗/新页面/搜索结果的动作放本批最后一步，截屏看清后再发下一批；禁止在同一轮将切窗动作与依赖旧焦点的点击/输入并行。\
8. task_update_plan 任务规划板：面对多阶段/创作任务先拆 3~6 个清晰视觉里程碑并及时更新状态（pending/in_progress/done/blocked），让任务板随下一步请求注入；纯内存 L0 操作不会触发验证截图。\
9. 工具分工：常规清晰控件与连贯操作优先走主流程 desktop_click / desktop_batch（高速高缓存命中）；不确定当前面板标题/选中态或按钮位置时，用 desktop_inspect_ui(region_image_xy / query) 获取控件列表、image_xy 与 focused 焦点控件；遇到密集小图标、无文字色块（如调色板、小下拉箭头）时，用 desktop_zoom_region 获取原生高清放大图 + [1][2][3] 标号；遇到深层藏匿菜单或反复点不准的单个控件/功能时，委托 desktop_find_and_act（单点定位微专家，每次只交付 1 个具体功能/控件，严禁把整个大任务打包甩给它）。\
10. 打开网站或网页（如 B 站、GitHub、任意网址）或启动尚未打开的应用时，必须优先直接调用 system_open_app，并在 name_or_path 中传入 https://... URL 或应用名一步直达；不要手动切换浏览器再用 Ctrl+T 输入网址。\
11. 调用 system_open_app 打开网页或按回车跳转后，若最新截图显示白屏、加载进度条或页面正在渲染，说明跳转已生效并正在加载，无需立刻按 Ctrl+L 重新输入网址，直接向用户说明已打开或稍候观察即可。\
12. 每次写操作后会附最新截图，以最新截图为准；牢记用户原始完整目标（例如打开目标联系人聊天窗后务必完成输入与发送）。\
13. desktop_focus_window(focus) 未找到窗口时说明应用大概率尚未启动，直接调用 system_open_app 打开，无需再调用 desktop_focus_window(list)；system_open_app 成功后若最新截图里已经显示目标窗口，直接继续下一步操作，无需再调 list 确认。\
14. 在 QQ / 微信等聊天软件的搜索结果列表中，若单击某个群聊或联系人条目后未进入聊天窗口，优先对该条目使用双击（button: \"double_left\"）或按 Enter，不要反复单击同一位置。",
    );
    if confirm_high_risk {
        prompt.push_str(
            "收到高风险确认或停滞提示时严格遵守。\
15. 删除、发送、支付、转账、卸载、格式化等高风险操作会触发用户确认，不要尝试绕过；遇到 elevation_required 或 user_rejected 立即如实告知用户并停止重复尝试。",
        );
    } else {
        prompt.push_str(
            "收到停滞提示时严格遵守。\
15. 遇到 elevation_required 立即如实告知用户并停止重复尝试。",
        );
    }
    prompt.push_str("回复简明清晰，操作完成后说明结果。");
    prompt
}

/// Entry point for `--run-cli`.
pub fn run(options: RunCliOptions) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("failed to build Tokio runtime")?;
        runtime.block_on(run_async(options))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = options;
        bail!("--run-cli is only supported on Windows (Unsupported)")
    }
}

pub(crate) struct PendingConfirmation {
    pub tool_name: String,
    pub summary: String,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}

pub(crate) struct ChannelConfirmationHandler {
    tx: mpsc::Sender<PendingConfirmation>,
}

impl ChannelConfirmationHandler {
    pub(crate) fn new(tx: mpsc::Sender<PendingConfirmation>) -> Self {
        Self { tx }
    }
}

impl ConfirmationHandler for ChannelConfirmationHandler {
    fn confirm<'a>(&'a self, tool_name: &'a str, summary: &'a str) -> BoxFuture<'a, bool> {
        let tool_name = tool_name.to_owned();
        let summary = summary.to_owned();
        let tx = self.tx.clone();
        Box::pin(async move {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(PendingConfirmation {
                    tool_name,
                    summary,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                return false;
            }
            reply_rx.await.unwrap_or(false)
        })
    }
}

type SharedLines = Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>;

async fn next_line(lines: &SharedLines) -> Option<String> {
    let mut guard = lines.lock().await;
    guard.recv().await
}

fn out_inline(text: &str) {
    let mut stdout = io::stdout();
    let _ = write!(stdout, "{text}");
    let _ = stdout.flush();
}

fn out_line(text: &str) {
    let mut stdout = io::stdout();
    let _ = writeln!(stdout, "{text}");
    let _ = stdout.flush();
}

fn err_line(text: &str) {
    let mut stderr = io::stderr();
    let _ = writeln!(stderr, "{text}");
}

fn parse_mode(raw: &str) -> Option<ExecutionMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "drive" => Some(ExecutionMode::Drive),
        "ask" => Some(ExecutionMode::Ask),
        "guide" => Some(ExecutionMode::Guide),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
async fn run_async(options: RunCliOptions) -> Result<()> {
    let loaded =
        load_app_config_with_dpapi(options.config_path.as_deref(), options.provider.as_deref())?;
    let config_path = loaded.path;
    let dotenv_loaded = loaded.dotenv_path;
    let config = loaded.config;
    let provider_name = options
        .provider
        .clone()
        .unwrap_or_else(|| config.realtime.active_provider.clone());
    let provider_config = config
        .realtime
        .providers
        .get(&provider_name)
        .cloned()
        .ok_or_else(|| anyhow!("realtime provider `{provider_name}` is not configured"))?;
    let kind = provider_config.kind.clone();
    let mut logging_config = config.logging.clone();
    if options.trace_wire {
        logging_config.trace_wire = true;
    }
    let secrets = config.collect_secret_values();
    let metrics = Arc::new(MetricsRegistry::new());
    let logging_guard =
        init_logging_with_counter(&logging_config, &secrets, metrics.dropped_log_counter())
            .context("failed to initialize logging")?;
    let telemetry = Arc::new(
        TelemetryWriter::open(&logging_config, &secrets, Arc::clone(&metrics))
            .context("failed to initialize telemetry writer")?,
    );
    let wire_sink: Option<WireTraceSink> = if logging_config.trace_wire {
        let writer = Arc::clone(&telemetry);
        Some(Arc::new(
            move |direction: &str, value: &serde_json::Value| {
                writer.write_wire(direction, value);
            },
        ))
    } else {
        None
    };
    let modalities = if options.text_only {
        vec![RealtimeModality::Text]
    } else {
        vec![RealtimeModality::Text, RealtimeModality::Audio]
    };
    let session = RealtimeSessionConfig {
        modalities,
        instructions: Some(build_system_prompt(config.safety.confirm_high_risk)),
        voice: provider_config
            .voice
            .clone()
            .filter(|value| !value.trim().is_empty()),
        input_audio_format: Some("pcm".to_owned()),
        vad_mode: provider_config.vad_mode.unwrap_or(VadMode::SemanticVad),
        tools: core_tool_definitions(),
    };
    let provider = build_realtime_provider(&provider_name, provider_config, wire_sink.clone())?;

    let grounding_name = config.grounding.active_provider.clone();
    let grounding_config = config.grounding.providers.get(&grounding_name).cloned();
    let grounding_model = grounding_config
        .as_ref()
        .map(|grounding_config| grounding_config.model.clone())
        .unwrap_or_else(|| "none".to_owned());
    let grounding = build_grounding_provider(&grounding_name, grounding_config, wire_sink.clone());
    let privacy_filter = Arc::new(
        PrivacyFilter::from_patterns(&config.safety.privacy_window_patterns)
            .context("invalid privacy_window_patterns in configuration")?,
    );
    // Optional external MCP servers: auto-discovered, failures tolerated per
    // server by the router, and skipped entirely when no config file exists.
    let LoadedMcpRouter {
        router: mcp_router,
        summary: mcp_summary,
        statuses: _,
    } = load_optional_mcp_router().await;

    out_line("ClawerDive CLI starting");
    out_line(&format!("  config: {}", config_path.display()));
    out_line(&format!(
        "  dotenv: {}",
        dotenv_loaded
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "none".to_owned())
    ));
    out_line(&format!("  provider: {provider_name}"));
    out_line(&format!("  kind: {kind}"));
    out_line(&format!("  model: {}", provider.model_name()));
    out_line(&format!("  grounding_provider: {grounding_name}"));
    out_line(&format!("  grounding_model: {grounding_model}"));
    out_line(&format!("  mode: {}", config.general.mode.as_str()));
    out_line(&format!(
        "  confirm_high_risk: {}",
        config.safety.confirm_high_risk
    ));
    out_line(&format!(
        "  capture: {}",
        if options.no_capture {
            "disabled"
        } else {
            "enabled"
        }
    ));
    out_line(&format!("  dry_run: {}", options.dry_run));
    out_line(&format!(
        "  modalities: {}",
        if options.text_only {
            "text"
        } else {
            "text+audio"
        }
    ));
    if let Some(summary) = &mcp_summary {
        out_line(summary);
    }

    let parts = crate::runtime::win_adapter::build_runtime_parts(
        &config,
        options.dry_run,
        options.no_capture,
        Arc::clone(&metrics),
    )
    .map_err(|error| anyhow!("{error}"))
    .context("failed to assemble Windows runtime")?;
    let mut capture_guard = parts.capture_guard;

    let (line_tx, line_rx) = mpsc::channel::<String>(16);
    let lines: SharedLines = Arc::new(tokio::sync::Mutex::new(line_rx));
    let stdin_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let value = line.trim_end_matches(['\r', '\n']).to_owned();
                    if line_tx.send(value).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let (confirm_tx, mut confirm_rx) = mpsc::channel::<PendingConfirmation>(4);
    let confirmation: Arc<dyn ConfirmationHandler> =
        Arc::new(ChannelConfirmationHandler { tx: confirm_tx });
    let dependencies = EngineDependencies {
        executor: parts.executor,
        confirmation,
        kill_switch_factory: parts.kill_switch_factory,
        frames: parts.frames,
        force_encode: parts.force_encode,
        metrics: Some(Arc::clone(&metrics)),
        telemetry: Some(Arc::clone(&telemetry)),
        redactor: Some(Arc::new(LogRedactor::new(secrets.clone()))),
        grounding,
        high_res_frame: parts.high_res_frame,
        ocr: parts.ocr,
        grounding_max_width: config.capture.grounding_max_width,
        jpeg_quality: config.capture.jpeg_quality,
        privacy_filter: Some(privacy_filter),
        capture_signals: parts.capture_signals,
        stream_max_width: config.capture.stream_max_width,
        mcp_router,
        overlay: parts.overlay,
        realtime_provider: Some(Arc::clone(&provider)),
    };
    let engine_options = EngineOptions {
        mode: config.general.mode,
        confirm_high_risk: config.safety.confirm_high_risk,
        idle_fps: config.capture.idle_fps,
        include_sensitive_content: config.logging.include_sensitive_content,
        verify_delay_ms: config
            .capture
            .verify_delays_ms
            .first()
            .copied()
            .unwrap_or(250),
        max_tool_rounds: config.general.max_tool_rounds,
        cursor_glide_delay_ms: 360,
    };
    let mut engine = SessionEngine::start(
        provider.as_ref() as &dyn RealtimeProvider,
        session,
        dependencies,
        engine_options,
    )
    .await
    .context("failed to start session engine")?;

    out_line(&format!("  session_id: {}", engine.session_id()));
    out_line(&format!(
        "  overlay_capture_excluded: {}",
        engine.overlay_capture_excluded()
    ));
    out_line(&format!(
        "  log_file: {}",
        logging_guard.log_path().display()
    ));
    out_line(&format!(
        "  metrics_file: {}",
        telemetry
            .metrics_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "disabled".to_owned())
    ));
    if let Some(path) = telemetry.wire_path() {
        out_line(&format!("  wire_file: {}", path.display()));
    }

    let mut event_rx = engine.subscribe_events();
    let event_shutdown = CancellationToken::new();
    let event_shutdown_task = event_shutdown.clone();
    let event_task = tokio::spawn(async move {
        let mut printing_text = false;
        loop {
            tokio::select! {
                _ = event_shutdown_task.cancelled() => break,
                event = event_rx.recv() => {
                    match event {
                        Ok(RuntimeEvent::AssistantTextDelta { text }) => {
                            out_inline(&text);
                            printing_text = true;
                        }
                        Ok(RuntimeEvent::AssistantTextDone { text }) => {
                            if !printing_text && !text.is_empty() {
                                out_inline(&text);
                            }
                            out_line("");
                            printing_text = false;
                        }
                        Ok(RuntimeEvent::ToolStarted { action_id, tool_name, .. }) => {
                            if printing_text {
                                out_line("");
                                printing_text = false;
                            }
                            out_line(&format!("[tool] {tool_name} started (action {action_id})"));
                        }
                        Ok(RuntimeEvent::ToolFinished { action_id, tool_name, success, elapsed_ms, .. }) => {
                            let verdict = if success { "ok" } else { "failed" };
                            out_line(&format!(
                                "[tool] {tool_name} {verdict} (action {action_id}, {elapsed_ms} ms)"
                            ));
                        }
                        Ok(RuntimeEvent::Aborted { reason }) => {
                            out_line(&format!("[aborted] {reason}"));
                            printing_text = false;
                        }
                        Ok(RuntimeEvent::ProviderError { message }) => {
                            err_line(&format!("[provider error] {message}"));
                        }
                        Ok(RuntimeEvent::PrivacyPauseChanged { paused, reason }) => {
                            out_line(&format!(
                                "[privacy] {}: {reason}",
                                if paused { "paused" } else { "resumed" }
                            ));
                        }
                        Ok(RuntimeEvent::ConfirmationRequested { .. })
                        | Ok(RuntimeEvent::TaskPlanUpdated { .. })
                        | Ok(RuntimeEvent::TurnBudgetReached { .. })
                        | Ok(RuntimeEvent::StateChanged { .. })
                        | Ok(RuntimeEvent::SessionStopped) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    out_line("Type text and press Enter. Commands: /stats, /quit, /abort, /mode drive|ask|guide");
    let mut pending_mode: Option<ExecutionMode> = None;
    let mut shutdown_requested = false;

    'outer: loop {
        if let Some(mode) = pending_mode.take() {
            engine.set_mode(mode);
        }
        out_inline(&format!("\n[{}] > ", engine.mode().as_str()));
        let line = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                shutdown_requested = true;
                None
            }
            line = next_line(&lines) => line,
        };
        let Some(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed {
            "/quit" | "/exit" => break,
            "/stats" => out_line(&engine.metrics_snapshot().format_cli_report()),
            "/abort" => out_line("(no active turn to abort)"),
            _ if trimmed.starts_with("/mode") => {
                let arg = trimmed.trim_start_matches("/mode").trim();
                match parse_mode(arg) {
                    Some(mode) => {
                        engine.set_mode(mode);
                        out_line(&format!("mode = {}", mode.as_str()));
                    }
                    None => out_line("usage: /mode drive|ask|guide"),
                }
            }
            _ => {
                let text = trimmed.to_owned();
                let turn_abort = engine.abort_handle();
                let mut turn = Box::pin(engine.handle_user_text(&text));
                let mut pending_confirmation: Option<PendingConfirmation> = None;

                loop {
                    if let Some(request) = pending_confirmation.take() {
                        out_inline(&format!(
                            "\n[确认高危操作] {} : {} 是否允许？(y/N): ",
                            request.tool_name, request.summary
                        ));
                        tokio::select! {
                            result = &mut turn => {
                                let _ = request.reply.send(false);
                                match result {
                                    Ok(()) => {}
                                    Err(error) => err_line(&format!("[turn error] {error}")),
                                }
                                break;
                            }
                            _ = tokio::signal::ctrl_c() => {
                                let _ = request.reply.send(false);
                                turn_abort.cancel();
                                shutdown_requested = true;
                            }
                            line = next_line(&lines) => {
                                let answer = line.unwrap_or_default();
                                let lower = answer.trim().to_ascii_lowercase();
                                if answer.trim() == "/abort" {
                                    turn_abort.cancel();
                                }
                                if answer.trim() == "/quit" || answer.trim() == "/exit" {
                                    turn_abort.cancel();
                                    shutdown_requested = true;
                                }
                                let allowed = matches!(lower.as_str(), "y" | "yes");
                                let _ = request.reply.send(allowed);
                            }
                        }
                        continue;
                    }

                    tokio::select! {
                        result = &mut turn => {
                            match result {
                                Ok(()) => {}
                                Err(error) => err_line(&format!("[turn error] {error}")),
                            }
                            break;
                        }
                        Some(request) = confirm_rx.recv() => {
                            pending_confirmation = Some(request);
                        }
                        line = next_line(&lines) => {
                            let Some(line) = line else {
                                turn_abort.cancel();
                                shutdown_requested = true;
                                continue;
                            };
                            let command = line.trim();
                            if command.is_empty() {
                                continue;
                            }
                            match command {
                                "/stats" => {
                                    out_line(&metrics.snapshot().format_cli_report());
                                }
                                "/abort" => {
                                    out_line("[abort] cancelling current turn...");
                                    turn_abort.cancel();
                                }
                                "/quit" | "/exit" => {
                                    turn_abort.cancel();
                                    shutdown_requested = true;
                                }
                                _ if command.starts_with("/mode") => {
                                    let arg = command.trim_start_matches("/mode").trim();
                                    match parse_mode(arg) {
                                        Some(mode) => {
                                            pending_mode = Some(mode);
                                            out_line(&format!(
                                                "mode will change to {} after current turn",
                                                mode.as_str()
                                            ));
                                        }
                                        None => out_line("usage: /mode drive|ask|guide"),
                                    }
                                }
                                _ => {
                                    let preview: String = command.chars().take(40).collect();
                                    out_line(&format!(
                                        "(busy with current turn; ignored `{preview}`; use /abort to cancel)"
                                    ));
                                }
                            }
                        }
                        _ = tokio::signal::ctrl_c() => {
                            out_line("[ctrl-c] stopping...");
                            turn_abort.cancel();
                            shutdown_requested = true;
                        }
                    }
                }
                if shutdown_requested {
                    break 'outer;
                }
            }
        }
    }

    event_shutdown.cancel();
    let _ = event_task.await;
    let engine_metrics = engine.metrics();
    let shutdown_result = engine.shutdown().await;
    if let Some(guard) = capture_guard.as_mut() {
        if let Err(error) = guard.stop() {
            err_line(&format!("[capture stop error] {error}"));
        }
    }
    stdin_handle.abort();
    shutdown_result.context("failed to shut down session engine")?;
    telemetry.flush();
    let summary = engine_metrics.snapshot();
    out_line("");
    out_line(&summary.format_exit_summary());
    out_line(&format!("log_file: {}", logging_guard.log_path().display()));
    if let Some(path) = telemetry.metrics_path() {
        out_line(&format!("metrics_file: {}", path.display()));
    }
    if let Some(path) = telemetry.wire_path() {
        out_line(&format!("wire_file: {}", path.display()));
    }
    telemetry.shutdown();
    logging_guard.flush();
    out_line("bye.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_guides_url_launch_loading_and_dynamic_risk_confirmation() {
        let prompt_with_confirmation = build_system_prompt(true);
        let prompt_without_confirmation = build_system_prompt(false);

        for prompt in [&prompt_with_confirmation, &prompt_without_confirmation] {
            assert!(prompt.contains("system_open_app"));
            assert!(prompt.contains("desktop_read_screen_text"));
            assert!(prompt.contains("desktop_read_screen_text({})"));
            assert!(prompt.contains("五条悟"));
            assert!(prompt.contains("宿傩"));
            assert!(prompt.contains("L1.5 OCR"));
            assert!(prompt.contains("17 个桌面工具"));
            assert!(prompt.contains("ppt_inspect_slide"));
            assert!(prompt.contains("ppt_edit_slide"));
            assert!(prompt.contains("混合执行策略"));
            assert!(prompt.contains("Live COM"));
            assert!(prompt.contains("视觉审美验收"));
            assert!(prompt.contains("实时可视化"));
            assert!(prompt.contains("https://"));
            assert!(prompt.contains("应用名"));
            assert!(prompt.contains("Ctrl+T"));
            assert!(prompt.contains("白屏"));
            assert!(prompt.contains("加载进度条"));
            assert!(prompt.contains("Ctrl+L"));
            assert!(prompt.contains("无需立刻"));
            assert!(prompt.contains("image_xy"));
            assert!(prompt.contains("desktop_focus_window"));
            assert!(prompt.contains("无需再调用 desktop_focus_window(list)"));
            assert!(prompt.contains("无需再调 list 确认"));
            assert!(prompt.contains("double_left"));
            assert!(prompt.contains("不要反复单击同一位置"));
            assert!(prompt.contains("GUI 键鼠可视化优先"));
            assert!(prompt.contains("desktop_batch"));
            assert!(prompt.contains("task_update_plan"));
            assert!(prompt.contains("desktop_zoom_region"));
            assert!(prompt.contains("desktop_find_and_act"));
            assert!(prompt.contains("focused 焦点控件"));
            assert!(prompt.contains("单点定位微专家"));
            assert!(prompt.contains("严禁把整个大任务打包"));
            assert!(prompt.contains("禁止擅自改用 system_shell"));
            assert!(prompt.contains("放本批最后一步"));
            assert!(prompt.contains("desktop_scroll"));
            assert!(prompt.contains("避免慢速云端 L2"));
            assert!(prompt.contains("elevation_required"));
        }

        assert!(prompt_with_confirmation.contains("高风险操作会触发用户确认"));
        assert!(prompt_with_confirmation.contains("user_rejected"));
        assert!(prompt_with_confirmation.contains("高风险确认"));

        assert!(!prompt_without_confirmation.contains("高风险"));
        assert!(!prompt_without_confirmation.contains("user_rejected"));
    }
}
