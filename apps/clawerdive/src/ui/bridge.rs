//! Decoupled UI <-> runtime bridge contract and offline preview backend.

use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use dive_core::config::ExecutionMode;
use dive_core::metrics::MetricsSnapshot;
use dive_core::state::SessionState;
use dive_mcp::McpServerStatus;

/// Bounded UI -> runtime command queue capacity.
pub const UI_COMMAND_CAPACITY: usize = 32;
/// Bounded runtime -> UI update queue capacity.
pub const UI_UPDATE_CAPACITY: usize = 128;

/// Commands sent from the desktop UI to the runtime/session backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    SubmitText(String),
    ContinueTask,
    Abort,
    SetMode(ExecutionMode),
    ResolveConfirmation {
        action_id: u64,
        approved: bool,
    },
    SwitchProvider {
        realtime: Option<String>,
        grounding: Option<String>,
    },
    RefreshStats,
    Shutdown,
}

/// Updates pushed from the runtime/session backend to the desktop UI.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum UiUpdate {
    StateChanged(SessionState),
    AssistantDelta(String),
    AssistantDone(String),
    ToolActivity {
        tool_name: String,
        running: bool,
        success: Option<bool>,
    },
    ConfirmationRequested {
        action_id: u64,
        tool_name: String,
        summary: String,
    },
    PrivacyPaused {
        paused: bool,
        reason: String,
    },
    ErrorBanner(String),
    StatsSnapshot(MetricsSnapshot),
    McpStatuses(Vec<McpServerStatus>),
    ProviderSwitched {
        realtime: String,
        grounding: String,
    },
    TaskPlanUpdated(Option<String>),
    TurnBudgetReached {
        completed_rounds: usize,
        max_rounds: usize,
    },
}

/// Read-only initial snapshot supplied when launching the desktop UI.
#[derive(Debug, Clone)]
pub struct UiLaunchConfig {
    pub mode: ExecutionMode,
    pub hotkey_toggle: String,
    pub active_realtime: String,
    pub available_realtime: Vec<String>,
    pub active_grounding: String,
    pub available_grounding: Vec<String>,
    pub confirm_high_risk: bool,
    pub overlay_capture_excluded: bool,
    pub mcp_statuses: Vec<McpServerStatus>,
    pub secret_vault_path: Option<PathBuf>,
}

/// Human-readable execution mode label (used by tray, settings and capsule).
pub fn mode_display_name(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Drive => "自动执行 (Drive)",
        ExecutionMode::Ask => "逐项确认 (Ask)",
        ExecutionMode::Guide => "仅引导 (Guide)",
    }
}

/// Short Chinese mode badge label.
pub fn mode_short_label(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Drive => "Drive",
        ExecutionMode::Ask => "Ask",
        ExecutionMode::Guide => "Guide",
    }
}

/// Non-blocking bounded send helper returning readable queue state errors.
pub fn send_ui_command(tx: &SyncSender<UiCommand>, command: UiCommand) -> Result<(), String> {
    tx.try_send(command).map_err(|error| match error {
        std::sync::mpsc::TrySendError::Full(_) => "命令队列已满，请稍后重试".to_owned(),
        std::sync::mpsc::TrySendError::Disconnected(_) => "后台会话未连接".to_owned(),
    })
}

/// Offline demo updates for `--ui-preview` and UI unit tests.
pub fn demo_metrics_snapshot() -> MetricsSnapshot {
    let mut snapshot = MetricsSnapshot::default();
    snapshot.capture.backend = Some("Windows Graphics Capture".to_owned());
    snapshot.capture.captured_frames = 620;
    snapshot.capture.encoded_frames = 56;
    snapshot.capture.pushed_frames = 50;
    snapshot.capture.dropped_frames = 6;
    snapshot.capture.resize_us.count = 56;
    snapshot.capture.resize_us.avg = 2100.0;
    snapshot.capture.resize_us.p50 = 1900.0;
    snapshot.capture.resize_us.p95 = 3400.0;
    snapshot.capture.resize_us.max = 4800.0;
    snapshot.capture.encode_us.count = 56;
    snapshot.capture.encode_us.avg = 6800.0;
    snapshot.capture.encode_us.p50 = 6100.0;
    snapshot.capture.encode_us.p95 = 9200.0;
    snapshot.capture.encode_us.max = 11500.0;
    snapshot.capture.total_capture_us.count = 56;
    snapshot.capture.total_capture_us.avg = 9100.0;
    snapshot.capture.total_capture_us.p50 = 8400.0;
    snapshot.capture.total_capture_us.p95 = 12600.0;
    snapshot.capture.total_capture_us.max = 15000.0;

    snapshot.provider.requests_total = 12;
    snapshot.provider.ttft_ms.count = 12;
    snapshot.provider.ttft_ms.avg = 420.0;
    snapshot.provider.ttft_ms.p50 = 390.0;
    snapshot.provider.ttft_ms.p95 = 860.0;
    snapshot.provider.ttft_ms.max = 1120.0;
    snapshot.provider.request_ms.count = 12;
    snapshot.provider.request_ms.avg = 1380.0;
    snapshot.provider.request_ms.p50 = 1210.0;
    snapshot.provider.request_ms.p95 = 2460.0;
    snapshot.provider.request_ms.max = 3120.0;
    snapshot.provider.prompt_tokens = 32000;
    snapshot.provider.completion_tokens = 4200;
    snapshot.provider.total_tokens = 36200;
    snapshot.provider.cached_tokens = 19000;
    snapshot.provider.images_sent = 24;
    snapshot.provider.tool_calls_total = 9;

    snapshot.localization_uia.uia_exact = 5;
    snapshot.localization_uia.uia_contains = 3;
    snapshot.localization_uia.approx_xy_fallback = 1;
    snapshot.localization_uia.grounding_l2 = 2;
    snapshot.localization_uia.uia_calls = 8;
    snapshot.localization_uia.uia_elapsed_ms.count = 8;
    snapshot.localization_uia.uia_elapsed_ms.avg = 14.2;
    snapshot.localization_uia.uia_elapsed_ms.p95 = 26.0;
    snapshot.localization_uia.uia_elapsed_ms.max = 31.0;

    snapshot.session.turns_total = 5;
    snapshot.session.tool_rounds_total = 9;
    snapshot.session.turn_elapsed_ms.count = 5;
    snapshot.session.turn_elapsed_ms.avg = 4100.0;
    snapshot.session.turn_elapsed_ms.p95 = 7200.0;
    snapshot.session.turn_elapsed_ms.max = 8200.0;

    snapshot.safety.risk_l0 = 7;
    snapshot.safety.risk_l1 = 3;
    snapshot.safety.risk_l2 = 2;
    snapshot.safety.confirm_approved = 2;
    snapshot.safety.confirm_rejected = 1;
    snapshot
}

/// Offline MCP server status demo list.
pub fn demo_mcp_statuses() -> Vec<McpServerStatus> {
    vec![
        McpServerStatus {
            name: "filesystem".to_owned(),
            transport: "stdio".to_owned(),
            pinned: true,
            connected: true,
            tool_count: 5,
            error: None,
        },
        McpServerStatus {
            name: "notes-http".to_owned(),
            transport: "streamable_http".to_owned(),
            pinned: false,
            connected: true,
            tool_count: 3,
            error: None,
        },
        McpServerStatus {
            name: "remote-demo".to_owned(),
            transport: "sse".to_owned(),
            pinned: false,
            connected: false,
            tool_count: 0,
            error: Some("connection refused (offline preview)".to_owned()),
        },
    ]
}

/// Launch configuration for the offline `--ui-preview` mode.
pub fn preview_launch_config() -> UiLaunchConfig {
    UiLaunchConfig {
        mode: ExecutionMode::Drive,
        hotkey_toggle: "Ctrl+Shift+Space".to_owned(),
        active_realtime: "opencode_go".to_owned(),
        available_realtime: vec![
            "opencode_go".to_owned(),
            "deepseek_official".to_owned(),
            "dashscope_vlm".to_owned(),
        ],
        active_grounding: "opencode_gui".to_owned(),
        available_grounding: vec![
            "opencode_gui".to_owned(),
            "deepseek_gui".to_owned(),
            "dashscope_vlm".to_owned(),
        ],
        confirm_high_risk: true,
        overlay_capture_excluded: true,
        mcp_statuses: demo_mcp_statuses(),
        secret_vault_path: Some(
            std::env::temp_dir()
                .join("ClawerDive-preview")
                .join("secrets.json"),
        ),
    }
}

/// UI-side endpoints of the mock backend.
pub struct MockUiChannels {
    pub command_tx: SyncSender<UiCommand>,
    pub update_rx: Receiver<UiUpdate>,
}

/// Offline preview/test backend that never calls providers or desktop tools.
pub struct MockUiBackend {
    command_rx: Receiver<UiCommand>,
    update_tx: SyncSender<UiUpdate>,
}

impl MockUiBackend {
    /// Create a bounded channel pair connected to an offline mock backend.
    pub fn new() -> (Self, MockUiChannels) {
        let (command_tx, command_rx) = sync_channel(UI_COMMAND_CAPACITY);
        let (update_tx, update_rx) = sync_channel(UI_UPDATE_CAPACITY);
        (
            Self {
                command_rx,
                update_tx,
            },
            MockUiChannels {
                command_tx,
                update_rx,
            },
        )
    }

    /// Non-blocking push of one update to the UI side.
    #[allow(dead_code)]
    pub fn push_update(&self, update: UiUpdate) -> bool {
        self.update_tx.try_send(update).is_ok()
    }

    /// Non-blocking poll for one command from the UI side.
    #[allow(dead_code)]
    pub fn try_recv_command(&self) -> Option<UiCommand> {
        self.command_rx.try_recv().ok()
    }

    /// Blocking bounded timeout receive used by preview worker/tests.
    #[allow(dead_code)]
    pub fn recv_command_timeout(&self, timeout: Duration) -> Option<UiCommand> {
        self.command_rx.recv_timeout(timeout).ok()
    }

    /// Spawn the offline preview worker thread.
    pub fn spawn_preview(self) -> std::io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("clawerdive-ui-preview".to_owned())
            .spawn(move || self.run_preview_loop())
    }

    fn send(&self, update: UiUpdate) -> bool {
        self.update_tx.try_send(update).is_ok()
    }

    fn run_preview_loop(self) {
        let mut stats = demo_metrics_snapshot();
        let mut realtime = "opencode_go".to_owned();
        let mut grounding = "opencode_gui".to_owned();
        let _ = self.send(UiUpdate::StateChanged(SessionState::Listening));
        let _ = self.send(UiUpdate::McpStatuses(demo_mcp_statuses()));
        let _ = self.send(UiUpdate::StatsSnapshot(stats.clone()));
        let _ = self.send(UiUpdate::AssistantDone(
            "ClawerDive 离线预览已就绪：试试输入“打开 B 站”、“隐私”、“恢复”、“确认”或“错误”。"
                .to_owned(),
        ));
        loop {
            match self.command_rx.recv_timeout(Duration::from_millis(120)) {
                Ok(UiCommand::SubmitText(text)) => self.handle_preview_text(text, &mut stats),
                Ok(UiCommand::ContinueTask) => {
                    let _ = self.send(UiUpdate::StateChanged(SessionState::Thinking));
                    let _ = self.send(UiUpdate::AssistantDelta("继续执行预览任务…".to_owned()));
                    let _ = self.send(UiUpdate::AssistantDone(
                        "离线预览已模拟继续执行完成。".to_owned(),
                    ));
                    let _ = self.send(UiUpdate::StateChanged(SessionState::Listening));
                }
                Ok(UiCommand::Abort) => {
                    let _ = self.send(UiUpdate::StateChanged(SessionState::Aborted));
                    let _ = self.send(UiUpdate::AssistantDone("已急停当前操作。".to_owned()));
                }
                Ok(UiCommand::SetMode(mode)) => {
                    let _ = self.send(UiUpdate::AssistantDone(format!(
                        "已切换执行模式：{}",
                        mode_display_name(mode)
                    )));
                }
                Ok(UiCommand::ResolveConfirmation { approved, .. }) => {
                    let _ = self.send(UiUpdate::StateChanged(SessionState::Thinking));
                    let _ = self.send(UiUpdate::AssistantDelta(
                        "收到确认结果，继续执行预览步骤…".to_owned(),
                    ));
                    let _ = self.send(UiUpdate::AssistantDone(if approved {
                        "已允许该操作（离线预览，不执行真实点击）。".to_owned()
                    } else {
                        "已拒绝该操作，任务已停止。".to_owned()
                    }));
                    let _ = self.send(UiUpdate::StateChanged(SessionState::Listening));
                }
                Ok(UiCommand::SwitchProvider {
                    realtime: new_realtime,
                    grounding: new_grounding,
                }) => {
                    if let Some(value) = new_realtime {
                        if !value.trim().is_empty() {
                            realtime = value;
                        }
                    }
                    if let Some(value) = new_grounding {
                        if !value.trim().is_empty() {
                            grounding = value;
                        }
                    }
                    let _ = self.send(UiUpdate::ProviderSwitched {
                        realtime: realtime.clone(),
                        grounding: grounding.clone(),
                    });
                    let _ = self.send(UiUpdate::AssistantDone(format!(
                        "已切换 Provider 预览：Realtime={realtime} / Grounding={grounding}"
                    )));
                }
                Ok(UiCommand::RefreshStats) => {
                    stats.provider.requests_total = stats.provider.requests_total.saturating_add(1);
                    let _ = self.send(UiUpdate::StatsSnapshot(stats.clone()));
                    let _ = self.send(UiUpdate::StateChanged(SessionState::Listening));
                }
                Ok(UiCommand::Shutdown) => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn handle_preview_text(&self, text: String, stats: &mut MetricsSnapshot) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.contains("错误") {
            let _ = self.send(UiUpdate::ErrorBanner(
                "预览：模拟后端错误横幅（可点击关闭）".to_owned(),
            ));
            let _ = self.send(UiUpdate::StateChanged(SessionState::Listening));
            return;
        }
        if trimmed.contains("隐私") {
            let _ = self.send(UiUpdate::PrivacyPaused {
                paused: true,
                reason: "检测到隐私窗口（离线预览模拟）".to_owned(),
            });
            let _ = self.send(UiUpdate::AssistantDone(
                "🔒 已模拟隐私暂停；输入“恢复”可解除。".to_owned(),
            ));
            return;
        }
        if trimmed.contains("恢复") {
            let _ = self.send(UiUpdate::PrivacyPaused {
                paused: false,
                reason: "隐私窗口已关闭".to_owned(),
            });
            let _ = self.send(UiUpdate::AssistantDone("已恢复预览画面推流。".to_owned()));
            return;
        }
        if trimmed.contains("确认") {
            let _ = self.send(UiUpdate::StateChanged(SessionState::Confirming));
            let _ = self.send(UiUpdate::ConfirmationRequested {
                action_id: 1,
                tool_name: "desktop_click".to_owned(),
                summary: "预览：点击“发送”按钮（高危确认示例）".to_owned(),
            });
            return;
        }
        let _ = self.send(UiUpdate::StateChanged(SessionState::Thinking));
        let _ = self.send(UiUpdate::AssistantDelta(format!("正在处理：{trimmed}\n")));
        let _ = self.send(UiUpdate::StateChanged(SessionState::ToolRouting));
        let _ = self.send(UiUpdate::ToolActivity {
            tool_name: "desktop_inspect_ui".to_owned(),
            running: true,
            success: None,
        });
        stats.provider.requests_total = stats.provider.requests_total.saturating_add(1);
        stats.provider.tool_calls_total = stats.provider.tool_calls_total.saturating_add(1);
        let _ = self.send(UiUpdate::StatsSnapshot(stats.clone()));
        let _ = self.send(UiUpdate::StateChanged(SessionState::Acting));
        let _ = self.send(UiUpdate::ToolActivity {
            tool_name: "desktop_inspect_ui".to_owned(),
            running: false,
            success: Some(true),
        });
        let _ = self.send(UiUpdate::AssistantDelta("✓ 预览演示步骤完成。".to_owned()));
        let _ = self.send(UiUpdate::AssistantDone(format!(
            "已接收指令：{trimmed}\n这是离线预览模拟回复，未调用任何真实模型或桌面操作。"
        )));
        let _ = self.send(UiUpdate::StateChanged(SessionState::Listening));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_backend_channels_are_bounded_and_round_trip() {
        let (backend, channels) = MockUiBackend::new();
        assert!(channels
            .command_tx
            .try_send(UiCommand::SubmitText("你好".to_owned()))
            .is_ok());
        assert_eq!(
            backend.try_recv_command(),
            Some(UiCommand::SubmitText("你好".to_owned()))
        );
        assert!(backend.push_update(UiUpdate::StateChanged(SessionState::Listening)));
        assert_eq!(
            channels.update_rx.try_recv().expect("update"),
            UiUpdate::StateChanged(SessionState::Listening)
        );
    }

    #[test]
    fn preview_text_handles_normal_privacy_and_confirmation_flows() {
        let (backend, channels) = MockUiBackend::new();
        backend.handle_preview_text("打开 B 站".to_owned(), &mut demo_metrics_snapshot());
        let mut updates = Vec::new();
        while let Ok(update) = channels.update_rx.try_recv() {
            updates.push(update);
        }
        assert!(updates.contains(&UiUpdate::StateChanged(SessionState::Thinking)));
        assert!(updates.iter().any(
            |update| matches!(update, UiUpdate::AssistantDone(text) if text.contains("打开 B 站"))
        ));
        assert!(updates.contains(&UiUpdate::StateChanged(SessionState::Listening)));

        let (backend, channels) = MockUiBackend::new();
        backend.handle_preview_text("隐私".to_owned(), &mut demo_metrics_snapshot());
        assert!(matches!(
            channels.update_rx.try_recv(),
            Ok(UiUpdate::PrivacyPaused { paused: true, .. })
        ));

        let (backend, channels) = MockUiBackend::new();
        backend.handle_preview_text("错误".to_owned(), &mut demo_metrics_snapshot());
        assert!(matches!(
            channels.update_rx.try_recv(),
            Ok(UiUpdate::ErrorBanner(_))
        ));

        let (backend, channels) = MockUiBackend::new();
        backend.handle_preview_text("确认".to_owned(), &mut demo_metrics_snapshot());
        let mut saw_confirmation = false;
        while let Ok(update) = channels.update_rx.try_recv() {
            if matches!(update, UiUpdate::ConfirmationRequested { .. }) {
                saw_confirmation = true;
            }
        }
        assert!(saw_confirmation);
    }

    #[test]
    fn preview_launch_config_has_demo_providers_and_mcp() {
        let config = preview_launch_config();
        assert_eq!(config.mode, ExecutionMode::Drive);
        assert!(config.available_realtime.contains(&config.active_realtime));
        assert!(config
            .available_grounding
            .contains(&config.active_grounding));
        assert!(!config.mcp_statuses.is_empty());
        assert!(config.hotkey_toggle.contains("Space"));
        assert!(config.secret_vault_path.is_some());
        let stats = demo_metrics_snapshot();
        assert_eq!(stats.capture.resize_us.avg, 2100.0);
        assert_eq!(stats.capture.encode_us.avg, 6800.0);
        assert_eq!(stats.capture.total_capture_us.avg, 9100.0);
    }

    #[test]
    fn preview_worker_answers_submit_and_shutdown() {
        let (backend, channels) = MockUiBackend::new();
        let handle = backend.spawn_preview().expect("spawn preview worker");
        channels
            .command_tx
            .try_send(UiCommand::SubmitText("你好".to_owned()))
            .expect("send submit");
        channels
            .command_tx
            .try_send(UiCommand::Shutdown)
            .expect("send shutdown");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut saw_reply = false;
        while std::time::Instant::now() < deadline && !saw_reply {
            while let Ok(update) = channels.update_rx.try_recv() {
                if matches!(update, UiUpdate::AssistantDone(text) if text.contains("你好")) {
                    saw_reply = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_reply, "preview worker should answer submit text");
        let _ = handle.join();

        let (backend, channels) = MockUiBackend::new();
        let handle = backend.spawn_preview().expect("spawn preview worker");
        channels
            .command_tx
            .try_send(UiCommand::ContinueTask)
            .expect("send continue");
        channels
            .command_tx
            .try_send(UiCommand::Shutdown)
            .expect("send shutdown");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut saw_continue_reply = false;
        while std::time::Instant::now() < deadline && !saw_continue_reply {
            while let Ok(update) = channels.update_rx.try_recv() {
                if matches!(update, UiUpdate::AssistantDone(text) if text.contains("继续执行"))
                {
                    saw_continue_reply = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_continue_reply,
            "preview worker should answer ContinueTask"
        );
        let _ = handle.join();
    }
}
