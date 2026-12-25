//! Programmatic tray icon, context menu and non-blocking tray action polling.

use dive_core::config::ExecutionMode;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::ui::bridge::mode_display_name;

/// Tray icon dimensions in pixels.
pub const TRAY_ICON_SIZE: u32 = 32;

const ID_TOGGLE_CAPSULE: &str = "clawerdive.toggle_capsule";
const ID_OPEN_SETTINGS: &str = "clawerdive.open_settings";
const ID_MODE_DRIVE: &str = "clawerdive.mode.drive";
const ID_MODE_ASK: &str = "clawerdive.mode.ask";
const ID_MODE_GUIDE: &str = "clawerdive.mode.guide";
const ID_EMERGENCY_STOP: &str = "clawerdive.stop";
const ID_QUIT: &str = "clawerdive.quit";

/// Actions produced by the tray context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleCapsule,
    OpenSettings,
    SetMode(ExecutionMode),
    EmergencyStop,
    Quit,
}

/// Stable menu item IDs for each tray action.
#[derive(Debug, Clone)]
pub struct TrayMenuIds {
    pub toggle_capsule: MenuId,
    pub open_settings: MenuId,
    pub mode_drive: MenuId,
    pub mode_ask: MenuId,
    pub mode_guide: MenuId,
    pub emergency_stop: MenuId,
    pub quit: MenuId,
}

impl TrayMenuIds {
    fn new() -> Self {
        Self {
            toggle_capsule: MenuId::new(ID_TOGGLE_CAPSULE),
            open_settings: MenuId::new(ID_OPEN_SETTINGS),
            mode_drive: MenuId::new(ID_MODE_DRIVE),
            mode_ask: MenuId::new(ID_MODE_ASK),
            mode_guide: MenuId::new(ID_MODE_GUIDE),
            emergency_stop: MenuId::new(ID_EMERGENCY_STOP),
            quit: MenuId::new(ID_QUIT),
        }
    }
}

/// Generate a 32x32 RGBA tray icon: deep-blue disc, cyan diving ripples and
/// a bright centre point. No external image assets are required.
pub fn generate_tray_icon_rgba() -> Vec<u8> {
    let width = TRAY_ICON_SIZE;
    let height = TRAY_ICON_SIZE;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let center = (TRAY_ICON_SIZE as f32 - 1.0) / 2.0;
    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            let edge = (15.2 - distance).clamp(0.0, 1.0);
            if edge <= 0.0 {
                continue;
            }
            let t = (distance / 15.2).clamp(0.0, 1.0);
            let mut r = 10.0 + 10.0 * (1.0 - t);
            let mut g = 26.0 + 28.0 * (1.0 - t);
            let mut b = 68.0 + 52.0 * (1.0 - t);

            let outer_ripple = (1.0 - ((distance - 11.0).abs() / 1.15)).clamp(0.0, 1.0);
            let inner_ripple = (1.0 - ((distance - 7.4).abs() / 1.25)).clamp(0.0, 1.0);
            let ripple = (outer_ripple * 0.85).max(inner_ripple * 0.65);
            r = r + (30.0 - r) * ripple;
            g = g + (220.0 - g) * ripple;
            b = b + (242.0 - b) * ripple;

            let dot = (1.0 - distance / 3.4).clamp(0.0, 1.0);
            r = r + (150.0 - r) * dot;
            g = g + (246.0 - g) * dot;
            b = b + (255.0 - b) * dot;

            let alpha = (edge * 255.0).clamp(0.0, 255.0) as u8;
            let index = ((y * width + x) * 4) as usize;
            rgba[index] = r.clamp(0.0, 255.0) as u8;
            rgba[index + 1] = g.clamp(0.0, 255.0) as u8;
            rgba[index + 2] = b.clamp(0.0, 255.0) as u8;
            rgba[index + 3] = alpha;
        }
    }
    rgba
}

/// Create the embedded 32x32 RGBA tray icon.
pub fn build_embedded_tray_icon() -> Result<Icon, String> {
    let rgba = generate_tray_icon_rgba();
    Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|error| format!("无法创建托盘图标: {error}"))
}

/// System tray icon + menu handle. Dropping it removes the tray icon.
pub struct TrayHandle {
    _tray_icon: TrayIcon,
    ids: TrayMenuIds,
}

impl TrayHandle {
    /// Create the tray icon and its context menu.
    pub fn new() -> Result<Self, String> {
        let ids = TrayMenuIds::new();
        let menu = Menu::new();
        let toggle = MenuItem::with_id(
            ids.toggle_capsule.clone(),
            "显示 / 隐藏悬浮胶囊",
            true,
            None,
        );
        let settings = MenuItem::with_id(ids.open_settings.clone(), "打开设置面板", true, None);
        let mode_drive = MenuItem::with_id(
            ids.mode_drive.clone(),
            format!("模式：{}", mode_display_name(ExecutionMode::Drive)),
            true,
            None,
        );
        let mode_ask = MenuItem::with_id(
            ids.mode_ask.clone(),
            format!("模式：{}", mode_display_name(ExecutionMode::Ask)),
            true,
            None,
        );
        let mode_guide = MenuItem::with_id(
            ids.mode_guide.clone(),
            format!("模式：{}", mode_display_name(ExecutionMode::Guide)),
            true,
            None,
        );
        let stop = MenuItem::with_id(ids.emergency_stop.clone(), "一键急停 (Stop)", true, None);
        let quit = MenuItem::with_id(ids.quit.clone(), "退出 ClawerDive", true, None);
        let separator_a = PredefinedMenuItem::separator();
        let separator_b = PredefinedMenuItem::separator();
        for item in [
            &toggle as &dyn tray_icon::menu::IsMenuItem,
            &settings,
            &separator_a,
            &mode_drive,
            &mode_ask,
            &mode_guide,
            &separator_b,
            &stop,
            &quit,
        ] {
            menu.append(item)
                .map_err(|error| format!("构建托盘菜单失败: {error}"))?;
        }
        let icon = build_embedded_tray_icon()?;
        let tray_icon = TrayIconBuilder::new()
            .with_tooltip("ClawerDive 桌面助手")
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .build()
            .map_err(|error| format!("创建系统托盘失败: {error}"))?;
        Ok(Self {
            _tray_icon: tray_icon,
            ids,
        })
    }

    /// Menu item IDs for diagnostics/testing.
    #[allow(dead_code)]
    pub fn menu_ids(&self) -> &TrayMenuIds {
        &self.ids
    }

    /// Non-blocking poll for one tray action. Remaining events stay queued
    /// in the global menu event receiver for subsequent frames.
    pub fn poll_tray_action(&self) -> Option<TrayAction> {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.ids.toggle_capsule {
                return Some(TrayAction::ToggleCapsule);
            }
            if event.id == self.ids.open_settings {
                return Some(TrayAction::OpenSettings);
            }
            if event.id == self.ids.mode_drive {
                return Some(TrayAction::SetMode(ExecutionMode::Drive));
            }
            if event.id == self.ids.mode_ask {
                return Some(TrayAction::SetMode(ExecutionMode::Ask));
            }
            if event.id == self.ids.mode_guide {
                return Some(TrayAction::SetMode(ExecutionMode::Guide));
            }
            if event.id == self.ids.emergency_stop {
                return Some(TrayAction::EmergencyStop);
            }
            if event.id == self.ids.quit {
                return Some(TrayAction::Quit);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_tray_icon_builds_valid_32x32_rgba() {
        let rgba = generate_tray_icon_rgba();
        assert_eq!(rgba.len(), (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize);
        assert!(rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 0));
        assert!(rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 255));
        let center_index = ((16 * TRAY_ICON_SIZE + 16) * 4) as usize;
        assert!(rgba[center_index + 3] > 0);
        assert!(rgba[center_index + 2] > rgba[center_index]);

        let icon = build_embedded_tray_icon().expect("tray icon should build");
        let debug = format!("{icon:?}");
        assert!(!debug.is_empty());
    }
}
