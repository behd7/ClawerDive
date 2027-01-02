//! Floating status capsule state machine and egui rendering.

use std::path::PathBuf;
use std::sync::mpsc::SyncSender;

use dive_core::config::ExecutionMode;
use dive_core::metrics::MetricsSnapshot;
use dive_core::state::SessionState;
use dive_mcp::McpServerStatus;
use eframe::egui;

use crate::ui::bridge::{mode_short_label, send_ui_command, UiCommand, UiLaunchConfig, UiUpdate};
use crate::ui::settings::{self, clear_secret_input_buffer, SettingsState};

const CAPSULE_INPUT_ID: &str = "clawerdive_capsule_input";
const IME_COMPOSING_TEMP_ID: &str = "clawerdive_capsule_ime_composing";

fn capsule_input_id() -> egui::Id {
    egui::Id::new(CAPSULE_INPUT_ID)
}

fn update_ime_composing(events: &[egui::Event], previous: bool) -> bool {
    let mut composing = previous;
    for event in events {
        if let egui::Event::Ime(ime) = event {
            match ime {
                egui::ImeEvent::Preedit(text) => composing = !text.is_empty(),
                egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => composing = false,
                egui::ImeEvent::Enabled => {}
            }
        }
    }
    composing
}

/// Visual badge label + accent color for one runtime state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusVisual {
    pub label: &'static str,
    pub color: egui::Color32,
}

/// All session states for exhaustive tests.
#[allow(dead_code)]
pub const ALL_SESSION_STATES: [SessionState; 9] = [
    SessionState::Idle,
    SessionState::Listening,
    SessionState::Thinking,
    SessionState::ToolRouting,
    SessionState::Grounding,
    SessionState::Confirming,
    SessionState::Acting,
    SessionState::Verifying,
    SessionState::Aborted,
];

/// Map a runtime state to its Chinese badge text and accent color.
pub fn state_visual(state: SessionState) -> StatusVisual {
    match state {
        SessionState::Idle => StatusVisual {
            label: "空闲",
            color: egui::Color32::from_rgb(150, 156, 170),
        },
        SessionState::Listening => StatusVisual {
            label: "待命中",
            color: egui::Color32::from_rgb(70, 210, 190),
        },
        SessionState::Thinking => StatusVisual {
            label: "思考中",
            color: egui::Color32::from_rgb(110, 165, 255),
        },
        SessionState::ToolRouting => StatusVisual {
            label: "执行中",
            color: egui::Color32::from_rgb(255, 190, 80),
        },
        SessionState::Grounding => StatusVisual {
            label: "定位中",
            color: egui::Color32::from_rgb(180, 130, 255),
        },
        SessionState::Confirming => StatusVisual {
            label: "等待确认",
            color: egui::Color32::from_rgb(255, 120, 90),
        },
        SessionState::Acting => StatusVisual {
            label: "执行中",
            color: egui::Color32::from_rgb(70, 215, 150),
        },
        SessionState::Verifying => StatusVisual {
            label: "执行中",
            color: egui::Color32::from_rgb(90, 200, 230),
        },
        SessionState::Aborted => StatusVisual {
            label: "已急停",
            color: egui::Color32::from_rgb(245, 85, 85),
        },
    }
}

/// Visual used while a privacy window pauses screen streaming.
pub fn privacy_visual() -> StatusVisual {
    StatusVisual {
        label: "隐私暂停中",
        color: egui::Color32::from_rgb(255, 195, 70),
    }
}

/// Side effects emitted by one capsule frame for the hosting window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CapsuleUiOutcome {
    /// A non-empty SubmitText command was successfully queued.
    pub submitted: bool,
    /// The user clicked the hide-to-tray button.
    pub hidden: bool,
    /// The user clicked the continue-task button and ContinueTask was queued.
    pub continued: bool,
}

/// Last tool activity displayed in the compact capsule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolActivityView {
    pub tool_name: String,
    pub running: bool,
    pub success: Option<bool>,
}

/// Pending high-risk confirmation details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationView {
    pub action_id: u64,
    pub tool_name: String,
    pub summary: String,
}

/// Pure UI application state (no egui context / window handles).
#[derive(Debug)]
pub struct UiAppState {
    pub state: SessionState,
    pub mode: ExecutionMode,
    pub input_text: String,
    pub input_error: Option<String>,
    pub streaming_reply: String,
    pub last_assistant_reply: String,
    pub assistant_panel_expanded: bool,
    pub tool_activity: Option<ToolActivityView>,
    pub pending_confirmation: Option<ConfirmationView>,
    pub privacy_paused: bool,
    pub privacy_reason: Option<String>,
    pub error_banner: Option<String>,
    pub stats: MetricsSnapshot,
    pub mcp_statuses: Vec<McpServerStatus>,
    pub active_realtime: String,
    pub available_realtime: Vec<String>,
    pub active_grounding: String,
    pub available_grounding: Vec<String>,
    pub confirm_high_risk: bool,
    pub overlay_capture_excluded: bool,
    pub secret_vault_path: Option<PathBuf>,
    pub capsule_visible: bool,
    pub show_settings: bool,
    pub hotkey_status: String,
    pub hotkey_registered: bool,
    pub settings: SettingsState,
    pub task_plan_summary: Option<String>,
    pub turn_budget_reached: Option<(usize, usize)>,
}

impl UiAppState {
    /// Build UI state from the read-only launch snapshot.
    pub fn new(config: UiLaunchConfig) -> Self {
        let settings = SettingsState::new(&config);
        Self {
            state: SessionState::Idle,
            mode: config.mode,
            input_text: String::new(),
            input_error: None,
            streaming_reply: String::new(),
            last_assistant_reply: String::new(),
            assistant_panel_expanded: false,
            tool_activity: None,
            pending_confirmation: None,
            privacy_paused: false,
            privacy_reason: None,
            error_banner: None,
            stats: MetricsSnapshot::default(),
            mcp_statuses: config.mcp_statuses.clone(),
            active_realtime: config.active_realtime.clone(),
            available_realtime: config.available_realtime.clone(),
            active_grounding: config.active_grounding.clone(),
            available_grounding: config.available_grounding.clone(),
            confirm_high_risk: config.confirm_high_risk,
            overlay_capture_excluded: config.overlay_capture_excluded,
            secret_vault_path: config.secret_vault_path.clone(),
            capsule_visible: true,
            show_settings: false,
            hotkey_status: "未注册".to_owned(),
            hotkey_registered: false,
            settings,
            task_plan_summary: None,
            turn_budget_reached: None,
        }
    }

    /// Whether the runtime is actively thinking/executing and input should be
    /// temporarily disabled.
    pub fn is_busy(&self) -> bool {
        matches!(
            self.state,
            SessionState::Thinking
                | SessionState::ToolRouting
                | SessionState::Grounding
                | SessionState::Confirming
                | SessionState::Acting
                | SessionState::Verifying
        )
    }

    /// Current badge visual including the privacy-paused override.
    pub fn current_visual(&self) -> StatusVisual {
        if self.privacy_paused {
            privacy_visual()
        } else {
            state_visual(self.state)
        }
    }

    /// Apply one runtime -> UI update.
    pub fn apply_update(&mut self, update: UiUpdate) {
        match update {
            UiUpdate::StateChanged(state) => {
                self.state = state;
                if matches!(
                    state,
                    SessionState::Idle | SessionState::Listening | SessionState::Aborted
                ) {
                    self.pending_confirmation = None;
                }
                if state == SessionState::Listening {
                    self.input_error = None;
                }
                if matches!(
                    state,
                    SessionState::Thinking
                        | SessionState::ToolRouting
                        | SessionState::Grounding
                        | SessionState::Confirming
                        | SessionState::Acting
                        | SessionState::Verifying
                ) {
                    self.turn_budget_reached = None;
                }
                if matches!(
                    state,
                    SessionState::Thinking
                        | SessionState::ToolRouting
                        | SessionState::Grounding
                        | SessionState::Acting
                        | SessionState::Verifying
                ) {
                    self.collapse_previous_reply_for_activity();
                }
            }
            UiUpdate::AssistantDelta(delta) => {
                self.streaming_reply.push_str(&delta);
                self.last_assistant_reply = self.streaming_reply.clone();
                self.assistant_panel_expanded = true;
            }
            UiUpdate::AssistantDone(text) => {
                if !text.is_empty() {
                    self.last_assistant_reply = text;
                } else if self.last_assistant_reply.is_empty() && !self.streaming_reply.is_empty() {
                    self.last_assistant_reply = self.streaming_reply.clone();
                }
                self.streaming_reply.clear();
                self.assistant_panel_expanded = true;
            }
            UiUpdate::ToolActivity {
                tool_name,
                running,
                success,
            } => {
                self.tool_activity = Some(ToolActivityView {
                    tool_name,
                    running,
                    success,
                });
                if running {
                    self.collapse_previous_reply_for_activity();
                }
            }
            UiUpdate::ConfirmationRequested {
                action_id,
                tool_name,
                summary,
            } => {
                self.pending_confirmation = Some(ConfirmationView {
                    action_id,
                    tool_name,
                    summary,
                });
                self.state = SessionState::Confirming;
            }
            UiUpdate::PrivacyPaused { paused, reason } => {
                self.privacy_paused = paused;
                self.privacy_reason = if paused { Some(reason) } else { None };
            }
            UiUpdate::ErrorBanner(message) => {
                self.error_banner = if message.trim().is_empty() {
                    None
                } else {
                    Some(message)
                };
                self.assistant_panel_expanded = true;
            }
            UiUpdate::StatsSnapshot(snapshot) => {
                self.stats = snapshot;
            }
            UiUpdate::McpStatuses(statuses) => {
                self.mcp_statuses = statuses;
            }
            UiUpdate::ProviderSwitched {
                realtime,
                grounding,
            } => {
                if !realtime.trim().is_empty() {
                    self.active_realtime = realtime.clone();
                }
                if !grounding.trim().is_empty() {
                    self.active_grounding = grounding.clone();
                }
                self.turn_budget_reached = None;
                self.task_plan_summary = None;
                self.settings.apply_provider_switched(&realtime, &grounding);
            }
            UiUpdate::TaskPlanUpdated(summary) => {
                self.task_plan_summary = summary;
            }
            UiUpdate::TurnBudgetReached {
                completed_rounds,
                max_rounds,
            } => {
                self.turn_budget_reached = Some((completed_rounds, max_rounds));
            }
        }
    }

    fn collapse_previous_reply_for_activity(&mut self) {
        if self.assistant_panel_expanded && self.streaming_reply.trim().is_empty() {
            self.assistant_panel_expanded = false;
        }
    }

    /// Submit the current text input as `UiCommand::SubmitText`. Returns    /// Submit the current text input as `UiCommand::SubmitText`. Returns
    /// `false` when busy/empty or when the bounded queue rejects the command.
    pub fn submit_current_input(&mut self, cmd_tx: &SyncSender<UiCommand>) -> bool {
        if self.is_busy() {
            self.input_error = Some("正在执行中，请稍候或先点击“停止”".to_owned());
            return false;
        }
        let text = self.input_text.trim().to_owned();
        if text.is_empty() {
            self.input_error = Some("请输入指令".to_owned());
            return false;
        }
        match send_ui_command(cmd_tx, UiCommand::SubmitText(text)) {
            Ok(()) => {
                self.input_text.clear();
                self.input_error = None;
                self.turn_budget_reached = None;
                true
            }
            Err(error) => {
                self.input_error = Some(error);
                false
            }
        }
    }

    /// Send an emergency abort command.
    pub fn request_abort(&mut self, cmd_tx: &SyncSender<UiCommand>) -> bool {
        match send_ui_command(cmd_tx, UiCommand::Abort) {
            Ok(()) => {
                self.state = SessionState::Aborted;
                self.pending_confirmation = None;
                self.input_error = None;
                self.turn_budget_reached = None;
                true
            }
            Err(error) => {
                self.error_banner = Some(error);
                false
            }
        }
    }

    /// Click the compact "继续执行" button after a graceful round-budget
    /// wrap-up: clears the budget banner and queues `UiCommand::ContinueTask`.
    pub fn continue_current_task(&mut self, cmd_tx: &SyncSender<UiCommand>) -> bool {
        if self.is_busy() {
            self.input_error = Some("正在执行中，请稍候或先点击“停止”".to_owned());
            return false;
        }
        match send_ui_command(cmd_tx, UiCommand::ContinueTask) {
            Ok(()) => {
                self.turn_budget_reached = None;
                self.input_error = None;
                true
            }
            Err(error) => {
                self.error_banner = Some(error);
                false
            }
        }
    }

    /// Switch execution mode and notify the runtime.
    pub fn switch_mode(&mut self, mode: ExecutionMode, cmd_tx: &SyncSender<UiCommand>) -> bool {
        match send_ui_command(cmd_tx, UiCommand::SetMode(mode)) {
            Ok(()) => {
                self.mode = mode;
                true
            }
            Err(error) => {
                self.error_banner = Some(error);
                false
            }
        }
    }

    /// Resolve the pending high-risk confirmation, sending the user's choice.
    pub fn resolve_confirmation(&mut self, approved: bool, cmd_tx: &SyncSender<UiCommand>) -> bool {
        let Some(confirmation) = self.pending_confirmation.clone() else {
            return false;
        };
        match send_ui_command(
            cmd_tx,
            UiCommand::ResolveConfirmation {
                action_id: confirmation.action_id,
                approved,
            },
        ) {
            Ok(()) => {
                self.pending_confirmation = None;
                self.state = if approved {
                    SessionState::Thinking
                } else {
                    SessionState::Listening
                };
                true
            }
            Err(error) => {
                self.error_banner = Some(error);
                false
            }
        }
    }

    /// Request a fresh stats snapshot from the runtime (non-blocking).
    pub fn request_stats_refresh(&mut self, cmd_tx: &SyncSender<UiCommand>) -> bool {
        match send_ui_command(cmd_tx, UiCommand::RefreshStats) {
            Ok(()) => true,
            Err(error) => {
                self.error_banner = Some(error);
                false
            }
        }
    }

    /// Notify the runtime that the UI is exiting.
    pub fn send_shutdown(&self, cmd_tx: &SyncSender<UiCommand>) {
        let _ = cmd_tx.try_send(UiCommand::Shutdown);
    }

    /// Toggle settings visibility, clearing the transient password buffer on close.
    pub fn toggle_settings(&mut self, ctx: &egui::Context) {
        self.show_settings = !self.show_settings;
        if !self.show_settings {
            clear_secret_input_buffer(ctx);
        }
    }
}

/// Desired viewport height for the dynamic capsule window.
pub fn desired_height(app: &UiAppState) -> f32 {
    let mut height = 58.0;
    if app.privacy_paused {
        height += 34.0;
    }
    if app.pending_confirmation.is_some() {
        height += 92.0;
    }
    if app.input_error.is_some() {
        height += 22.0;
    }
    if app.error_banner.is_some() {
        height += 46.0;
    }
    if !app.last_assistant_reply.trim().is_empty() || !app.streaming_reply.trim().is_empty() {
        height += if app.assistant_panel_expanded {
            138.0
        } else {
            34.0
        };
    }
    if app.task_plan_summary.is_some() {
        height += 20.0;
    }
    if app.turn_budget_reached.is_some()
        && app.state == SessionState::Listening
        && app.pending_confirmation.is_none()
    {
        height += 30.0;
    }
    if app.show_settings {
        height += 462.0;
    }
    height
}

/// Render the compact capsule and optional expanded panels.
#[allow(dead_code)]
pub fn show_capsule(
    app: &mut UiAppState,
    ui: &mut egui::Ui,
    cmd_tx: &SyncSender<UiCommand>,
) -> CapsuleUiOutcome {
    show_capsule_with_before_submit(app, ui, cmd_tx, || {})
}

/// Same as [`show_capsule`], invoking `before_submit` only when a non-empty
/// input is about to be submitted while not busy (used to restore foreground
/// focus strictly before `SubmitText` enters the runtime queue).
pub fn show_capsule_with_before_submit<F: FnMut()>(
    app: &mut UiAppState,
    ui: &mut egui::Ui,
    cmd_tx: &SyncSender<UiCommand>,
    mut before_submit: F,
) -> CapsuleUiOutcome {
    show_capsule_with_before_action(app, ui, cmd_tx, move |_reason| before_submit())
}

/// Reason-aware variant of [`show_capsule_with_before_submit`]. The callback
/// runs strictly before either `SubmitText` (`"submit"`) or `ContinueTask`
/// (`"continue"`) is enqueued, so foreground restoration happens once with the
/// matching reason before the runtime can observe the command.
pub fn show_capsule_with_before_action<F: FnMut(&'static str)>(
    app: &mut UiAppState,
    ui: &mut egui::Ui,
    cmd_tx: &SyncSender<UiCommand>,
    mut before_submit: F,
) -> CapsuleUiOutcome {
    // Draggable top grip.
    let (grip_rect, grip_response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 5.0),
        egui::Sense::click_and_drag(),
    );
    if grip_response.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    ui.painter().rect_filled(
        egui::Rect::from_center_size(grip_rect.center(), egui::vec2(36.0, 3.0)),
        2.0,
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 42),
    );

    let visual = app.current_visual();
    let mut submit_now = false;
    let mut submitted = false;
    let mut hidden = false;
    let mut continued = false;
    let mut continue_clicked = false;
    let mut abort_clicked = false;
    let mut settings_clicked = false;
    let mut hide_clicked = false;
    let mut mode_to_set: Option<ExecutionMode> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let time = ui.ctx().input(|i| i.time) as f32;
        let pulse = 0.55 + 0.45 * ((time * 2.2).sin() * 0.5 + 0.5);
        let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
        let center = dot_rect.center();
        ui.painter().circle_filled(
            center,
            7.5,
            visual.color.gamma_multiply(0.18 + 0.22 * pulse),
        );
        ui.painter().circle_filled(center, 4.5, visual.color);

        egui::Frame::new()
            .fill(egui::Color32::from_rgba_unmultiplied(
                visual.color.r(),
                visual.color.g(),
                visual.color.b(),
                34,
            ))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(7, 3))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(visual.label)
                        .color(visual.color)
                        .strong()
                        .size(12.0),
                );
            });

        let input_enabled = !app.is_busy();
        let hint = if input_enabled {
            "输入指令，Enter 发送"
        } else if app.state == SessionState::Confirming {
            "等待确认…"
        } else {
            "执行中…"
        };
        let input_response = ui.add_enabled(
            input_enabled,
            egui::TextEdit::singleline(&mut app.input_text)
                .id(capsule_input_id())
                .hint_text(hint)
                .desired_width(160.0),
        );
        let ime_id = egui::Id::new(IME_COMPOSING_TEMP_ID);
        let previous_ime = ui
            .ctx()
            .data_mut(|data| data.get_temp::<bool>(ime_id).unwrap_or(false));
        let ime_composing = ui.input(|input| update_ime_composing(&input.events, previous_ime));
        ui.ctx()
            .data_mut(|data| data.insert_temp(ime_id, ime_composing));
        let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
        let has_text = !app.input_text.trim().is_empty();
        if input_enabled
            && !ime_composing
            && has_text
            && (input_response.lost_focus() || input_response.has_focus())
            && enter_pressed
        {
            submit_now = true;
        }
        let can_send = input_enabled && has_text;
        if ui
            .add_enabled(
                can_send,
                egui::Button::new(egui::RichText::new("发送").size(12.0)).corner_radius(8.0),
            )
            .clicked()
        {
            submit_now = true;
        }

        egui::Frame::new()
            .fill(egui::Color32::from_rgba_unmultiplied(255, 255, 255, 14))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::symmetric(3, 2))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for mode in [
                    ExecutionMode::Drive,
                    ExecutionMode::Ask,
                    ExecutionMode::Guide,
                ] {
                    let selected = app.mode == mode;
                    let label = egui::RichText::new(mode_short_label(mode)).size(10.0);
                    if ui.selectable_label(selected, label).clicked() {
                        mode_to_set = Some(mode);
                    }
                }
            });

        let stop = egui::Button::new(
            egui::RichText::new("停止")
                .color(egui::Color32::WHITE)
                .size(12.0)
                .strong(),
        )
        .fill(egui::Color32::from_rgb(188, 48, 48))
        .corner_radius(8.0);
        if ui.add(stop).clicked() {
            abort_clicked = true;
        }
        if ui
            .add(egui::Button::new(egui::RichText::new("⚙").size(13.0)).corner_radius(8.0))
            .on_hover_text("设置")
            .clicked()
        {
            settings_clicked = true;
        }
        if ui
            .add(egui::Button::new(egui::RichText::new("—").size(13.0)).corner_radius(8.0))
            .on_hover_text("隐藏到托盘")
            .clicked()
        {
            hide_clicked = true;
        }
    });

    if let Some(summary) = app
        .task_plan_summary
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        ui.label(
            egui::RichText::new(format!("📋 {summary}"))
                .size(10.0)
                .color(egui::Color32::from_rgb(170, 205, 245)),
        );
    }
    let show_continue = app.turn_budget_reached.is_some()
        && app.state == SessionState::Listening
        && app.pending_confirmation.is_none();
    if show_continue {
        let (completed, max_rounds) = app.turn_budget_reached.unwrap_or((0, 0));
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("已完成 {completed}/{max_rounds} 轮决策"))
                    .size(10.5)
                    .color(egui::Color32::from_rgb(255, 220, 130)),
            );
            let continue_button = egui::Button::new(
                egui::RichText::new("▶ 继续执行")
                    .strong()
                    .size(12.0)
                    .color(egui::Color32::WHITE),
            )
            .fill(egui::Color32::from_rgb(36, 120, 210))
            .corner_radius(8.0);
            if ui.add(continue_button).clicked() {
                continue_clicked = true;
            }
        });
    }
    if submit_now {
        if !app.is_busy() && !app.input_text.trim().is_empty() {
            before_submit("submit");
        }
        submitted = app.submit_current_input(cmd_tx);
        if submitted || app.input_error.is_some() {
            ui.ctx().request_repaint();
        }
    }
    if continue_clicked {
        if !app.is_busy() {
            before_submit("continue");
        }
        continued = app.continue_current_task(cmd_tx);
        if continued {
            ui.ctx().request_repaint();
        }
    }
    if abort_clicked {
        let _ = app.request_abort(cmd_tx);
    }
    if let Some(mode) = mode_to_set {
        let _ = app.switch_mode(mode, cmd_tx);
    }
    if settings_clicked {
        app.toggle_settings(ui.ctx());
    }
    if hide_clicked {
        hidden = true;
        app.capsule_visible = false;
        clear_secret_input_buffer(ui.ctx());
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    if let Some(error) = app.input_error.clone() {
        ui.label(
            egui::RichText::new(error)
                .size(11.0)
                .color(egui::Color32::from_rgb(255, 170, 110)),
        );
    }

    if app.privacy_paused {
        let reason = app.privacy_reason.clone().unwrap_or_default();
        egui::Frame::new()
            .fill(egui::Color32::from_rgba_unmultiplied(120, 82, 10, 215))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("🔒 隐私窗口暂停推流中")
                            .color(egui::Color32::from_rgb(255, 220, 130))
                            .strong()
                            .size(12.5),
                    );
                    if !reason.is_empty() {
                        ui.label(
                            egui::RichText::new(reason)
                                .size(11.0)
                                .color(egui::Color32::from_rgb(240, 220, 180)),
                        );
                    }
                });
            });
    }

    if let Some(confirmation) = app.pending_confirmation.clone() {
        let mut resolution: Option<bool> = None;
        egui::Frame::new()
            .fill(egui::Color32::from_rgba_unmultiplied(92, 22, 22, 230))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgb(230, 80, 75),
            ))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!("⚠ 高危操作确认 · {}", confirmation.tool_name))
                        .color(egui::Color32::from_rgb(255, 185, 175))
                        .strong()
                        .size(12.5),
                );
                ui.label(
                    egui::RichText::new(confirmation.summary.clone())
                        .color(egui::Color32::from_rgb(255, 230, 225))
                        .size(12.0),
                );
                ui.horizontal(|ui| {
                    let allow = egui::Button::new(
                        egui::RichText::new("允许")
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(190, 52, 48))
                    .corner_radius(8.0);
                    if ui.add(allow).clicked() {
                        resolution = Some(true);
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("拒绝")
                                    .strong()
                                    .color(egui::Color32::from_rgb(240, 235, 235)),
                            )
                            .fill(egui::Color32::from_rgb(70, 74, 90))
                            .corner_radius(8.0),
                        )
                        .clicked()
                    {
                        resolution = Some(false);
                    }
                });
            });
        if let Some(approved) = resolution {
            before_submit("confirm");
            let _ = app.resolve_confirmation(approved, cmd_tx);
        }
    }

    if let Some(error) = app.error_banner.clone() {
        let mut dismiss = false;
        egui::Frame::new()
            .fill(egui::Color32::from_rgba_unmultiplied(64, 26, 26, 220))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("错误：{error}"))
                            .color(egui::Color32::from_rgb(255, 165, 150))
                            .size(12.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("关闭").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
        if dismiss {
            app.error_banner = None;
        }
    }

    let reply_text = if !app.streaming_reply.trim().is_empty() {
        app.streaming_reply.clone()
    } else {
        app.last_assistant_reply.clone()
    };
    if !reply_text.trim().is_empty() {
        ui.separator();
        ui.horizontal(|ui| {
            let toggle_label = if app.assistant_panel_expanded {
                "▾ 最近回复"
            } else {
                "▸ 最近回复"
            };
            if ui.small_button(toggle_label).clicked() {
                app.assistant_panel_expanded = !app.assistant_panel_expanded;
            }
            if let Some(activity) = &app.tool_activity {
                let status = if activity.running {
                    "执行中"
                } else if activity.success == Some(true) {
                    "成功"
                } else {
                    "失败"
                };
                ui.label(
                    egui::RichText::new(format!("最近工具：{} · {}", activity.tool_name, status))
                        .size(11.0)
                        .color(egui::Color32::from_gray(160)),
                );
            }
        });
        if app.assistant_panel_expanded {
            egui::ScrollArea::vertical()
                .id_salt("assistant_reply_scroll")
                .max_height(108.0)
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(&reply_text)
                            .size(12.0)
                            .color(egui::Color32::from_rgb(225, 232, 242)),
                    );
                });
        }
    }

    if app.show_settings {
        ui.separator();
        settings::show_settings_panel(ui, app, cmd_tx);
    }
    CapsuleUiOutcome {
        submitted,
        hidden,
        continued,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::bridge::{demo_metrics_snapshot, preview_launch_config, MockUiBackend};
    use dive_mcp::McpServerStatus;

    #[test]
    fn status_visuals_cover_all_session_states_and_privacy() {
        let expected_labels = [
            "空闲",
            "待命中",
            "思考中",
            "执行中",
            "定位中",
            "等待确认",
            "执行中",
            "执行中",
            "已急停",
        ];
        for (state, expected) in ALL_SESSION_STATES.iter().zip(expected_labels.iter()) {
            let visual = state_visual(*state);
            assert_eq!(visual.label, *expected);
            assert_eq!(visual.color.a(), 255);
        }
        let privacy = privacy_visual();
        assert_eq!(privacy.label, "隐私暂停中");
        assert_eq!(privacy.color.a(), 255);
        assert_ne!(privacy.color, state_visual(SessionState::Idle).color);
    }

    #[test]
    fn ui_app_state_applies_all_update_kinds() {
        let mut app = UiAppState::new(preview_launch_config());
        assert_eq!(app.state, SessionState::Idle);
        assert_eq!(app.current_visual().label, "空闲");

        app.apply_update(UiUpdate::StateChanged(SessionState::Thinking));
        assert_eq!(app.state, SessionState::Thinking);
        assert_eq!(app.current_visual().label, "思考中");
        assert!(app.is_busy());

        app.apply_update(UiUpdate::AssistantDelta("你好，".to_owned()));
        app.apply_update(UiUpdate::AssistantDelta("世界".to_owned()));
        assert_eq!(app.streaming_reply, "你好，世界");
        assert_eq!(app.last_assistant_reply, "你好，世界");
        app.apply_update(UiUpdate::AssistantDone("最终回复".to_owned()));
        assert_eq!(app.last_assistant_reply, "最终回复");
        assert!(app.streaming_reply.is_empty());
        assert!(app.assistant_panel_expanded);

        app.apply_update(UiUpdate::ToolActivity {
            tool_name: "desktop_click".to_owned(),
            running: false,
            success: Some(true),
        });
        let activity = app.tool_activity.clone().expect("tool activity");
        assert_eq!(activity.tool_name, "desktop_click");
        assert!(!activity.running);
        assert_eq!(activity.success, Some(true));

        app.apply_update(UiUpdate::PrivacyPaused {
            paused: true,
            reason: "1Password".to_owned(),
        });
        assert!(app.privacy_paused);
        assert_eq!(app.privacy_reason.as_deref(), Some("1Password"));
        assert_eq!(app.current_visual().label, "隐私暂停中");
        app.apply_update(UiUpdate::PrivacyPaused {
            paused: false,
            reason: String::new(),
        });
        assert!(!app.privacy_paused);
        assert!(app.privacy_reason.is_none());

        app.apply_update(UiUpdate::ConfirmationRequested {
            action_id: 7,
            tool_name: "desktop_click".to_owned(),
            summary: "点击发送".to_owned(),
        });
        assert_eq!(app.state, SessionState::Confirming);
        assert_eq!(
            app.pending_confirmation.as_ref().map(|c| c.action_id),
            Some(7)
        );
        assert_eq!(app.current_visual().label, "等待确认");

        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        assert!(app.pending_confirmation.is_none());

        app.apply_update(UiUpdate::ErrorBanner("网络错误".to_owned()));
        assert_eq!(app.error_banner.as_deref(), Some("网络错误"));
        app.apply_update(UiUpdate::ErrorBanner("  ".to_owned()));
        assert!(app.error_banner.is_none());

        let stats = demo_metrics_snapshot();
        app.apply_update(UiUpdate::StatsSnapshot(stats.clone()));
        assert_eq!(
            app.stats.provider.requests_total,
            stats.provider.requests_total
        );

        app.apply_update(UiUpdate::McpStatuses(vec![McpServerStatus {
            name: "srv".to_owned(),
            transport: "stdio".to_owned(),
            pinned: true,
            connected: true,
            tool_count: 2,
            error: None,
        }]));
        assert_eq!(app.mcp_statuses.len(), 1);
        assert_eq!(app.mcp_statuses[0].name, "srv");

        app.apply_update(UiUpdate::ProviderSwitched {
            realtime: "deepseek_official".to_owned(),
            grounding: "deepseek_gui".to_owned(),
        });
        assert_eq!(app.active_realtime, "deepseek_official");
        assert_eq!(app.active_grounding, "deepseek_gui");
        assert_eq!(app.settings.realtime_provider, "deepseek_official");
        assert_eq!(app.settings.grounding_provider, "deepseek_gui");
    }

    #[test]
    fn execution_states_and_running_tool_activity_collapse_previous_reply() {
        let mut app = UiAppState::new(preview_launch_config());
        app.apply_update(UiUpdate::AssistantDone("上一轮回复".to_owned()));
        assert!(app.assistant_panel_expanded);

        for state in [
            SessionState::Thinking,
            SessionState::ToolRouting,
            SessionState::Grounding,
            SessionState::Acting,
            SessionState::Verifying,
        ] {
            app.assistant_panel_expanded = true;
            app.apply_update(UiUpdate::StateChanged(state));
            assert!(
                !app.assistant_panel_expanded,
                "state {state:?} should collapse previous reply"
            );
        }

        app.assistant_panel_expanded = true;
        app.apply_update(UiUpdate::ToolActivity {
            tool_name: "desktop_click".to_owned(),
            running: true,
            success: None,
        });
        assert!(!app.assistant_panel_expanded);

        // Never collapse while a new reply is actively streaming.
        app.assistant_panel_expanded = true;
        app.apply_update(UiUpdate::AssistantDelta("新回复".to_owned()));
        app.apply_update(UiUpdate::StateChanged(SessionState::Acting));
        assert!(app.assistant_panel_expanded);
        assert_eq!(app.streaming_reply, "新回复");
    }

    #[test]
    fn ui_actions_send_expected_commands_on_bounded_channel() {
        let (backend, channels) = MockUiBackend::new();
        let mut app = UiAppState::new(preview_launch_config());

        app.input_text = "帮我打开 B 站".to_owned();
        assert!(app.submit_current_input(&channels.command_tx));
        assert!(app.input_text.is_empty());
        assert_eq!(
            backend.try_recv_command(),
            Some(UiCommand::SubmitText("帮我打开 B 站".to_owned()))
        );

        // Busy state disables submission and does not enqueue.
        app.apply_update(UiUpdate::StateChanged(SessionState::Acting));
        app.input_text = "不要发送".to_owned();
        assert!(!app.submit_current_input(&channels.command_tx));
        assert!(app.input_error.is_some());
        assert_eq!(backend.try_recv_command(), None);

        // Mode switch sends SetMode and updates local mode.
        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        assert!(app.switch_mode(ExecutionMode::Ask, &channels.command_tx));
        assert_eq!(app.mode, ExecutionMode::Ask);
        assert_eq!(
            backend.try_recv_command(),
            Some(UiCommand::SetMode(ExecutionMode::Ask))
        );

        // Abort sends Abort immediately and moves to Aborted.
        assert!(app.request_abort(&channels.command_tx));
        assert_eq!(app.state, SessionState::Aborted);
        assert_eq!(backend.try_recv_command(), Some(UiCommand::Abort));

        // Confirmation resolution sends ResolveConfirmation and clears pending.
        app.apply_update(UiUpdate::ConfirmationRequested {
            action_id: 9,
            tool_name: "desktop_click".to_owned(),
            summary: "点击发送".to_owned(),
        });
        assert!(app.resolve_confirmation(true, &channels.command_tx));
        assert!(app.pending_confirmation.is_none());
        assert_eq!(
            backend.try_recv_command(),
            Some(UiCommand::ResolveConfirmation {
                action_id: 9,
                approved: true
            })
        );

        assert!(app.request_stats_refresh(&channels.command_tx));
        assert_eq!(backend.try_recv_command(), Some(UiCommand::RefreshStats));
        app.send_shutdown(&channels.command_tx);
        assert_eq!(backend.try_recv_command(), Some(UiCommand::Shutdown));
    }

    #[test]
    fn ime_composition_state_tracks_preedit_and_commit_events() {
        let preedit = egui::Event::Ime(egui::ImeEvent::Preedit("ni".to_owned()));
        assert!(update_ime_composing(&[preedit], false));
        let empty_preedit = egui::Event::Ime(egui::ImeEvent::Preedit(String::new()));
        assert!(!update_ime_composing(&[empty_preedit], true));
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned()));
        assert!(!update_ime_composing(&[commit], true));
        let disabled = egui::Event::Ime(egui::ImeEvent::Disabled);
        assert!(!update_ime_composing(&[disabled], true));
    }

    #[test]
    fn enter_key_submits_text_via_real_egui_context_after_focus_loss() {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(32);
        let mut app = UiAppState::new(preview_launch_config());
        app.input_text = "打开 B 站".to_owned();
        let ctx = egui::Context::default();
        let screen_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(580.0, 260.0));

        // Frame 1: render capsule with the input focused and text present.
        ctx.memory_mut(|memory| memory.request_focus(capsule_input_id()));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        assert!(ctx.memory(|memory| memory.has_focus(capsule_input_id())));

        // Frame 2: egui TextEdit surrenders focus on Enter, so the handler must
        // accept lost_focus() + Enter just like has_focus() + Enter.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.1),
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );

        assert_eq!(
            cmd_rx.try_recv(),
            Ok(UiCommand::SubmitText("打开 B 站".to_owned()))
        );
        assert!(app.input_text.is_empty());
    }

    #[test]
    fn before_submit_callback_runs_before_submit_text_is_enqueued() {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(32);
        let mut app = UiAppState::new(preview_launch_config());
        app.input_text = "先归还焦点".to_owned();
        let ctx = egui::Context::default();
        let screen_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(580.0, 260.0));
        ctx.memory_mut(|memory| memory.request_focus(capsule_input_id()));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        let callback_saw_empty_queue = std::cell::Cell::new(false);
        let callback_calls = std::cell::Cell::new(0u32);
        let callback_reason = std::cell::Cell::new(None::<&'static str>);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.1),
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule_with_before_action(&mut app, ui, &cmd_tx, |reason| {
                        callback_calls.set(callback_calls.get() + 1);
                        callback_reason.set(Some(reason));
                        callback_saw_empty_queue.set(cmd_rx.try_recv().is_err());
                    });
                });
            },
        );
        assert_eq!(callback_calls.get(), 1);
        assert_eq!(callback_reason.get(), Some("submit"));
        assert!(
            callback_saw_empty_queue.get(),
            "callback must run before SubmitText is queued"
        );
        assert_eq!(
            cmd_rx.try_recv(),
            Ok(UiCommand::SubmitText("先归还焦点".to_owned()))
        );
    }

    #[test]
    fn desired_height_expands_and_collapses_for_dynamic_panels() {
        let mut app = UiAppState::new(preview_launch_config());
        let base = desired_height(&app);
        assert!((base - 58.0).abs() < 0.1);
        app.privacy_paused = true;
        assert!(desired_height(&app) > base);
        app.privacy_paused = false;
        app.pending_confirmation = Some(ConfirmationView {
            action_id: 1,
            tool_name: "desktop_click".to_owned(),
            summary: "点击".to_owned(),
        });
        assert!(desired_height(&app) > base);
        app.pending_confirmation = None;
        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        app.apply_update(UiUpdate::TaskPlanUpdated(Some(
            "进度 1/2 · 测试计划".to_owned(),
        )));
        let with_plan = desired_height(&app);
        assert!((with_plan - (base + 20.0)).abs() < 0.1);
        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        assert!((desired_height(&app) - (with_plan + 30.0)).abs() < 0.1);
        app.apply_update(UiUpdate::TaskPlanUpdated(None));
        app.apply_update(UiUpdate::StateChanged(SessionState::Thinking));
        app.show_settings = true;
        assert!(desired_height(&app) > base + 400.0);
    }

    #[test]
    fn current_visual_prefers_privacy_override_even_when_confirmed() {
        let mut app = UiAppState::new(preview_launch_config());
        app.apply_update(UiUpdate::StateChanged(SessionState::Confirming));
        app.apply_update(UiUpdate::PrivacyPaused {
            paused: true,
            reason: "test".to_owned(),
        });
        assert_eq!(app.current_visual().label, "隐私暂停中");
    }
    #[test]
    fn turn_budget_and_task_plan_state_clear_rules() {
        let (backend, channels) = MockUiBackend::new();
        let mut app = UiAppState::new(preview_launch_config());
        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        app.apply_update(UiUpdate::TaskPlanUpdated(Some(
            "进度 2/4 · 排版".to_owned(),
        )));
        assert_eq!(app.task_plan_summary.as_deref(), Some("进度 2/4 · 排版"));
        app.apply_update(UiUpdate::TaskPlanUpdated(None));
        assert!(app.task_plan_summary.is_none());

        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        assert_eq!(app.turn_budget_reached, Some((25, 25)));
        assert!(app.continue_current_task(&channels.command_tx));
        assert!(app.turn_budget_reached.is_none());
        assert_eq!(backend.try_recv_command(), Some(UiCommand::ContinueTask));

        // SubmitText clears the continue button.
        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        app.input_text = "新指令".to_owned();
        assert!(app.submit_current_input(&channels.command_tx));
        assert!(app.turn_budget_reached.is_none());
        assert_eq!(
            backend.try_recv_command(),
            Some(UiCommand::SubmitText("新指令".to_owned()))
        );

        // Abort clears the continue button.
        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        assert!(app.request_abort(&channels.command_tx));
        assert!(app.turn_budget_reached.is_none());
        assert_eq!(backend.try_recv_command(), Some(UiCommand::Abort));

        // Active execution state clears the continue button.
        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        app.apply_update(UiUpdate::StateChanged(SessionState::Thinking));
        assert!(app.turn_budget_reached.is_none());

        // Provider switch clears both the continue button and any stale plan summary.
        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        app.apply_update(UiUpdate::TaskPlanUpdated(Some(
            "进度 1/3 · 旧任务".to_owned(),
        )));
        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        app.apply_update(UiUpdate::ProviderSwitched {
            realtime: "deepseek_official".to_owned(),
            grounding: "deepseek_gui".to_owned(),
        });
        assert!(app.turn_budget_reached.is_none());
        assert!(
            app.task_plan_summary.is_none(),
            "provider switch must clear stale task plan summary"
        );
    }

    fn find_text_center(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(text) if text.galley.text().contains(needle) => {
                Some(text.visual_bounding_rect().center())
            }
            egui::epaint::Shape::Vec(shapes) => shapes
                .iter()
                .find_map(|shape| find_text_center(shape, needle)),
            _ => None,
        }
    }

    #[test]
    fn turn_budget_continue_button_renders_clicks_and_clears_task_plan_renders() {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(32);
        let mut app = UiAppState::new(preview_launch_config());
        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        app.apply_update(UiUpdate::TaskPlanUpdated(Some(
            "进度 2/4 · 切换设计主题配色".to_owned(),
        )));
        app.apply_update(UiUpdate::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        });
        let ctx = egui::Context::default();
        let screen_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(580.0, 180.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        let mut continue_center = None;
        let mut saw_plan = false;
        for clipped in &output.shapes {
            if find_text_center(&clipped.shape, "继续执行").is_some() {
                continue_center = find_text_center(&clipped.shape, "继续执行");
            }
            if find_text_center(&clipped.shape, "进度 2/4 · 切换设计主题配色").is_some()
            {
                saw_plan = true;
            }
        }
        assert!(saw_plan, "task plan summary must render in compact capsule");
        let center = continue_center.expect("continue button text should render");

        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.05),
                events: vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        let callback_calls = std::cell::Cell::new(0u32);
        let callback_saw_empty_queue = std::cell::Cell::new(false);
        let callback_reason = std::cell::Cell::new(None::<&'static str>);
        let mut outcome = CapsuleUiOutcome::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.1),
                events: vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    outcome = show_capsule_with_before_action(&mut app, ui, &cmd_tx, |reason| {
                        callback_calls.set(callback_calls.get() + 1);
                        callback_reason.set(Some(reason));
                        callback_saw_empty_queue.set(cmd_rx.try_recv().is_err());
                    });
                });
            },
        );
        assert!(
            outcome.continued,
            "continue click must set outcome.continued"
        );
        assert_eq!(callback_calls.get(), 1);
        assert_eq!(
            callback_reason.get(),
            Some("continue"),
            "continue button must restore foreground focus once with reason continue"
        );
        assert!(callback_saw_empty_queue.get());
        assert!(app.turn_budget_reached.is_none());
        assert_eq!(cmd_rx.try_recv(), Ok(UiCommand::ContinueTask));

        // Clearing the task plan removes the rendered progress line.
        app.apply_update(UiUpdate::TaskPlanUpdated(None));
        let cleared = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.15),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        assert!(!cleared.shapes.iter().any(|clipped| {
            find_text_center(&clipped.shape, "进度 2/4 · 切换设计主题配色").is_some()
        }));
    }
    #[test]
    fn confirmation_allow_click_restores_focus_before_resolve_confirmation_enqueue() {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(32);
        let mut app = UiAppState::new(preview_launch_config());
        app.apply_update(UiUpdate::StateChanged(SessionState::Listening));
        app.apply_update(UiUpdate::ConfirmationRequested {
            action_id: 42,
            tool_name: "desktop_click".to_owned(),
            summary: "点击删除".to_owned(),
        });
        assert_eq!(app.state, SessionState::Confirming);
        assert!(app.pending_confirmation.is_some());
        let ctx = egui::Context::default();
        let screen_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(580.0, 220.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        let allow_center = output
            .shapes
            .iter()
            .find_map(|clipped| find_text_center(&clipped.shape, "允许"))
            .expect("allow confirmation button should render");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.05),
                events: vec![
                    egui::Event::PointerMoved(allow_center),
                    egui::Event::PointerButton {
                        pos: allow_center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule(&mut app, ui, &cmd_tx);
                });
            },
        );
        let callback_calls = std::cell::Cell::new(0u32);
        let callback_reason = std::cell::Cell::new(None::<&'static str>);
        let callback_saw_empty_queue = std::cell::Cell::new(false);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.1),
                events: vec![
                    egui::Event::PointerMoved(allow_center),
                    egui::Event::PointerButton {
                        pos: allow_center,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show_capsule_with_before_action(&mut app, ui, &cmd_tx, |reason| {
                        callback_calls.set(callback_calls.get() + 1);
                        callback_reason.set(Some(reason));
                        callback_saw_empty_queue.set(cmd_rx.try_recv().is_err());
                    });
                });
            },
        );
        assert_eq!(callback_calls.get(), 1);
        assert_eq!(callback_reason.get(), Some("confirm"));
        assert!(
            callback_saw_empty_queue.get(),
            "focus restore must run before ResolveConfirmation is queued"
        );
        assert_eq!(
            cmd_rx.try_recv(),
            Ok(UiCommand::ResolveConfirmation {
                action_id: 42,
                approved: true
            })
        );
        assert!(app.pending_confirmation.is_none());
    }
}
