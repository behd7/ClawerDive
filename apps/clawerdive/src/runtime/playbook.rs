//! Lightweight GUI-only App Playbooks matched by foreground process name.
//!
//! Playbooks are pure static guidance injected into `NextRequestOptions`
//! observation notes; they never modify the static system prompt or suggest
//! hidden scripting shortcuts.

/// Static GUI guidance for one heavy desktop application family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppPlaybook {
    pub app_id: &'static str,
    pub process_names: &'static [&'static str],
    pub guidance: &'static str,
}

const PLAYBOOKS: &[AppPlaybook] = &[
    AppPlaybook {
        app_id: "PowerPoint",
        process_names: &["powerpnt"],
        guidance: "查找隐藏或深层功能（设置背景格式/字体颜色/对齐/插图/形状填充）优先按 Alt+Q 打开顶部搜索框输入中文功能名直达，或委托 desktop_find_and_act；修改幻灯片背景前务必先按 Esc 取消选中文本框，并用 desktop_inspect_ui 核对右侧面板标题为「设置背景格式」而非「设置形状格式」；调色板色块/小下拉按钮不要在全屏缩略图盲猜，优先用 desktop_zoom_region 局部放大+编号标框，或走「其他颜色(M)... → 自定义」直接输入 RGB/十六进制色值；可优先利用「设计」选项卡主题与变体快速建立专业封面，再精调标题字体配色与层次。",
    },
    AppPlaybook {
        app_id: "Excel",
        process_names: &["excel"],
        guidance: "选中大范围单元格优先用 Ctrl+G 定位或点击左上角名称框输入区域（如 A1:D10）回车；功能查找优先 Alt+Q 直达；密集格式按钮/下拉菜单优先用 desktop_inspect_ui(region_image_xy) 或 desktop_zoom_region 看清控件后再操作。",
    },
    AppPlaybook {
        app_id: "Word",
        process_names: &["winword"],
        guidance: "样式/页眉页脚/目录/段落排版优先用 Alt+Q 搜索功能或标准快捷键（Ctrl+B/E/L/R）；右侧样式面板或复杂对话框优先用 desktop_inspect_ui(region_image_xy) / desktop_zoom_region 确认焦点与控件后再操作。",
    },
];

/// Normalize a process name for case-insensitive matching (strip path and `.exe`).
pub fn normalize_process_name(process_name: &str) -> String {
    let trimmed = process_name.trim();
    let file_name = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .to_lowercase();
    file_name
        .strip_suffix(".exe")
        .map(str::to_owned)
        .unwrap_or(file_name)
}

/// Match a foreground process name against the built-in GUI playbooks.
pub fn match_app_playbook(process_name: &str) -> Option<&'static AppPlaybook> {
    let normalized = normalize_process_name(process_name);
    if normalized.is_empty() {
        return None;
    }
    PLAYBOOKS.iter().find(|playbook| {
        playbook
            .process_names
            .iter()
            .any(|candidate| *candidate == normalized)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_excel_word_and_powerpoint_process_names_case_insensitively() {
        let ppt = match_app_playbook("POWERPNT.EXE").expect("powerpoint match");
        assert_eq!(ppt.app_id, "PowerPoint");
        assert_eq!(
            match_app_playbook("powerpnt").map(|p| p.app_id),
            Some("PowerPoint")
        );
        assert_eq!(
            match_app_playbook("POWERPNT").map(|p| p.app_id),
            Some("PowerPoint")
        );
        assert_eq!(
            match_app_playbook("EXCEL.EXE").map(|p| p.app_id),
            Some("Excel")
        );
        assert_eq!(
            match_app_playbook("WINWORD.EXE").map(|p| p.app_id),
            Some("Word")
        );
        assert_eq!(
            match_app_playbook(r"C:\Program Files\Microsoft Office\root\Office16\POWERPNT.EXE")
                .map(|p| p.app_id),
            Some("PowerPoint")
        );
        assert!(ppt.guidance.contains("Alt+Q"));
        assert!(ppt.guidance.contains("设置背景格式"));
        assert!(ppt.guidance.contains("desktop_zoom_region"));
        assert!(ppt.guidance.contains("Esc"));
        assert!(!ppt.guidance.contains("PowerShell"));
    }

    #[test]
    fn unknown_or_empty_process_returns_none() {
        assert!(match_app_playbook("chrome.exe").is_none());
        assert!(match_app_playbook("").is_none());
        assert!(match_app_playbook("   ").is_none());
        assert_eq!(normalize_process_name("POWERPNT.EXE"), "powerpnt");
    }
}
