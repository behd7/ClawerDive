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
        guidance: "在 Microsoft PowerPoint 中制作/美化/修改幻灯片时，必须优先调用 ppt_inspect_slide 获取当前页真实对象树（画布尺寸、所有 shape_id/坐标/文字），再用 ppt_edit_slide 一次性批量完成背景纯色或渐变、标题/副标题字体（如微软雅黑/黑体）、字号、颜色、对齐、圆角信息卡片与装饰线条（改动会瞬间实时呈现在屏幕上且支持 Ctrl+Z）；每次 ppt_edit_slide 后务必查看最新截屏做视觉审美验收（检查文字溢出、遮挡、对比度、居中与层次），有瑕疵再调 1 次 ppt_edit_slide 精修，通常 2~4 轮即可交付设计师级成片。禁止再手点渐变色标、颜色下拉板或几十次属性对话框，也禁止退去 system_shell 写离线文件脚本！若确需 GUI 兜底（按 Esc 取消选中、Alt+Q 搜索「设置背景格式」、desktop_zoom_region 局部放大）仅在 COM 不可用时使用。",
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
        assert!(ppt.guidance.contains("ppt_inspect_slide"));
        assert!(ppt.guidance.contains("ppt_edit_slide"));
        assert!(ppt.guidance.contains("shape_id"));
        assert!(ppt.guidance.contains("Ctrl+Z"));
        assert!(ppt.guidance.contains("视觉审美验收"));
        assert!(ppt.guidance.contains("微软雅黑"));
        assert!(ppt.guidance.contains("禁止"));
        assert!(ppt.guidance.contains("system_shell"));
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
