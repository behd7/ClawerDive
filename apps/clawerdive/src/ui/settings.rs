//! Settings panel state and egui rendering: providers/DPAPI keys, MCP status,
//! and live metrics.

use std::path::PathBuf;
use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use dive_core::state::SessionState;
use dive_windows::{EncryptedSecretVault, SecretProtector};
use eframe::egui;

use crate::ui::bridge::{send_ui_command, UiCommand, UiLaunchConfig};
use crate::ui::capsule::UiAppState;

#[cfg(target_os = "windows")]
fn platform_protector() -> Arc<dyn SecretProtector> {
    Arc::new(dive_windows::Win32DpapiProtector::new())
}

#[cfg(not(target_os = "windows"))]
fn platform_protector() -> Arc<dyn SecretProtector> {
    Arc::new(UnsupportedProtector)
}

#[cfg(not(target_os = "windows"))]
struct UnsupportedProtector;

#[cfg(not(target_os = "windows"))]
impl SecretProtector for UnsupportedProtector {
    fn protect(&self, _plaintext: &[u8]) -> Result<Vec<u8>, dive_windows::WindowsError> {
        Err(dive_windows::WindowsError::Unsupported(
            "DPAPI is only available on Windows".to_owned(),
        ))
    }

    fn unprotect(&self, _ciphertext: &[u8]) -> Result<Vec<u8>, dive_windows::WindowsError> {
        Err(dive_windows::WindowsError::Unsupported(
            "DPAPI is only available on Windows".to_owned(),
        ))
    }
}

/// Settings tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    ModelsAndKeys,
    Mcp,
    Stats,
}

impl SettingsTab {
    pub const ALL: [Self; 3] = [Self::ModelsAndKeys, Self::Mcp, Self::Stats];

    pub fn label(self) -> &'static str {
        match self {
            Self::ModelsAndKeys => "模型与密钥",
            Self::Mcp => "MCP 扩展",
            Self::Stats => "运行监控",
        }
    }
}

/// Current effective provider status shown at the top of the models tab.
pub fn current_provider_status_line(
    active_realtime: &str,
    active_grounding: &str,
    state: SessionState,
) -> String {
    let suffix = if state == SessionState::Idle {
        "（未连接）"
    } else {
        ""
    };
    format!("当前生效：Realtime={active_realtime} / Grounding={active_grounding}{suffix}")
}

/// Convert a microsecond metrics value to milliseconds for UI display.
pub fn capture_us_to_ms(us: f64) -> f64 {
    us / 1000.0
}

/// Non-sensitive settings UI state. Never stores API-key plaintext.
#[derive(Debug, Clone)]
pub struct SettingsState {
    pub active_tab: SettingsTab,
    pub realtime_provider: String,
    pub grounding_provider: String,
    pub key_name_input: String,
    pub stored_keys: Vec<String>,
    pub vault_path: Option<PathBuf>,
    pub vault_error: Option<String>,
    pub vault_notice: Option<String>,
}

impl SettingsState {
    /// Initialize from launch config and load only stored key names.
    pub fn new(config: &UiLaunchConfig) -> Self {
        let mut state = Self {
            active_tab: SettingsTab::ModelsAndKeys,
            realtime_provider: config.active_realtime.clone(),
            grounding_provider: config.active_grounding.clone(),
            key_name_input: String::new(),
            stored_keys: Vec::new(),
            vault_path: config.secret_vault_path.clone(),
            vault_error: None,
            vault_notice: None,
        };
        state.refresh_keys();
        state
    }

    fn open_vault(&self) -> Option<EncryptedSecretVault> {
        let path = self.vault_path.clone()?;
        Some(EncryptedSecretVault::new(path, platform_protector()))
    }

    /// Reload stored key names (never values) from the vault.
    pub fn refresh_keys(&mut self) {
        let Some(vault) = self.open_vault() else {
            self.stored_keys.clear();
            self.vault_error = Some("未找到可用的密钥库路径（%APPDATA% 不可用）".to_owned());
            return;
        };
        self.refresh_keys_from_vault(&vault);
    }

    fn refresh_keys_from_vault(&mut self, vault: &EncryptedSecretVault) {
        match vault.list_keys() {
            Ok(keys) => {
                self.stored_keys = keys;
                self.vault_error = None;
            }
            Err(error) => {
                self.stored_keys.clear();
                self.vault_error = Some(format!("读取密钥库失败: {error}"));
            }
        }
    }

    /// Encrypt and save a secret through the configured DPAPI vault.
    pub fn save_secret(&mut self, key_name: &str, secret: &str) -> Result<(), String> {
        let Some(vault) = self.open_vault() else {
            let message = "未找到可用的密钥库路径（%APPDATA% 不可用）".to_owned();
            self.vault_error = Some(message.clone());
            return Err(message);
        };
        self.save_secret_with_vault(&vault, key_name, secret)
    }

    /// Testable/injectable save path: writes to an explicit vault and keeps
    /// only key names and non-sensitive notices in UI state.
    pub fn save_secret_with_vault(
        &mut self,
        vault: &EncryptedSecretVault,
        key_name: &str,
        secret: &str,
    ) -> Result<(), String> {
        let name = key_name.trim();
        if name.is_empty() {
            return Err("请输入 Key 名称".to_owned());
        }
        if secret.is_empty() {
            return Err("请输入密钥内容".to_owned());
        }
        vault
            .set(name, secret)
            .map_err(|error| format!("加密保存失败: {error}"))?;
        self.refresh_keys_from_vault(vault);
        self.vault_notice = Some(format!("已通过 DPAPI 加密保存密钥 `{name}`"));
        self.vault_error = None;
        Ok(())
    }

    /// Delete a secret by name from the configured vault.
    pub fn delete_secret(&mut self, key_name: &str) -> Result<bool, String> {
        let Some(vault) = self.open_vault() else {
            let message = "未找到可用的密钥库路径（%APPDATA% 不可用）".to_owned();
            self.vault_error = Some(message.clone());
            return Err(message);
        };
        self.delete_secret_with_vault(&vault, key_name)
    }

    /// Injectable delete path for tests.
    pub fn delete_secret_with_vault(
        &mut self,
        vault: &EncryptedSecretVault,
        key_name: &str,
    ) -> Result<bool, String> {
        let removed = vault
            .remove(key_name)
            .map_err(|error| format!("删除密钥失败: {error}"))?;
        self.refresh_keys_from_vault(vault);
        if removed {
            self.vault_notice = Some(format!("已删除密钥 `{key_name}`"));
            self.vault_error = None;
        }
        Ok(removed)
    }

    /// Keep selection in sync with runtime updates.
    pub fn apply_provider_switched(&mut self, realtime: &str, grounding: &str) {
        if !realtime.trim().is_empty() {
            self.realtime_provider = realtime.to_owned();
        }
        if !grounding.trim().is_empty() {
            self.grounding_provider = grounding.to_owned();
        }
    }
}

const SECRET_INPUT_TEMP_ID: &str = "clawerdive_secret_input_temp";

fn secret_input_id() -> egui::Id {
    egui::Id::new(SECRET_INPUT_TEMP_ID)
}

/// Clear the transient password field buffer from egui memory.
pub fn clear_secret_input_buffer(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.insert_temp(secret_input_id(), String::new());
    });
}

/// Render the settings tabs inside the expanded capsule window.
pub fn show_settings_panel(
    ui: &mut egui::Ui,
    app: &mut UiAppState,
    cmd_tx: &SyncSender<UiCommand>,
) {
    ui.horizontal(|ui| {
        for tab in SettingsTab::ALL {
            if ui
                .selectable_label(app.settings.active_tab == tab, tab.label())
                .clicked()
            {
                app.settings.active_tab = tab;
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("收起设置").clicked() {
                app.show_settings = false;
                clear_secret_input_buffer(ui.ctx());
            }
        });
    });
    ui.separator();
    match app.settings.active_tab {
        SettingsTab::ModelsAndKeys => show_models_and_keys(ui, app, cmd_tx),
        SettingsTab::Mcp => show_mcp_statuses(ui, app),
        SettingsTab::Stats => show_stats(ui, app, cmd_tx),
    }
    ui.separator();
    let hotkey_color = if app.hotkey_registered {
        egui::Color32::from_rgb(80, 220, 160)
    } else {
        egui::Color32::from_rgb(255, 180, 80)
    };
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("全局热键：{}", app.hotkey_status))
                .size(11.0)
                .color(hotkey_color),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "模式：{} · 高风险确认：{}",
                    app.mode.as_str(),
                    if app.confirm_high_risk {
                        "开启"
                    } else {
                        "关闭"
                    }
                ))
                .size(11.0)
                .color(egui::Color32::from_gray(150)),
            );
        });
    });
}

fn show_models_and_keys(ui: &mut egui::Ui, app: &mut UiAppState, cmd_tx: &SyncSender<UiCommand>) {
    let status_line =
        current_provider_status_line(&app.active_realtime, &app.active_grounding, app.state);
    ui.label(
        egui::RichText::new(status_line)
            .strong()
            .size(12.0)
            .color(egui::Color32::from_rgb(130, 220, 255)),
    );
    let mut provider_switch: Option<UiCommand> = None;
    {
        let settings = &mut app.settings;
        ui.horizontal(|ui| {
            ui.label("Realtime Provider");
            egui::ComboBox::from_id_salt("realtime_provider_combo")
                .selected_text(settings.realtime_provider.clone())
                .width(210.0)
                .show_ui(ui, |ui| {
                    for provider in &app.available_realtime {
                        ui.selectable_value(
                            &mut settings.realtime_provider,
                            provider.clone(),
                            provider,
                        );
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.label("Grounding Provider");
            egui::ComboBox::from_id_salt("grounding_provider_combo")
                .selected_text(settings.grounding_provider.clone())
                .width(210.0)
                .show_ui(ui, |ui| {
                    for provider in &app.available_grounding {
                        ui.selectable_value(
                            &mut settings.grounding_provider,
                            provider.clone(),
                            provider,
                        );
                    }
                });
        });
        ui.horizontal(|ui| {
            if ui.button("应用 / 重新连接").clicked() {
                provider_switch = Some(UiCommand::SwitchProvider {
                    realtime: Some(settings.realtime_provider.clone()),
                    grounding: Some(settings.grounding_provider.clone()),
                });
            }
            ui.label(
                egui::RichText::new("切换 Provider 或保存新密钥后点击重连")
                    .size(11.0)
                    .color(egui::Color32::from_gray(150)),
            );
        });
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("DPAPI 密钥管理")
                .strong()
                .color(egui::Color32::from_rgb(120, 220, 255)),
        );
        let display_path = settings
            .vault_path
            .clone()
            .or_else(|| app.secret_vault_path.clone());
        if let Some(path) = &display_path {
            ui.label(
                egui::RichText::new(format!("密钥库：{}", path.display()))
                    .size(11.0)
                    .color(egui::Color32::from_gray(140)),
            );
        } else {
            ui.label(
                egui::RichText::new("未找到 %APPDATA% 密钥库路径")
                    .size(11.0)
                    .color(egui::Color32::from_rgb(255, 160, 90)),
            );
        }
        ui.horizontal(|ui| {
            ui.label("Key 名称");
            ui.add(
                egui::TextEdit::singleline(&mut settings.key_name_input)
                    .hint_text("OPENCODE_API_KEY / DASHSCOPE_API_KEY")
                    .desired_width(280.0),
            );
        });

        let secret_id = secret_input_id();
        let mut secret_input = ui
            .ctx()
            .data_mut(|data| data.get_temp::<String>(secret_id).unwrap_or_default());
        ui.horizontal(|ui| {
            ui.label("密钥值  ");
            ui.add(
                egui::TextEdit::singleline(&mut secret_input)
                    .password(true)
                    .hint_text("输入 API Key（不回显、不存入状态）")
                    .desired_width(280.0),
            );
        });
        let mut save_clicked = false;
        let mut clear_buffer = false;
        ui.horizontal(|ui| {
            let can_save = settings.vault_path.is_some()
                && !settings.key_name_input.trim().is_empty()
                && !secret_input.is_empty();
            if ui
                .add_enabled(can_save, egui::Button::new("加密保存到 DPAPI"))
                .clicked()
            {
                save_clicked = true;
            }
            if ui.button("刷新密钥列表").clicked() {
                settings.refresh_keys();
            }
        });
        if save_clicked {
            let key_name = settings.key_name_input.trim().to_owned();
            match settings.save_secret(&key_name, &secret_input) {
                Ok(()) => {
                    settings.key_name_input.clear();
                    secret_input = String::new();
                    clear_buffer = true;
                }
                Err(error) => {
                    settings.vault_error = Some(error);
                }
            }
        }
        if clear_buffer {
            ui.ctx().data_mut(|data| {
                data.insert_temp(secret_id, String::new());
            });
        } else {
            ui.ctx().data_mut(|data| {
                data.insert_temp(secret_id, secret_input.clone());
            });
        }
        if let Some(error) = &settings.vault_error {
            ui.label(
                egui::RichText::new(error)
                    .size(12.0)
                    .color(egui::Color32::from_rgb(255, 120, 110)),
            );
        } else if let Some(notice) = &settings.vault_notice {
            ui.label(
                egui::RichText::new(notice)
                    .size(12.0)
                    .color(egui::Color32::from_rgb(100, 220, 160)),
            );
        }
        ui.label("已保存的 Key 名称（仅显示名称）：");
        if settings.stored_keys.is_empty() {
            ui.weak("尚未保存任何密钥");
        } else {
            let keys = settings.stored_keys.clone();
            egui::ScrollArea::vertical()
                .id_salt("stored_keys_scroll")
                .max_height(86.0)
                .show(ui, |ui| {
                    for key in keys {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(&key)
                                    .monospace()
                                    .color(egui::Color32::from_rgb(180, 230, 255)),
                            );
                            if ui.small_button("删除").clicked() {
                                if let Err(error) = settings.delete_secret(&key) {
                                    settings.vault_error = Some(error);
                                }
                            }
                        });
                    }
                });
        }
    }
    if let Some(command) = provider_switch {
        if let Err(error) = send_ui_command(cmd_tx, command) {
            app.error_banner = Some(error);
        }
    }
}

fn show_mcp_statuses(ui: &mut egui::Ui, app: &UiAppState) {
    ui.label(
        egui::RichText::new("MCP Server 状态")
            .strong()
            .color(egui::Color32::from_rgb(120, 220, 255)),
    );
    if app.mcp_statuses.is_empty() {
        ui.label("尚未配置 MCP Server。");
        ui.label(
            egui::RichText::new(
                "配置文件路径：./mcp_servers.local.json、%APPDATA%\\ClawerDive\\mcp_servers.json、./mcp_servers.json",
            )
            .size(11.0)
            .color(egui::Color32::from_gray(150)),
        );
        return;
    }
    egui::ScrollArea::vertical()
        .max_height(220.0)
        .show(ui, |ui| {
            for status in &app.mcp_statuses {
                egui::Frame::new()
                    .fill(egui::Color32::from_rgba_unmultiplied(34, 38, 52, 190))
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let color = if status.connected {
                                egui::Color32::from_rgb(70, 220, 150)
                            } else {
                                egui::Color32::from_rgb(245, 90, 85)
                            };
                            let (rect, _) = ui
                                .allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, color);
                            ui.label(egui::RichText::new(&status.name).strong());
                            ui.label(
                                egui::RichText::new(&status.transport)
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(160)),
                            );
                            if status.pinned {
                                ui.label(
                                    egui::RichText::new("pinned")
                                        .size(10.0)
                                        .color(egui::Color32::from_rgb(130, 200, 255)),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} 个工具",
                                            status.tool_count
                                        ))
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(170)),
                                    );
                                },
                            );
                        });
                        if let Some(error) = &status.error {
                            ui.label(
                                egui::RichText::new(format!("错误：{error}"))
                                    .size(11.0)
                                    .color(egui::Color32::from_rgb(255, 140, 120)),
                            );
                        }
                    });
                ui.add_space(4.0);
            }
        });
}

fn show_stats(ui: &mut egui::Ui, app: &mut UiAppState, cmd_tx: &SyncSender<UiCommand>) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("运行监控")
                .strong()
                .color(egui::Color32::from_rgb(120, 220, 255)),
        );
        if ui.small_button("刷新统计").clicked() {
            let _ = app.request_stats_refresh(cmd_tx);
        }
    });
    let stats = &app.stats;
    let cache_hit_rate = if stats.provider.prompt_tokens > 0 {
        stats.provider.cached_tokens as f64 / stats.provider.prompt_tokens as f64 * 100.0
    } else {
        0.0
    };
    let capture_backend = stats.capture.backend.as_deref().unwrap_or("未采集");
    egui::ScrollArea::vertical()
        .max_height(230.0)
        .show(ui, |ui| {
            egui::Grid::new("settings_stats_grid")
                .num_columns(2)
                .striped(true)
                .spacing([16.0, 6.0])
                .show(ui, |ui| {
                    ui.label("总请求数");
                    ui.label(format!("{}", stats.provider.requests_total));
                    ui.end_row();

                    ui.label("平均 LLM 延迟");
                    ui.label(format!(
                        "{:.1} ms（TTFT {:.1} ms / p95 {:.1} ms）",
                        stats.provider.request_ms.avg,
                        stats.provider.ttft_ms.avg,
                        stats.provider.request_ms.p95
                    ));
                    ui.end_row();

                    ui.label("Token 用量");
                    ui.label(format!(
                        "总 {} / 提示 {} / 生成 {}",
                        stats.provider.total_tokens,
                        stats.provider.prompt_tokens,
                        stats.provider.completion_tokens
                    ));
                    ui.end_row();

                    ui.label("缓存命中率");
                    ui.label(format!("{:.1}%", cache_hit_rate));
                    ui.end_row();

                    ui.label("L1 / L2 / 兜底定位");
                    ui.label(format!(
                        "L1 {}（exact {} + contains {}）/ L2 {} / 兜底 {}",
                        stats.localization_uia.uia_exact + stats.localization_uia.uia_contains,
                        stats.localization_uia.uia_exact,
                        stats.localization_uia.uia_contains,
                        stats.localization_uia.grounding_l2,
                        stats.localization_uia.approx_xy_fallback
                    ));
                    ui.end_row();

                    ui.label("L1.5 本地 OCR");
                    ui.label(format!(
                        "命中 {} / 调用 {}（均 {:.0} ms）",
                        stats.localization_uia.ocr_l15,
                        stats.localization_uia.ocr_calls,
                        stats.localization_uia.ocr_elapsed_ms.avg
                    ));
                    ui.end_row();

                    ui.label("抓屏后端与编码");
                    ui.label(format!(
                        "{} / resize avg {:.1} ms / encode avg {:.1} ms / 推帧 {} / 丢帧 {}",
                        capture_backend,
                        capture_us_to_ms(stats.capture.resize_us.avg),
                        capture_us_to_ms(stats.capture.encode_us.avg),
                        stats.capture.pushed_frames,
                        stats.capture.dropped_frames
                    ));
                    ui.end_row();

                    ui.label("Overlay 隐私排除");
                    ui.label(if app.overlay_capture_excluded {
                        "已排除捕获（WDA_EXCLUDEFROMCAPTURE）"
                    } else {
                        "未排除/未启用"
                    });
                    ui.end_row();

                    ui.label("模式 / 热键");
                    ui.label(format!(
                        "{} / {}",
                        app.mode.as_str(),
                        if app.hotkey_registered {
                            "已注册"
                        } else {
                            "未注册"
                        }
                    ));
                    ui.end_row();
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::bridge::{demo_metrics_snapshot, preview_launch_config};
    use crate::ui::capsule::UiAppState;
    use dive_windows::WindowsError;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestProtector;

    impl SecretProtector for TestProtector {
        fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, WindowsError> {
            Ok(plaintext.iter().map(|byte| byte ^ 0x5A).collect())
        }

        fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, WindowsError> {
            Ok(ciphertext.iter().map(|byte| byte ^ 0x5A).collect())
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "clawerdive-ui-settings-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn settings_state_never_stores_or_debugs_plaintext_secret() {
        let dir = temp_dir("mock");
        let path = dir.join("nested").join("secrets.json");
        let secret = "sk-ui-test-secret-plain-中文";
        let vault = EncryptedSecretVault::new(&path, Arc::new(TestProtector));
        let mut config = preview_launch_config();
        config.secret_vault_path = Some(path.clone());
        let mut state = SettingsState::new(&config);
        assert!(state.stored_keys.is_empty());

        state
            .save_secret_with_vault(&vault, "OPENCODE_API_KEY", secret)
            .expect("save secret");
        assert_eq!(
            vault.get("OPENCODE_API_KEY").expect("vault get"),
            Some(secret.to_owned())
        );
        assert_eq!(state.stored_keys, vec!["OPENCODE_API_KEY".to_owned()]);
        let debug = format!("{state:?}");
        assert!(!debug.contains(secret));
        assert!(!debug.contains("sk-ui-test-secret"));
        assert!(!state.vault_notice.as_deref().unwrap_or("").contains(secret));

        let raw = fs::read_to_string(&path).expect("read vault file");
        assert!(!raw.contains(secret));

        assert!(state
            .delete_secret_with_vault(&vault, "OPENCODE_API_KEY")
            .expect("delete secret"));
        assert!(state.stored_keys.is_empty());
        assert_eq!(vault.get("OPENCODE_API_KEY").expect("get deleted"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_state_rejects_empty_key_name_and_secret() {
        let dir = temp_dir("validation");
        let path = dir.join("secrets.json");
        let vault = EncryptedSecretVault::new(&path, Arc::new(TestProtector));
        let mut config = preview_launch_config();
        config.secret_vault_path = Some(path);
        let mut state = SettingsState::new(&config);
        assert!(state
            .save_secret_with_vault(&vault, "  ", "secret")
            .is_err());
        assert!(state.save_secret_with_vault(&vault, "KEY", "  ").is_err());
        assert!(state.save_secret_with_vault(&vault, "KEY", "").is_err());
        assert!(state
            .save_secret_with_vault(&vault, "KEY", "sk-valid")
            .is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_us_to_ms_converts_microseconds_to_milliseconds() {
        assert!((capture_us_to_ms(2100.0) - 2.1).abs() < 1e-9);
        assert!((capture_us_to_ms(6800.0) - 6.8).abs() < 1e-9);
        assert!((capture_us_to_ms(9100.0) - 9.1).abs() < 1e-9);
        assert_eq!(capture_us_to_ms(0.0), 0.0);
        let stats = demo_metrics_snapshot();
        assert!((capture_us_to_ms(stats.capture.resize_us.avg) - 2.1).abs() < 1e-9);
        assert!((capture_us_to_ms(stats.capture.encode_us.avg) - 6.8).abs() < 1e-9);
    }

    #[test]
    fn settings_tabs_labels_and_provider_sync_are_complete() {
        let labels: Vec<&str> = SettingsTab::ALL.iter().map(|tab| tab.label()).collect();
        assert_eq!(labels, vec!["模型与密钥", "MCP 扩展", "运行监控"]);

        let mut config = preview_launch_config();
        config.active_realtime = "deepseek_official".to_owned();
        config.active_grounding = "deepseek_gui".to_owned();
        let mut state = SettingsState::new(&config);
        state.apply_provider_switched("opencode_go", "opencode_gui");
        assert_eq!(state.realtime_provider, "opencode_go");
        assert_eq!(state.grounding_provider, "opencode_gui");
        assert_eq!(
            current_provider_status_line("opencode_go", "opencode_gui", SessionState::Idle),
            "当前生效：Realtime=opencode_go / Grounding=opencode_gui（未连接）"
        );
        assert_eq!(
            current_provider_status_line("opencode_go", "opencode_gui", SessionState::Listening),
            "当前生效：Realtime=opencode_go / Grounding=opencode_gui"
        );
    }

    #[test]
    fn ui_app_state_rendering_data_keeps_settings_secret_free() {
        let config = preview_launch_config();
        let mut app = UiAppState::new(config);
        app.stats = demo_metrics_snapshot();
        assert!(app.settings.stored_keys.is_empty());
        let debug = format!("{:?}", app.settings);
        assert!(!debug.contains("sk-"));
        let _ = &app.mcp_statuses;
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn real_dpapi_vault_never_writes_plaintext_through_ui_layer() {
        let dir = temp_dir("win32");
        let path = dir.join("secrets.json");
        let secret = "sk-real-dpapi-ui-secret-中文";
        let mut config = preview_launch_config();
        config.secret_vault_path = Some(path.clone());
        let mut state = SettingsState::new(&config);
        state
            .save_secret("DEEPSEEK_API_KEY", secret)
            .expect("save via real DPAPI vault");
        let raw = fs::read_to_string(&path).expect("read vault file");
        assert!(!raw.contains(secret));
        assert_eq!(state.stored_keys, vec!["DEEPSEEK_API_KEY".to_owned()]);
        let debug = format!("{state:?}");
        assert!(!debug.contains(secret));
        let vault =
            EncryptedSecretVault::new(&path, Arc::new(dive_windows::Win32DpapiProtector::new()));
        assert_eq!(
            vault.get("DEEPSEEK_API_KEY").expect("get"),
            Some(secret.to_owned())
        );
        assert!(state
            .delete_secret("DEEPSEEK_API_KEY")
            .expect("delete via real DPAPI vault"));
        let _ = fs::remove_dir_all(&dir);
    }
}
