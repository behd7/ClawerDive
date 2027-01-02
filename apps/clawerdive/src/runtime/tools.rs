//! Phase 1 core desktop tool definitions and argument parsing.

use dive_mcp::McpToolDescriptor;
use dive_providers::realtime::{FunctionCallRequest, ToolDefinition};
use dive_windows::{
    is_none_color, parse_hex_to_ole_color, parse_hotkey_tokens, MouseButton, NormalizedPoint,
    PptEditOp, PptEditRequest, PptGradientSpec, PptGradientStop, PptGradientStyle, PptShapeKind,
    PptSlideLayout, PptTextAlign, PptZOrder, ScrollDirection, VirtualKey, PPT_MAX_EDIT_OPS,
};
use serde_json::{json, Map, Value};

/// Window actions supported by `desktop_focus_window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFocusAction {
    List,
    Focus,
}

impl WindowFocusAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Focus => "focus",
        }
    }
}

/// Clipboard actions supported by `system_clipboard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardAction {
    Read,
    Write,
}

impl ClipboardAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// One step status in the lightweight task plan board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPlanStatus {
    Pending,
    InProgress,
    Done,
    Blocked,
}

impl TaskPlanStatus {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }

    pub fn marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[>]",
            Self::Done => "[x]",
            Self::Blocked => "[!]",
        }
    }
}

/// One titled milestone in a `task_update_plan` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPlanStep {
    pub title: String,
    pub status: TaskPlanStatus,
}

/// Strongly typed step inside a `desktop_batch` call.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopBatchStep {
    Click {
        target: Option<String>,
        button: MouseButton,
        approx_xy: Option<NormalizedPoint>,
        image_xy: Option<NormalizedPoint>,
    },
    Type {
        text: String,
        target: Option<String>,
        press_enter: bool,
        clear_first: bool,
    },
    Hotkey {
        keys: Vec<VirtualKey>,
    },
    Scroll {
        direction: ScrollDirection,
        amount: i32,
        target: Option<String>,
        image_xy: Option<NormalizedPoint>,
    },
    Wait {
        ms: u64,
    },
    FocusWindow {
        action: WindowFocusAction,
        query: Option<String>,
        hwnd: Option<isize>,
    },
    OpenApp {
        name_or_path: String,
        args: Vec<String>,
    },
}

impl DesktopBatchStep {
    /// Stable op name used in batch result JSON and schema.
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::Click { .. } => "click",
            Self::Type { .. } => "type",
            Self::Hotkey { .. } => "hotkey",
            Self::Scroll { .. } => "scroll",
            Self::Wait { .. } => "wait",
            Self::FocusWindow { .. } => "focus_window",
            Self::OpenApp { .. } => "open_app",
        }
    }

    /// Map a non-wait batch step to the equivalent atomic desktop tool call
    /// so safety classification, localization and executor paths are reused.
    pub fn to_tool_call(&self) -> Option<DesktopToolCall> {
        match self {
            Self::Click {
                target,
                button,
                approx_xy,
                image_xy,
            } => Some(DesktopToolCall::DesktopClick {
                target: target.clone(),
                button: *button,
                approx_xy: *approx_xy,
                image_xy: *image_xy,
            }),
            Self::Type {
                text,
                target,
                press_enter,
                clear_first,
            } => Some(DesktopToolCall::DesktopType {
                text: text.clone(),
                target: target.clone(),
                press_enter: *press_enter,
                clear_first: *clear_first,
            }),
            Self::Hotkey { keys } => Some(DesktopToolCall::DesktopHotkey { keys: keys.clone() }),
            Self::Scroll {
                direction,
                amount,
                target,
                image_xy,
            } => Some(DesktopToolCall::DesktopScroll {
                direction: *direction,
                amount: *amount,
                target: target.clone(),
                image_xy: *image_xy,
            }),
            Self::Wait { .. } => None,
            Self::FocusWindow {
                action,
                query,
                hwnd,
            } => Some(DesktopToolCall::DesktopFocusWindow {
                action: *action,
                query: query.clone(),
                hwnd: *hwnd,
            }),
            Self::OpenApp { name_or_path, args } => Some(DesktopToolCall::SystemOpenApp {
                name_or_path: name_or_path.clone(),
                args: args.clone(),
            }),
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Wait { ms } => format!("wait {ms}ms"),
            other => other
                .to_tool_call()
                .map(|call| call.summary())
                .unwrap_or_else(|| other.op_name().to_owned()),
        }
    }
}

/// Strongly typed Phase 1 desktop primitive call.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopToolCall {
    DesktopClick {
        target: Option<String>,
        button: MouseButton,
        approx_xy: Option<NormalizedPoint>,
        image_xy: Option<NormalizedPoint>,
    },
    DesktopType {
        text: String,
        target: Option<String>,
        press_enter: bool,
        clear_first: bool,
    },
    DesktopHotkey {
        keys: Vec<VirtualKey>,
    },
    DesktopScroll {
        direction: ScrollDirection,
        amount: i32,
        target: Option<String>,
        image_xy: Option<NormalizedPoint>,
    },
    DesktopInspectUi {
        limit: usize,
        query: Option<String>,
        region_image_xy: Option<[f64; 4]>,
        include_popups: bool,
        include_focused: bool,
    },
    SystemOpenApp {
        name_or_path: String,
        args: Vec<String>,
    },
    SystemClipboard {
        action: ClipboardAction,
        text: Option<String>,
    },
    SystemShell {
        command: String,
        cwd: Option<String>,
    },
    DesktopFocusWindow {
        action: WindowFocusAction,
        query: Option<String>,
        hwnd: Option<isize>,
    },
    /// Discover and dynamically activate external MCP tools by keyword.
    DiscoverMcpTools {
        query: String,
        limit: usize,
    },
    /// Read clear on-screen text via local Windows OCR.
    DesktopReadScreenText {
        query: Option<String>,
        max_lines: usize,
    },
    /// Execute an ordered batch of GUI steps locally with one verification.
    DesktopBatch {
        goal: Option<String>,
        stop_on_window_change: bool,
        steps: Vec<DesktopBatchStep>,
    },
    /// Update the in-memory task plan board (L0 memory-only).
    TaskUpdatePlan {
        goal: String,
        steps: Vec<TaskPlanStep>,
        note: Option<String>,
    },
    /// Crop and upscale a high-resolution screen region with optional SoM marks.
    DesktopZoomRegion {
        region_image_xy: [f64; 4],
        annotate_som: bool,
        query: Option<String>,
        max_marks: usize,
    },
    /// Delegate one isolated control/function localization to a short-context subagent.
    DesktopFindAndAct {
        goal: String,
        region_hint_image_xy: Option<[f64; 4]>,
        max_steps: usize,
    },
    /// Read-only live PowerPoint object-tree inspection via COM.
    PptInspectSlide {
        slide_index: Option<u32>,
    },
    /// Real-time declarative PowerPoint slide edit via live COM.
    PptEditSlide(PptEditRequest),
}

impl DesktopToolCall {
    /// Stable wire tool name.
    pub fn tool_name(&self) -> &'static str {
        match self {
            Self::DesktopClick { .. } => "desktop_click",
            Self::DesktopType { .. } => "desktop_type",
            Self::DesktopHotkey { .. } => "desktop_hotkey",
            Self::DesktopScroll { .. } => "desktop_scroll",
            Self::DesktopInspectUi { .. } => "desktop_inspect_ui",
            Self::SystemOpenApp { .. } => "system_open_app",
            Self::SystemClipboard { .. } => "system_clipboard",
            Self::SystemShell { .. } => "system_shell",
            Self::DesktopFocusWindow { .. } => "desktop_focus_window",
            Self::DiscoverMcpTools { .. } => "discover_mcp_tools",
            Self::DesktopReadScreenText { .. } => "desktop_read_screen_text",
            Self::DesktopBatch { .. } => "desktop_batch",
            Self::TaskUpdatePlan { .. } => "task_update_plan",
            Self::DesktopZoomRegion { .. } => "desktop_zoom_region",
            Self::DesktopFindAndAct { .. } => "desktop_find_and_act",
            Self::PptInspectSlide { .. } => "ppt_inspect_slide",
            Self::PptEditSlide(_) => "ppt_edit_slide",
        }
    }

    /// Whether `desktop_type` will press Enter after typing.
    pub fn press_enter(&self) -> bool {
        matches!(
            self,
            Self::DesktopType {
                press_enter: true,
                ..
            }
        )
    }

    /// Normalized key combo for `desktop_hotkey` (for example `ctrl+enter`).
    pub fn hotkey_combo(&self) -> Option<String> {
        match self {
            Self::DesktopHotkey { keys } => Some(key_names(keys)),
            _ => None,
        }
    }

    /// Subject used by the risk classifier.
    pub fn classification_target(&self) -> Option<&str> {
        match self {
            Self::DesktopClick { target, .. } => target.as_deref(),
            Self::DesktopType { target, .. } => target.as_deref(),
            Self::DesktopHotkey { .. } => None,
            Self::DesktopScroll { target, .. } => target.as_deref(),
            Self::DesktopInspectUi { .. } => None,
            Self::SystemOpenApp { name_or_path, .. } => Some(name_or_path.as_str()),
            Self::SystemClipboard { action, .. } => Some(action.as_str()),
            Self::SystemShell { command, .. } => Some(command.as_str()),
            Self::DesktopFocusWindow { query, .. } => query.as_deref(),
            Self::DiscoverMcpTools { .. } => None,
            Self::DesktopReadScreenText { .. } => None,
            Self::DesktopBatch { goal, .. } => goal.as_deref(),
            Self::TaskUpdatePlan { .. } => None,
            Self::DesktopZoomRegion { .. } => None,
            Self::DesktopFindAndAct { goal, .. } => Some(goal.as_str()),
            Self::PptInspectSlide { .. } => None,
            Self::PptEditSlide(_) => Some("PowerPoint"),
        }
    }

    /// Short human-readable summary for confirmation prompts and logs.
    pub fn summary(&self) -> String {
        let raw = match self {
            Self::DesktopClick {
                target,
                button,
                approx_xy,
                image_xy,
            } => {
                let mut parts = Vec::new();
                if let Some(target) = target.as_deref() {
                    parts.push(format!("target={target:?}"));
                }
                if let Some(point) = image_xy {
                    parts.push(format!("image_xy=({:.0},{:.0})", point.x, point.y));
                }
                if let Some(point) = approx_xy {
                    parts.push(format!("approx_xy=({:.0},{:.0})", point.x, point.y));
                }
                if parts.is_empty() {
                    parts.push("no target".to_owned());
                }
                format!("desktop_click {} button={button:?}", parts.join(" "))
            }
            Self::DesktopType {
                text,
                target,
                press_enter,
                clear_first,
            } => format!(
                "desktop_type text_len={} target={:?} press_enter={press_enter} clear_first={clear_first}",
                text.chars().count(),
                target
            ),
            Self::DesktopHotkey { keys } => {
                format!("desktop_hotkey keys={} (count={})", key_names(keys), keys.len())
            }
            Self::DesktopScroll {
                direction,
                amount,
                target,
                image_xy,
            } => {
                let mut parts = vec![
                    format!("direction={direction:?}"),
                    format!("amount={amount}"),
                    format!("target={target:?}"),
                ];
                if let Some(point) = image_xy {
                    parts.push(format!("image_xy=({:.0},{:.0})", point.x, point.y));
                }
                format!("desktop_scroll {}", parts.join(" "))
            }
            Self::DesktopInspectUi {
                limit,
                query,
                region_image_xy,
                include_popups,
                include_focused,
            } => format!(
                "desktop_inspect_ui limit={limit} query={query:?} region={region_image_xy:?} include_popups={include_popups} include_focused={include_focused}"
            ),
            Self::SystemOpenApp { name_or_path, args } => {
                format!("system_open_app name_or_path={name_or_path:?} args={args:?}")
            }
            Self::SystemClipboard { action, text } => format!(
                "system_clipboard action={} text_len={}",
                action.as_str(),
                text.as_ref().map(|value| value.chars().count()).unwrap_or(0)
            ),
            Self::SystemShell { command, cwd } => {
                format!("system_shell command={command:?} cwd={cwd:?}")
            }
            Self::DesktopFocusWindow {
                action,
                query,
                hwnd,
            } => format!(
                "desktop_focus_window action={} query={query:?} hwnd={hwnd:?}",
                action.as_str()
            ),
            Self::DiscoverMcpTools { query, limit } => {
                format!("discover_mcp_tools query={query:?} limit={limit}")
            }
            Self::DesktopReadScreenText { query, max_lines } => {
                format!("desktop_read_screen_text query={query:?} max_lines={max_lines}")
            }
            Self::DesktopBatch {
                goal,
                stop_on_window_change,
                steps,
            } => format!(
                "desktop_batch goal={goal:?} steps={} stop_on_window_change={stop_on_window_change}",
                steps.len()
            ),
            Self::TaskUpdatePlan { goal, steps, note } => format!(
                "task_update_plan goal={goal:?} steps={} note={note:?}",
                steps.len()
            ),
            Self::DesktopZoomRegion {
                region_image_xy,
                annotate_som,
                query,
                max_marks,
            } => format!(
                "desktop_zoom_region region={region_image_xy:?} annotate_som={annotate_som} query={query:?} max_marks={max_marks}"
            ),
            Self::DesktopFindAndAct {
                goal,
                region_hint_image_xy,
                max_steps,
            } => format!(
                "desktop_find_and_act goal={goal:?} region_hint={region_hint_image_xy:?} max_steps={max_steps}"
            ),
            Self::PptInspectSlide { slide_index } => {
                format!("ppt_inspect_slide slide_index={slide_index:?}")
            }
            Self::PptEditSlide(request) => {
                let ops: Vec<&str> = request
                    .operations
                    .iter()
                    .map(PptEditOp::op_name)
                    .collect();
                format!(
                    "ppt_edit_slide slide_index={:?} auto_launch={} ops={} [{}]",
                    request.slide_index,
                    request.auto_launch,
                    request.operations.len(),
                    ops.join(",")
                )
            }
        };
        truncate_text(&raw, 300)
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let head: String = text.chars().take(keep).collect();
    format!("{head}...")
}

fn key_names(keys: &[VirtualKey]) -> String {
    keys.iter()
        .map(|key| match key {
            VirtualKey::Ctrl => "ctrl".to_owned(),
            VirtualKey::Alt => "alt".to_owned(),
            VirtualKey::Shift => "shift".to_owned(),
            VirtualKey::Win => "win".to_owned(),
            VirtualKey::Enter => "enter".to_owned(),
            VirtualKey::Escape => "esc".to_owned(),
            VirtualKey::Tab => "tab".to_owned(),
            VirtualKey::Backspace => "backspace".to_owned(),
            VirtualKey::Delete => "delete".to_owned(),
            VirtualKey::Space => "space".to_owned(),
            VirtualKey::Up => "up".to_owned(),
            VirtualKey::Down => "down".to_owned(),
            VirtualKey::Left => "left".to_owned(),
            VirtualKey::Right => "right".to_owned(),
            VirtualKey::F1 => "f1".to_owned(),
            VirtualKey::F2 => "f2".to_owned(),
            VirtualKey::F3 => "f3".to_owned(),
            VirtualKey::F4 => "f4".to_owned(),
            VirtualKey::F5 => "f5".to_owned(),
            VirtualKey::F6 => "f6".to_owned(),
            VirtualKey::F7 => "f7".to_owned(),
            VirtualKey::F8 => "f8".to_owned(),
            VirtualKey::F9 => "f9".to_owned(),
            VirtualKey::F10 => "f10".to_owned(),
            VirtualKey::F11 => "f11".to_owned(),
            VirtualKey::F12 => "f12".to_owned(),
            VirtualKey::Letter(letter) => letter.to_ascii_lowercase().to_string(),
            VirtualKey::Digit(digit) => digit.to_string(),
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn ppt_edit_slide_schema() -> Value {
    let gradient_schema = json!({
        "type": "object",
        "properties": {
            "style": {"type": "string", "enum": ["linear", "radial"]},
            "angle_deg": {"type": "number"},
            "stops": {
                "type": "array",
                "minItems": 2,
                "maxItems": 6,
                "items": {
                    "type": "object",
                    "properties": {
                        "position": {"type": "number", "minimum": 0, "maximum": 1},
                        "color_hex": {"type": "string"}
                    },
                    "required": ["position", "color_hex"]
                }
            }
        },
        "required": ["style", "stops"]
    });
    let operation_schema = json!({
        "type": "object",
        "properties": {
            "op": {
                "type": "string",
                "enum": ["set_background", "update_shape", "add_textbox", "add_shape", "add_image", "delete_shape", "add_slide", "select_slide"]
            },
            "color_hex": {"type": "string", "description": "set_background 纯色：#RRGGBB / #RGB；与 gradient 二选一。"},
            "gradient": gradient_schema,
            "shape_id": {"type": "integer", "description": "形状稳定 ID；update_shape/delete_shape 与 shape_name 至少填一个。"},
            "shape_name": {"type": "string", "description": "形状名称（忽略大小写，精确优先、支持子串）。"},
            "text": {"type": "string", "description": "add_textbox 必填；update_shape/add_shape 可选。"},
            "font_name": {"type": "string", "description": "字体名（如 微软雅黑 / 黑体），会同时设置中文与西文字体。"},
            "font_size_pt": {"type": "number", "description": "字号(pt)，必须 > 0。"},
            "bold": {"type": "boolean"},
            "italic": {"type": "boolean"},
            "font_color_hex": {"type": "string", "description": "字体颜色 #RRGGBB / #RGB。"},
            "align": {"type": "string", "enum": ["left", "center", "right", "justify"]},
            "left_pt": {"type": "number"},
            "top_pt": {"type": "number"},
            "width_pt": {"type": "number", "description": "宽度(pt)；非负，文本框/非线形状需 > 0。"},
            "height_pt": {"type": "number", "description": "高度(pt)；非负，文本框/非线形状需 > 0。"},
            "fill_color_hex": {"type": "string", "description": "填充颜色 #RRGGBB / #RGB，或 none 清除填充。"},
            "fill_transparency": {"type": "number", "minimum": 0, "maximum": 1},
            "line_color_hex": {"type": "string", "description": "边框颜色 #RRGGBB / #RGB，或 none 隐藏边框。"},
            "line_weight_pt": {"type": "number", "description": "边框线宽(pt)，非负。"},
            "shadow": {"type": "boolean"},
            "z_order": {"type": "string", "enum": ["bring_to_front", "send_to_back"]},
            "kind": {"type": "string", "enum": ["rectangle", "rounded_rectangle", "oval", "line", "right_arrow", "chevron"], "description": "add_shape 必填。"},
            "path": {"type": "string", "description": "add_image 必填：本地图片文件绝对路径。"},
            "layout": {"type": "string", "enum": ["blank", "title", "title_content"], "description": "add_slide 可选版式，默认 blank。"},
            "select": {"type": "boolean", "default": true, "description": "add_slide 是否选中新页（默认 true）。"},
            "slide_index": {"type": "integer", "minimum": 1, "description": "select_slide 必填：1-based 页码。"}
        },
        "required": ["op"]
    });
    let operations_schema = json!({
        "type": "array",
        "minItems": 1,
        "maxItems": PPT_MAX_EDIT_OPS,
        "description": "按顺序执行的声明式编辑操作（1..=30 条）。",
        "items": operation_schema
    });
    json!({
        "type": "object",
        "properties": {
            "slide_index": {"type": "integer", "minimum": 1, "description": "可选，1-based 幻灯片页码；省略则操作当前活动页。"},
            "auto_launch": {"type": "boolean", "default": true, "description": "PowerPoint 未运行时是否启动可见窗口并创建空白演示文稿（默认 true）。"},
            "operations": operations_schema
        },
        "required": ["operations"]
    })
}

/// Tool definitions registered on every Phase 1 realtime session.
pub fn core_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "desktop_click".to_owned(),
            description: "Click a UI control identified by semantic target or normalized approximate coordinates."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Visible control name or automation id."},
                    "button": {"type": "string", "enum": ["left", "right", "double"], "default": "left"},
                    "approx_xy": {
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 2,
                        "maxItems": 2,
                        "description": "Normalized [0,1000] fallback coordinates."
                    },
                    "image_xy": {
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 2,
                        "maxItems": 2,
                        "description": "Direct pixel coordinates [x, y] on the latest screenshot (e.g. [640, 400] for a 1280x800 image); do not normalize to [0,1000]."
                    }
                }
            }),
        },
        ToolDefinition {
            name: "desktop_type".to_owned(),
            description: "Type Unicode text, optionally focusing a target control first."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "target": {"type": "string"},
                    "press_enter": {"type": "boolean", "default": false},
                    "clear_first": {"type": "boolean", "default": false}
                },
                "required": ["text"]
            }),
        },
        ToolDefinition {
            name: "desktop_hotkey".to_owned(),
            description: "Send a keyboard shortcut combination, for example [\"ctrl\", \"s\"]."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1
                    }
                },
                "required": ["keys"]
            }),
        },
        ToolDefinition {
            name: "desktop_scroll".to_owned(),
            description: "Scroll a target area or the current focus; optionally pass direct screenshot image_xy to avoid slow cloud grounding."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                    "amount": {"type": "integer", "minimum": 1, "default": 3},
                    "target": {"type": "string"},
                    "image_xy": {
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 2,
                        "maxItems": 2,
                        "description": "Direct pixel coordinates [x, y] on the latest screenshot for where to scroll; do not normalize to [0,1000]."
                    }
                },
                "required": ["direction"]
            }),
        },
        ToolDefinition {
            name: "desktop_inspect_ui".to_owned(),
            description: "Read a bounded UI Automation snapshot of the foreground window (including same-process popup menus/dialogs by default); supports region screenshot bounding box, keyword query, popup/focused controls, and returns image_xy centers usable directly for desktop_click."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 150, "default": 60},
                    "query": {"type": "string", "description": "Optional case-insensitive keyword filter on name/automation_id/control_type."},
                    "region_image_xy": {
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Optional screenshot pixel rectangle [x1,y1,x2,y2] to limit inspection to a local region."
                    },
                    "include_popups": {"type": "boolean", "default": true},
                    "include_focused": {"type": "boolean", "default": true}
                }
            }),
        },
        ToolDefinition {
            name: "system_open_app".to_owned(),
            description: "Open a web page or launch an application/document. 可直接传入 http:// 或 https:// 网址（如 https://www.bilibili.com），用系统默认浏览器一步打开网页；也可传入应用名、可执行文件名或应用路径直接启动应用。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name_or_path": {
                        "type": "string",
                        "description": "可直接传入 http:// 或 https:// 网址（如 https://www.bilibili.com），用系统默认浏览器一步打开网页；也可传入应用名（如 notepad.exe）、可执行文件名或应用路径直接启动应用。"
                    },
                    "args": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["name_or_path"]
            }),
        },
        ToolDefinition {
            name: "system_clipboard".to_owned(),
            description: "Read or write the Windows clipboard text."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["read", "write"]},
                    "text": {"type": "string"}
                },
                "required": ["action"]
            }),
        },
        ToolDefinition {
            name: "system_shell".to_owned(),
            description: "Run a PowerShell command with a timeout; destructive commands require confirmation."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "cwd": {"type": "string"}
                },
                "required": ["command"]
            }),
        },
        ToolDefinition {
            name: "desktop_focus_window".to_owned(),
            description: "List native top-level windows or focus/restore a window by query or hwnd."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["focus", "list"],
                        "default": "focus"
                    },
                    "query": {"type": "string", "description": "Window title or process name query."},
                    "hwnd": {"type": "integer", "description": "Native window handle."}
                }
            }),
        },
        ToolDefinition {
            name: "discover_mcp_tools".to_owned(),
            description: "Discover and dynamically activate configured external MCP tools by keyword; call with an empty query to list inactive MCP tools. Activated tools become callable by their wire_name."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keyword query matched against tool name, description and server name.",
                        "default": ""
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 16,
                        "default": 8,
                        "description": "Maximum number of matching tools to activate (1..=16)."
                    }
                }
            }),
        },
        ToolDefinition {
            name: "desktop_read_screen_text".to_owned(),
            description: "使用 Windows 本地中文/英文 OCR 读取当前高清屏幕上的所有清晰文字行及其截图坐标（image_xy）；当截图上视频标题、按钮或列表小字看不清时优先调用，完全离线零费用。按作品/主题/人物查找页面内容时请省略 query（传 {}）以读取全屏全部清晰标题，结合常识识别角色名/简称；仅在查找精确字面按钮名时传 query。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "可选精确字面关键词过滤（仅查找精确字面按钮名时传）；按作品/主题/人物查找时请省略或留空，读取全屏全部清晰标题。"
                    },
                    "max_lines": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 100,
                        "description": "最多返回的文字行数（默认 100，钳制到 1..=200）。"
                    }
                }
            }),
        },
        ToolDefinition {
            name: "desktop_batch".to_owned(),
            description: "在本地连续执行 1~10 步可见 GUI 键鼠动作（click/type/hotkey/scroll/wait/focus_window/open_app），整批仅做一次验证截图；有意不包含 system_shell。当前画面已见的连续操作优先打包进批次；会打开未知新菜单/弹窗/新页面的动作放本批最后一步，截图看清后再发下一批。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "goal": {"type": "string", "description": "本批子目标的简短描述。"},
                    "stop_on_window_change": {"type": "boolean", "default": true, "description": "非切窗步骤前检测到前台窗口意外变化时立即熔断剩余步骤。"},
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 10,
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": ["click", "type", "hotkey", "scroll", "wait", "focus_window", "open_app"]},
                                "target": {"type": "string"},
                                "button": {"type": "string", "enum": ["left", "right", "double"]},
                                "image_xy": {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2, "description": "Direct pixel coordinates on the latest screenshot."},
                                "approx_xy": {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2, "description": "Normalized [0,1000] fallback coordinates."},
                                "text": {"type": "string"},
                                "press_enter": {"type": "boolean", "default": false},
                                "clear_first": {"type": "boolean", "default": false},
                                "keys": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                                "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                                "amount": {"type": "integer", "minimum": 1, "default": 3},
                                "ms": {"type": "integer", "minimum": 50, "maximum": 5000, "description": "仅 wait 使用：等待毫秒数（50..=5000，单批累计不超过 10000ms）。"},
                                "query": {"type": "string"},
                                "hwnd": {"type": "integer"},
                                "name_or_path": {"type": "string"},
                                "args": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["op"]
                        }
                    }
                },
                "required": ["steps"]
            }),
        },
        ToolDefinition {
            name: "task_update_plan".to_owned(),
            description: "更新当前任务的轻量规划板（1~8 个步骤，状态 pending/in_progress/done/blocked），用于多阶段/创作任务的拆解与进度同步；纯内存 L0 操作。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "goal": {"type": "string"},
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 8,
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done", "blocked"]}
                            },
                            "required": ["title", "status"]
                        }
                    },
                    "note": {"type": "string"}
                },
                "required": ["goal", "steps"]
            }),
        },
        ToolDefinition {
            name: "desktop_zoom_region".to_owned(),
            description: "从原生高分屏幕帧裁剪指定截图像素区域并放大（最高 2x），可叠加高对比 [1][2][3] Set-of-Marks 编号标框；适用于密集小图标、无文字调色板色块、小下拉箭头等看不清的场景。返回全屏截图坐标系 image_xy 与编号对照表，供 desktop_click 零误差点击。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "region_image_xy": {
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Screenshot pixel rectangle [x1,y1,x2,y2] to crop and zoom (width/height must be >= 8)."
                    },
                    "annotate_som": {"type": "boolean", "default": true},
                    "query": {"type": "string", "description": "Optional keyword filter for SoM marks."},
                    "max_marks": {"type": "integer", "minimum": 1, "maximum": 80, "default": 40}
                },
                "required": ["region_image_xy"]
            }),
        },
        ToolDefinition {
            name: "desktop_find_and_act".to_owned(),
            description: "委托同步上下文隔离的单点定位微专家（最多 5 步）查找并触发一个具体控件/功能；仅用于深层藏匿菜单或反复点不准的单个控件/功能，严禁把整页完整任务打包给它。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "goal": {"type": "string", "description": "要寻找并触发的单个具体控件或功能描述。"},
                    "region_hint_image_xy": {
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Optional rough screenshot pixel search rectangle [x1,y1,x2,y2]."
                    },
                    "max_steps": {"type": "integer", "minimum": 1, "maximum": 5, "default": 5}
                },
                "required": ["goal"]
            }),
        },
        ToolDefinition {
            name: "ppt_inspect_slide".to_owned(),
            description: "只读调用微软 PowerPoint Live COM 接口，实时获取当前演示文稿当前页（或指定页）的真实对象树：演示文稿名、页数、画布尺寸(pt)、背景填充类型/颜色、所有形状的 shape_id/名称/类型/坐标尺寸/文本/字体/填充颜色。仅支持微软 PowerPoint，不启动新窗口、不修改文档；用于制作或精修幻灯片前先看清真实对象。"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "slide_index": {"type": "integer", "minimum": 1, "description": "可选，1-based 幻灯片页码；省略则读取当前活动页。"}
                }
            }),
        },
        ToolDefinition {
            name: "ppt_edit_slide".to_owned(),
            description: "通过微软 PowerPoint 原生 Live COM 接口实时批量修改当前幻灯片（背景纯色/渐变、标题与文本字体字号颜色对齐、圆角信息卡片/形状/装饰线/图片、删除/新增/选择幻灯片），改动会立即呈现在当前 PowerPoint 窗口且整批支持 Ctrl+Z 撤销；适合设计师级幻灯片实时制作与精修。执行后会统一返回最新对象树与验证截图供视觉验收。禁止用 system_shell 写离线 PPTX 脚本替代。"
                .to_owned(),
            parameters: ppt_edit_slide_schema(),
        },
    ]
}

/// Convert active MCP tool descriptors into realtime session tool definitions.
///
/// Empty or malformed input schemas fall back to `{"type":"object","properties":{}}`
/// so Function Calling endpoints always receive a valid schema.
pub fn mcp_descriptors_to_tool_definitions(
    descriptors: &[McpToolDescriptor],
) -> Vec<ToolDefinition> {
    descriptors
        .iter()
        .map(|descriptor| {
            let description = descriptor.description.trim();
            let description = if description.is_empty() {
                format!(
                    "MCP tool `{}` from server `{}`",
                    descriptor.tool_name, descriptor.server_name
                )
            } else {
                description.to_owned()
            };
            ToolDefinition {
                name: descriptor.wire_name.clone(),
                description,
                parameters: normalized_mcp_schema(&descriptor.input_schema),
            }
        })
        .collect()
}

fn normalized_mcp_schema(schema: &Value) -> Value {
    let Some(map) = schema.as_object() else {
        return json!({"type": "object", "properties": {}});
    };
    if map.is_empty() {
        return json!({"type": "object", "properties": {}});
    }
    let mut normalized = map.clone();
    normalized
        .entry("type".to_owned())
        .or_insert_with(|| json!("object"));
    normalized
        .entry("properties".to_owned())
        .or_insert_with(|| json!({}));
    Value::Object(normalized)
}

fn parse_object(arguments_json: &str) -> Result<Map<String, Value>, String> {
    let value: Value = serde_json::from_str(arguments_json)
        .map_err(|error| format!("invalid arguments JSON: {error}"))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("arguments must be a JSON object".to_owned()),
    }
}

fn optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, String> {
    let value =
        optional_string(map, key)?.ok_or_else(|| format!("missing required string `{key}`"))?;
    if value.trim().is_empty() {
        return Err(format!("`{key}` must not be empty"));
    }
    Ok(value)
}

fn optional_bool(map: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn optional_bool_or(map: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn optional_region_box(map: &Map<String, Value>, key: &str) -> Result<Option<[f64; 4]>, String> {
    let raw = match map.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let items = raw
        .as_array()
        .ok_or_else(|| format!("`{key}` must be an array [x1, y1, x2, y2]"))?;
    if items.len() != 4 {
        return Err(format!("`{key}` must contain exactly four numbers"));
    }
    let mut values = [0.0f64; 4];
    for (index, item) in items.iter().enumerate() {
        let value = item
            .as_f64()
            .ok_or_else(|| format!("`{key}` coordinates must be numbers"))?;
        if !value.is_finite() || !(0.0..=16384.0).contains(&value) {
            return Err(format!(
                "`{key}` coordinates must be finite non-negative numbers within [0, 16384]"
            ));
        }
        values[index] = value;
    }
    let min_x = values[0].min(values[2]);
    let max_x = values[0].max(values[2]);
    let min_y = values[1].min(values[3]);
    let max_y = values[1].max(values[3]);
    Ok(Some([min_x, min_y, max_x, max_y]))
}

fn optional_i64(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be an integer")),
        Some(_) => Err(format!("`{key}` must be an integer")),
    }
}

fn optional_string_array(map: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| format!("`{key}` must contain only strings"))?;
                values.push(text.to_owned());
            }
            Ok(values)
        }
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

fn optional_normalized_point(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<NormalizedPoint>, String> {
    let raw = match map.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let items = raw
        .as_array()
        .ok_or_else(|| format!("`{key}` must be an array [x, y]"))?;
    if items.len() != 2 {
        return Err(format!("`{key}` must contain exactly two numbers"));
    }
    let x = items[0]
        .as_f64()
        .ok_or_else(|| format!("`{key}` coordinates must be numbers"))?;
    let y = items[1]
        .as_f64()
        .ok_or_else(|| format!("`{key}` coordinates must be numbers"))?;
    if !x.is_finite()
        || !y.is_finite()
        || !(0.0..=1000.0).contains(&x)
        || !(0.0..=1000.0).contains(&y)
    {
        return Err(format!("`{key}` must be finite numbers within [0, 1000]"));
    }
    Ok(Some(NormalizedPoint { x, y }))
}

fn optional_image_point(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<NormalizedPoint>, String> {
    let raw = match map.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let items = raw
        .as_array()
        .ok_or_else(|| format!("`{key}` must be an array [x, y]"))?;
    if items.len() != 2 {
        return Err(format!("`{key}` must contain exactly two numbers"));
    }
    let x = items[0]
        .as_f64()
        .ok_or_else(|| format!("`{key}` coordinates must be numbers"))?;
    let y = items[1]
        .as_f64()
        .ok_or_else(|| format!("`{key}` coordinates must be numbers"))?;
    if !x.is_finite()
        || !y.is_finite()
        || !(0.0..=16384.0).contains(&x)
        || !(0.0..=16384.0).contains(&y)
    {
        return Err(format!(
            "`{key}` must be finite non-negative numbers within [0, 16384]"
        ));
    }
    Ok(Some(NormalizedPoint { x, y }))
}

fn parse_button(map: &Map<String, Value>) -> Result<MouseButton, String> {
    match optional_string(map, "button")? {
        None => Ok(MouseButton::Left),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Ok(MouseButton::Left),
            "right" => Ok(MouseButton::Right),
            "middle" => Ok(MouseButton::Middle),
            "double" | "double_left" => Ok(MouseButton::DoubleLeft),
            other => Err(format!(
                "`button` must be left/right/middle/double, got `{other}`"
            )),
        },
    }
}

fn parse_direction(map: &Map<String, Value>) -> Result<ScrollDirection, String> {
    let raw = required_string(map, "direction")?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "up" => Ok(ScrollDirection::Up),
        "down" => Ok(ScrollDirection::Down),
        "left" => Ok(ScrollDirection::Left),
        "right" => Ok(ScrollDirection::Right),
        other => Err(format!(
            "`direction` must be up/down/left/right, got `{other}`"
        )),
    }
}

fn optional_trimmed_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    Ok(optional_string(map, key)?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty()))
}

fn parse_batch_step(raw: &Value, index: usize) -> Result<DesktopBatchStep, String> {
    let map = raw
        .as_object()
        .ok_or_else(|| format!("desktop_batch step {} must be an object", index + 1))?;
    let op = required_string(map, "op")?.trim().to_ascii_lowercase();
    if op != "wait" {
        if let Some(value) = map.get("ms") {
            if !value.is_null() {
                return Err(format!(
                    "desktop_batch step {}: `ms` is only valid for wait",
                    index + 1
                ));
            }
        }
    }
    match op.as_str() {
        "click" => {
            let target = optional_trimmed_string(map, "target")?;
            let button = parse_button(map)?;
            let approx_xy = optional_normalized_point(map, "approx_xy")?;
            let image_xy = optional_image_point(map, "image_xy")?;
            if target.is_none() && approx_xy.is_none() && image_xy.is_none() {
                return Err(format!(
                    "desktop_batch step {}: click requires `target`, `image_xy`, or `approx_xy`",
                    index + 1
                ));
            }
            Ok(DesktopBatchStep::Click {
                target,
                button,
                approx_xy,
                image_xy,
            })
        }
        "type" => {
            let text = optional_string(map, "text")?.ok_or_else(|| {
                format!(
                    "desktop_batch step {}: missing required string `text`",
                    index + 1
                )
            })?;
            let target = optional_trimmed_string(map, "target")?;
            Ok(DesktopBatchStep::Type {
                text,
                target,
                press_enter: optional_bool(map, "press_enter")?,
                clear_first: optional_bool(map, "clear_first")?,
            })
        }
        "hotkey" => {
            let raw_keys = optional_string_array(map, "keys")?;
            if raw_keys.is_empty() {
                return Err(format!(
                    "desktop_batch step {}: hotkey requires a non-empty `keys` array",
                    index + 1
                ));
            }
            let key_refs: Vec<&str> = raw_keys.iter().map(String::as_str).collect();
            let keys = parse_hotkey_tokens(&key_refs).map_err(|error| error.to_string())?;
            Ok(DesktopBatchStep::Hotkey { keys })
        }
        "scroll" => {
            let direction = parse_direction(map)?;
            let amount = optional_i64(map, "amount")?.unwrap_or(3);
            if amount <= 0 || amount > i64::from(i32::MAX) {
                return Err(format!(
                    "desktop_batch step {}: `amount` must be a positive 32-bit integer",
                    index + 1
                ));
            }
            let target = optional_trimmed_string(map, "target")?;
            let image_xy = optional_image_point(map, "image_xy")?;
            Ok(DesktopBatchStep::Scroll {
                direction,
                amount: i32::try_from(amount).map_err(|_| {
                    format!("desktop_batch step {}: `amount` is out of range", index + 1)
                })?,
                target,
                image_xy,
            })
        }
        "wait" => {
            let ms = optional_i64(map, "ms")?
                .ok_or_else(|| format!("desktop_batch step {}: wait requires `ms`", index + 1))?;
            if !(50..=5000).contains(&ms) {
                return Err(format!(
                    "desktop_batch step {}: wait `ms` must be within 50..=5000",
                    index + 1
                ));
            }
            Ok(DesktopBatchStep::Wait {
                ms: u64::try_from(ms).unwrap_or(50),
            })
        }
        "focus_window" => {
            let action_raw = optional_string(map, "action")?.unwrap_or_else(|| "focus".to_owned());
            let action = match action_raw.trim().to_ascii_lowercase().as_str() {
                "focus" => WindowFocusAction::Focus,
                "list" => WindowFocusAction::List,
                other => {
                    return Err(format!(
                        "desktop_batch step {}: `action` must be focus or list, got `{other}`",
                        index + 1
                    ));
                }
            };
            let query = optional_trimmed_string(map, "query")?;
            let hwnd = optional_i64(map, "hwnd")?
                .map(|value| {
                    isize::try_from(value).map_err(|_| {
                        format!("desktop_batch step {}: `hwnd` is out of range", index + 1)
                    })
                })
                .transpose()?;
            if action == WindowFocusAction::Focus && query.is_none() && hwnd.is_none() {
                return Err(format!(
                    "desktop_batch step {}: focus_window focus requires `query` or `hwnd`",
                    index + 1
                ));
            }
            Ok(DesktopBatchStep::FocusWindow {
                action,
                query,
                hwnd,
            })
        }
        "open_app" => {
            let name_or_path = required_string(map, "name_or_path")?;
            let args = optional_string_array(map, "args")?;
            Ok(DesktopBatchStep::OpenApp { name_or_path, args })
        }
        "system_shell" => Err(format!(
            "desktop_batch step {}: op `system_shell` is not allowed inside desktop_batch",
            index + 1
        )),
        other => Err(format!(
            "desktop_batch step {}: unsupported op `{other}`",
            index + 1
        )),
    }
}

fn ppt_context(index: usize) -> String {
    format!("ppt_edit_slide operations[{}]", index + 1)
}

fn ppt_optional_string(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<Option<String>, String> {
    optional_string(map, key).map_err(|error| format!("{context}: {error}"))
}

fn ppt_required_string(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<String, String> {
    required_string(map, key).map_err(|error| format!("{context}: {error}"))
}

fn ppt_optional_bool(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<Option<bool>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("{context}: `{key}` must be a boolean")),
    }
}

fn ppt_bool_or(
    map: &Map<String, Value>,
    key: &str,
    default: bool,
    context: &str,
) -> Result<bool, String> {
    Ok(ppt_optional_bool(map, key, context)?.unwrap_or(default))
}

fn ppt_optional_number(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<Option<f64>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = number
                .as_f64()
                .ok_or_else(|| format!("{context}: `{key}` must be a finite number"))?;
            if !value.is_finite() {
                return Err(format!("{context}: `{key}` must be a finite number"));
            }
            Ok(Some(value))
        }
        Some(_) => Err(format!("{context}: `{key}` must be a number")),
    }
}

fn ppt_required_number(map: &Map<String, Value>, key: &str, context: &str) -> Result<f64, String> {
    ppt_optional_number(map, key, context)?
        .ok_or_else(|| format!("{context}: missing required number `{key}`"))
}

fn ppt_optional_dimension(
    map: &Map<String, Value>,
    key: &str,
    require_positive: bool,
    context: &str,
) -> Result<Option<f64>, String> {
    let Some(value) = ppt_optional_number(map, key, context)? else {
        return Ok(None);
    };
    if value < 0.0 {
        return Err(format!("{context}: `{key}` must not be negative"));
    }
    if require_positive && value <= 0.0 {
        return Err(format!("{context}: `{key}` must be positive"));
    }
    Ok(Some(value))
}

fn ppt_required_dimension(
    map: &Map<String, Value>,
    key: &str,
    require_positive: bool,
    context: &str,
) -> Result<f64, String> {
    let value = ppt_required_number(map, key, context)?;
    if value < 0.0 {
        return Err(format!("{context}: `{key}` must not be negative"));
    }
    if require_positive && value <= 0.0 {
        return Err(format!("{context}: `{key}` must be positive"));
    }
    Ok(value)
}

fn parse_ppt_slide_index(
    map: &Map<String, Value>,
    key: &str,
    required: bool,
    context: &str,
) -> Result<Option<u32>, String> {
    let raw = optional_i64(map, key).map_err(|error| format!("{context}: {error}"))?;
    match raw {
        None if required => Err(format!(
            "{context}: missing required 1-based integer `{key}`"
        )),
        None => Ok(None),
        Some(value) if value >= 1 && value <= i64::from(u32::MAX) => {
            Ok(Some(u32::try_from(value).unwrap_or(1)))
        }
        Some(value) => Err(format!(
            "{context}: `{key}` must be a 1-based positive integer, got {value}"
        )),
    }
}

fn parse_ppt_color(
    value: &str,
    allow_none: bool,
    key: &str,
    context: &str,
) -> Result<String, String> {
    let trimmed = value.trim();
    if allow_none && is_none_color(trimmed) {
        return Ok("none".to_owned());
    }
    parse_hex_to_ole_color(trimmed)
        .map_err(|error| format!("{context}: invalid `{key}` hex color: {error}"))?;
    Ok(trimmed.to_owned())
}

fn ppt_optional_color(
    map: &Map<String, Value>,
    key: &str,
    allow_none: bool,
    context: &str,
) -> Result<Option<String>, String> {
    match ppt_optional_string(map, key, context)? {
        None => Ok(None),
        Some(value) => Ok(Some(parse_ppt_color(&value, allow_none, key, context)?)),
    }
}

fn ppt_required_color(
    map: &Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<String, String> {
    let value = ppt_required_string(map, key, context)?;
    parse_ppt_color(&value, false, key, context)
}

fn parse_ppt_text_align(
    map: &Map<String, Value>,
    context: &str,
) -> Result<Option<PptTextAlign>, String> {
    let Some(raw) = ppt_optional_string(map, "align", context)? else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(Some(PptTextAlign::Left)),
        "center" => Ok(Some(PptTextAlign::Center)),
        "right" => Ok(Some(PptTextAlign::Right)),
        "justify" => Ok(Some(PptTextAlign::Justify)),
        other => Err(format!(
            "{context}: `align` must be left/center/right/justify, got `{other}`"
        )),
    }
}

fn parse_ppt_z_order(map: &Map<String, Value>, context: &str) -> Result<Option<PptZOrder>, String> {
    let Some(raw) = ppt_optional_string(map, "z_order", context)? else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "bring_to_front" => Ok(Some(PptZOrder::BringToFront)),
        "send_to_back" => Ok(Some(PptZOrder::SendToBack)),
        other => Err(format!(
            "{context}: `z_order` must be bring_to_front/send_to_back, got `{other}`"
        )),
    }
}

fn parse_ppt_shape_selector(
    map: &Map<String, Value>,
    context: &str,
) -> Result<(Option<i32>, Option<String>), String> {
    let shape_id =
        match optional_i64(map, "shape_id").map_err(|error| format!("{context}: {error}"))? {
            None => None,
            Some(value) if value >= 1 && value <= i64::from(i32::MAX) => {
                Some(i32::try_from(value).unwrap_or(1))
            }
            Some(value) => {
                return Err(format!(
                    "{context}: `shape_id` must be a positive 32-bit integer, got {value}"
                ));
            }
        };
    let shape_name = ppt_optional_string(map, "shape_name", context)?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if shape_id.is_none() && shape_name.is_none() {
        return Err(format!(
            "{context}: requires `shape_id` or non-empty `shape_name`"
        ));
    }
    Ok((shape_id, shape_name))
}

fn parse_ppt_gradient(
    map: &Map<String, Value>,
    context: &str,
) -> Result<Option<PptGradientSpec>, String> {
    let raw = match map.get("gradient") {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let gradient_map = raw
        .as_object()
        .ok_or_else(|| format!("{context}: `gradient` must be an object"))?;
    let style_raw = ppt_required_string(gradient_map, "style", context)?;
    let style = match style_raw.trim().to_ascii_lowercase().as_str() {
        "linear" => PptGradientStyle::Linear,
        "radial" => PptGradientStyle::Radial,
        other => {
            return Err(format!(
                "{context}: `gradient.style` must be linear or radial, got `{other}`"
            ));
        }
    };
    let angle_deg = ppt_optional_number(gradient_map, "angle_deg", context)?;
    let raw_stops = match gradient_map.get("stops") {
        Some(Value::Array(items)) => items,
        Some(_) => return Err(format!("{context}: `gradient.stops` must be an array")),
        None => {
            return Err(format!(
                "{context}: missing required array `gradient.stops`"
            ))
        }
    };
    if !(2..=6).contains(&raw_stops.len()) {
        return Err(format!(
            "{context}: `gradient.stops` must contain between 2 and 6 color stops"
        ));
    }
    let mut stops = Vec::with_capacity(raw_stops.len());
    for (stop_index, raw_stop) in raw_stops.iter().enumerate() {
        let stop_map = raw_stop.as_object().ok_or_else(|| {
            format!(
                "{context}: `gradient.stops[{}]` must be an object",
                stop_index + 1
            )
        })?;
        let position = ppt_required_number(stop_map, "position", context)?;
        if !(0.0..=1.0).contains(&position) {
            return Err(format!(
                "{context}: `gradient.stops[{}].position` must be within 0.0..=1.0",
                stop_index + 1
            ));
        }
        let color_hex = ppt_required_color(stop_map, "color_hex", context)?;
        stops.push(PptGradientStop {
            position,
            color_hex,
        });
    }
    Ok(Some(PptGradientSpec {
        style,
        angle_deg,
        stops,
    }))
}

struct ParsedPptTextStyle {
    font_name: Option<String>,
    font_size_pt: Option<f64>,
    bold: Option<bool>,
    italic: Option<bool>,
    font_color_hex: Option<String>,
    align: Option<PptTextAlign>,
}

fn parse_ppt_text_style(
    map: &Map<String, Value>,
    context: &str,
) -> Result<ParsedPptTextStyle, String> {
    let font_name = ppt_optional_string(map, "font_name", context)?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let font_size_pt = ppt_optional_dimension(map, "font_size_pt", true, context)?;
    let bold = ppt_optional_bool(map, "bold", context)?;
    let italic = ppt_optional_bool(map, "italic", context)?;
    let font_color_hex = ppt_optional_color(map, "font_color_hex", false, context)?;
    let align = parse_ppt_text_align(map, context)?;
    Ok(ParsedPptTextStyle {
        font_name,
        font_size_pt,
        bold,
        italic,
        font_color_hex,
        align,
    })
}

struct ParsedPptBoxStyle {
    fill_color_hex: Option<String>,
    fill_transparency: Option<f64>,
    line_color_hex: Option<String>,
    line_weight_pt: Option<f64>,
    shadow: Option<bool>,
    z_order: Option<PptZOrder>,
}

fn parse_ppt_box_style(
    map: &Map<String, Value>,
    include_shadow: bool,
    context: &str,
) -> Result<ParsedPptBoxStyle, String> {
    let fill_color_hex = ppt_optional_color(map, "fill_color_hex", true, context)?;
    let fill_transparency = match ppt_optional_number(map, "fill_transparency", context)? {
        Some(value) if (0.0..=1.0).contains(&value) => Some(value),
        Some(value) => {
            return Err(format!(
                "{context}: `fill_transparency` must be within 0.0..=1.0, got {value}"
            ));
        }
        None => None,
    };
    let line_color_hex = ppt_optional_color(map, "line_color_hex", true, context)?;
    let line_weight_pt = ppt_optional_dimension(map, "line_weight_pt", false, context)?;
    let shadow = if include_shadow {
        ppt_optional_bool(map, "shadow", context)?
    } else {
        None
    };
    let z_order = parse_ppt_z_order(map, context)?;
    Ok(ParsedPptBoxStyle {
        fill_color_hex,
        fill_transparency,
        line_color_hex,
        line_weight_pt,
        shadow,
        z_order,
    })
}

fn parse_ppt_edit_op(raw: &Value, index: usize) -> Result<PptEditOp, String> {
    let context = ppt_context(index);
    let map = raw
        .as_object()
        .ok_or_else(|| format!("{context} must be an object"))?;
    let op = ppt_required_string(map, "op", &context)?
        .trim()
        .to_ascii_lowercase();
    match op.as_str() {
        "set_background" => {
            let color_hex = ppt_optional_color(map, "color_hex", false, &context)?;
            let gradient = parse_ppt_gradient(map, &context)?;
            if color_hex.is_some() == gradient.is_some() {
                return Err(format!(
                    "{context}: set_background requires exactly one of `color_hex` or `gradient`"
                ));
            }
            Ok(PptEditOp::SetBackground {
                color_hex,
                gradient,
            })
        }
        "update_shape" => {
            let (shape_id, shape_name) = parse_ppt_shape_selector(map, &context)?;
            let text = ppt_optional_string(map, "text", &context)?;
            let style = parse_ppt_text_style(map, &context)?;
            let box_style = parse_ppt_box_style(map, true, &context)?;
            let left_pt = ppt_optional_number(map, "left_pt", &context)?;
            let top_pt = ppt_optional_number(map, "top_pt", &context)?;
            let width_pt = ppt_optional_dimension(map, "width_pt", false, &context)?;
            let height_pt = ppt_optional_dimension(map, "height_pt", false, &context)?;
            Ok(PptEditOp::UpdateShape {
                shape_id,
                shape_name,
                text,
                font_name: style.font_name,
                font_size_pt: style.font_size_pt,
                bold: style.bold,
                italic: style.italic,
                font_color_hex: style.font_color_hex,
                align: style.align,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                fill_color_hex: box_style.fill_color_hex,
                fill_transparency: box_style.fill_transparency,
                line_color_hex: box_style.line_color_hex,
                line_weight_pt: box_style.line_weight_pt,
                shadow: box_style.shadow,
                z_order: box_style.z_order,
            })
        }
        "add_textbox" => {
            let text = ppt_required_string(map, "text", &context)?;
            let left_pt = ppt_required_number(map, "left_pt", &context)?;
            let top_pt = ppt_required_number(map, "top_pt", &context)?;
            let width_pt = ppt_required_dimension(map, "width_pt", true, &context)?;
            let height_pt = ppt_required_dimension(map, "height_pt", true, &context)?;
            let style = parse_ppt_text_style(map, &context)?;
            let box_style = parse_ppt_box_style(map, false, &context)?;
            Ok(PptEditOp::AddTextbox {
                text,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                font_name: style.font_name,
                font_size_pt: style.font_size_pt,
                bold: style.bold,
                italic: style.italic,
                font_color_hex: style.font_color_hex,
                align: style.align,
                fill_color_hex: box_style.fill_color_hex,
                fill_transparency: box_style.fill_transparency,
                line_color_hex: box_style.line_color_hex,
                line_weight_pt: box_style.line_weight_pt,
                z_order: box_style.z_order,
            })
        }
        "add_shape" => {
            let kind_raw = ppt_required_string(map, "kind", &context)?;
            let kind = match kind_raw.trim().to_ascii_lowercase().as_str() {
                "rectangle" => PptShapeKind::Rectangle,
                "rounded_rectangle" => PptShapeKind::RoundedRectangle,
                "oval" => PptShapeKind::Oval,
                "line" => PptShapeKind::Line,
                "right_arrow" => PptShapeKind::RightArrow,
                "chevron" => PptShapeKind::Chevron,
                other => {
                    return Err(format!(
                        "{context}: `kind` must be rectangle/rounded_rectangle/oval/line/right_arrow/chevron, got `{other}`"
                    ));
                }
            };
            let left_pt = ppt_required_number(map, "left_pt", &context)?;
            let top_pt = ppt_required_number(map, "top_pt", &context)?;
            let require_positive = kind != PptShapeKind::Line;
            let width_pt = ppt_required_dimension(map, "width_pt", require_positive, &context)?;
            let height_pt = ppt_required_dimension(map, "height_pt", require_positive, &context)?;
            let text = ppt_optional_string(map, "text", &context)?;
            let style = parse_ppt_text_style(map, &context)?;
            let box_style = parse_ppt_box_style(map, true, &context)?;
            Ok(PptEditOp::AddShape {
                kind,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                text,
                font_name: style.font_name,
                font_size_pt: style.font_size_pt,
                bold: style.bold,
                italic: style.italic,
                font_color_hex: style.font_color_hex,
                align: style.align,
                fill_color_hex: box_style.fill_color_hex,
                fill_transparency: box_style.fill_transparency,
                line_color_hex: box_style.line_color_hex,
                line_weight_pt: box_style.line_weight_pt,
                shadow: box_style.shadow,
                z_order: box_style.z_order,
            })
        }
        "add_image" => {
            let path = ppt_required_string(map, "path", &context)?
                .trim()
                .to_owned();
            let left_pt = ppt_required_number(map, "left_pt", &context)?;
            let top_pt = ppt_required_number(map, "top_pt", &context)?;
            let width_pt = ppt_optional_dimension(map, "width_pt", true, &context)?;
            let height_pt = ppt_optional_dimension(map, "height_pt", true, &context)?;
            let z_order = parse_ppt_z_order(map, &context)?;
            Ok(PptEditOp::AddImage {
                path,
                left_pt,
                top_pt,
                width_pt,
                height_pt,
                z_order,
            })
        }
        "delete_shape" => {
            let (shape_id, shape_name) = parse_ppt_shape_selector(map, &context)?;
            Ok(PptEditOp::DeleteShape {
                shape_id,
                shape_name,
            })
        }
        "add_slide" => {
            let layout = match ppt_optional_string(map, "layout", &context)? {
                None => None,
                Some(raw) => Some(match raw.trim().to_ascii_lowercase().as_str() {
                    "blank" => PptSlideLayout::Blank,
                    "title" => PptSlideLayout::Title,
                    "title_content" => PptSlideLayout::TitleContent,
                    other => {
                        return Err(format!(
                            "{context}: `layout` must be blank/title/title_content, got `{other}`"
                        ));
                    }
                }),
            };
            let select = ppt_bool_or(map, "select", true, &context)?;
            Ok(PptEditOp::AddSlide { layout, select })
        }
        "select_slide" => {
            let slide_index = parse_ppt_slide_index(map, "slide_index", true, &context)?
                .ok_or_else(|| format!("{context}: missing required `slide_index`"))?;
            Ok(PptEditOp::SelectSlide { slide_index })
        }
        other => Err(format!("{context}: unsupported op `{other}`")),
    }
}

fn parse_ppt_edit_request(map: &Map<String, Value>) -> Result<PptEditRequest, String> {
    let slide_index = parse_ppt_slide_index(map, "slide_index", false, "ppt_edit_slide")?;
    let auto_launch = ppt_bool_or(map, "auto_launch", true, "ppt_edit_slide")?;
    let raw_operations = match map.get("operations") {
        Some(Value::Array(items)) => items,
        Some(_) => return Err("ppt_edit_slide: `operations` must be an array".to_owned()),
        None => return Err("ppt_edit_slide: missing required array `operations`".to_owned()),
    };
    if raw_operations.is_empty() || raw_operations.len() > PPT_MAX_EDIT_OPS {
        return Err(format!(
            "ppt_edit_slide: `operations` must contain between 1 and {PPT_MAX_EDIT_OPS} operations"
        ));
    }
    let mut operations = Vec::with_capacity(raw_operations.len());
    for (index, raw) in raw_operations.iter().enumerate() {
        operations.push(parse_ppt_edit_op(raw, index)?);
    }
    let request = PptEditRequest {
        slide_index,
        auto_launch,
        operations,
    };
    request.validate().map_err(|error| error.to_string())?;
    Ok(request)
}

/// Parse a [`FunctionCallRequest`] into a strongly typed [`DesktopToolCall`].
pub fn parse_tool_call(request: &FunctionCallRequest) -> Result<DesktopToolCall, String> {
    let map = parse_object(&request.arguments_json)?;
    match request.name.as_str() {
        "desktop_click" => {
            let target = optional_string(&map, "target")?;
            let target = target.and_then(|value| {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            });
            let button = parse_button(&map)?;
            let approx_xy = optional_normalized_point(&map, "approx_xy")?;
            let image_xy = optional_image_point(&map, "image_xy")?;
            if target.is_none() && approx_xy.is_none() && image_xy.is_none() {
                return Err(
                    "desktop_click requires `target`, `image_xy`, or `approx_xy`".to_owned(),
                );
            }
            Ok(DesktopToolCall::DesktopClick {
                target,
                button,
                approx_xy,
                image_xy,
            })
        }
        "desktop_type" => {
            let text = optional_string(&map, "text")?
                .ok_or_else(|| "missing required string `text`".to_owned())?;
            let target = optional_string(&map, "target")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            Ok(DesktopToolCall::DesktopType {
                text,
                target,
                press_enter: optional_bool(&map, "press_enter")?,
                clear_first: optional_bool(&map, "clear_first")?,
            })
        }
        "desktop_hotkey" => {
            let raw_keys = optional_string_array(&map, "keys")?;
            if raw_keys.is_empty() {
                return Err("desktop_hotkey requires a non-empty `keys` array".to_owned());
            }
            let key_refs: Vec<&str> = raw_keys.iter().map(String::as_str).collect();
            let keys = parse_hotkey_tokens(&key_refs).map_err(|error| error.to_string())?;
            Ok(DesktopToolCall::DesktopHotkey { keys })
        }
        "desktop_scroll" => {
            let direction = parse_direction(&map)?;
            let amount = optional_i64(&map, "amount")?.unwrap_or(3);
            if amount <= 0 || amount > i64::from(i32::MAX) {
                return Err("`amount` must be a positive 32-bit integer".to_owned());
            }
            let target = optional_string(&map, "target")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let image_xy = optional_image_point(&map, "image_xy")?;
            Ok(DesktopToolCall::DesktopScroll {
                direction,
                amount: i32::try_from(amount).map_err(|_| "`amount` is out of range".to_owned())?,
                target,
                image_xy,
            })
        }
        "desktop_inspect_ui" => {
            let limit = optional_i64(&map, "limit")?.unwrap_or(60);
            if limit <= 0 {
                return Err("`limit` must be positive".to_owned());
            }
            let limit = usize::try_from(limit).unwrap_or(usize::MAX).min(150);
            let query = optional_trimmed_string(&map, "query")?;
            let region_image_xy = optional_region_box(&map, "region_image_xy")?;
            let include_popups = optional_bool_or(&map, "include_popups", true)?;
            let include_focused = optional_bool_or(&map, "include_focused", true)?;
            Ok(DesktopToolCall::DesktopInspectUi {
                limit,
                query,
                region_image_xy,
                include_popups,
                include_focused,
            })
        }
        "system_open_app" => {
            let name_or_path = required_string(&map, "name_or_path")?;
            let args = optional_string_array(&map, "args")?;
            Ok(DesktopToolCall::SystemOpenApp { name_or_path, args })
        }
        "system_clipboard" => {
            let action_raw = required_string(&map, "action")?;
            let action = match action_raw.trim().to_ascii_lowercase().as_str() {
                "read" => ClipboardAction::Read,
                "write" => ClipboardAction::Write,
                other => {
                    return Err(format!("`action` must be read or write, got `{other}`"));
                }
            };
            let text = optional_string(&map, "text")?;
            if action == ClipboardAction::Write && text.is_none() {
                return Err("system_clipboard write requires `text`".to_owned());
            }
            Ok(DesktopToolCall::SystemClipboard { action, text })
        }
        "system_shell" => {
            let command = required_string(&map, "command")?;
            let cwd = optional_string(&map, "cwd")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            Ok(DesktopToolCall::SystemShell { command, cwd })
        }
        "desktop_focus_window" => {
            let action_raw = optional_string(&map, "action")?.unwrap_or_else(|| "focus".to_owned());
            let action = match action_raw.trim().to_ascii_lowercase().as_str() {
                "focus" => WindowFocusAction::Focus,
                "list" => WindowFocusAction::List,
                other => {
                    return Err(format!("`action` must be focus or list, got `{other}`"));
                }
            };
            let query = optional_string(&map, "query")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let hwnd = optional_i64(&map, "hwnd")?
                .map(|value| {
                    isize::try_from(value).map_err(|_| "`hwnd` is out of range".to_owned())
                })
                .transpose()?;
            if action == WindowFocusAction::Focus && query.is_none() && hwnd.is_none() {
                return Err("desktop_focus_window focus requires `query` or `hwnd`".to_owned());
            }
            Ok(DesktopToolCall::DesktopFocusWindow {
                action,
                query,
                hwnd,
            })
        }
        "desktop_read_screen_text" => {
            let query = optional_string(&map, "query")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let max_lines = optional_i64(&map, "max_lines")?.unwrap_or(100);
            if max_lines <= 0 {
                return Err("`max_lines` must be positive".to_owned());
            }
            let max_lines = usize::try_from(max_lines.min(200)).unwrap_or(200);
            Ok(DesktopToolCall::DesktopReadScreenText { query, max_lines })
        }
        "desktop_batch" => {
            let goal = optional_string(&map, "goal")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let stop_on_window_change = match map.get("stop_on_window_change") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err("`stop_on_window_change` must be a boolean".to_owned()),
            };
            let raw_steps = match map.get("steps") {
                Some(Value::Array(items)) => items,
                Some(_) => return Err("`steps` must be an array".to_owned()),
                None => return Err("missing required array `steps`".to_owned()),
            };
            if raw_steps.is_empty() || raw_steps.len() > 10 {
                return Err("`steps` must contain between 1 and 10 steps".to_owned());
            }
            let mut steps = Vec::with_capacity(raw_steps.len());
            let mut total_wait_ms = 0u64;
            for (index, raw_step) in raw_steps.iter().enumerate() {
                let step = parse_batch_step(raw_step, index)?;
                if let DesktopBatchStep::Wait { ms } = step {
                    total_wait_ms = total_wait_ms.saturating_add(ms);
                    if total_wait_ms > 10_000 {
                        return Err(
                            "desktop_batch cumulative wait time must not exceed 10000ms".to_owned()
                        );
                    }
                }
                steps.push(step);
            }
            Ok(DesktopToolCall::DesktopBatch {
                goal,
                stop_on_window_change,
                steps,
            })
        }
        "task_update_plan" => {
            let goal = required_string(&map, "goal")?.trim().to_owned();
            let raw_steps = match map.get("steps") {
                Some(Value::Array(items)) => items,
                Some(_) => return Err("`steps` must be an array".to_owned()),
                None => return Err("missing required array `steps`".to_owned()),
            };
            if raw_steps.is_empty() || raw_steps.len() > 8 {
                return Err(
                    "task_update_plan `steps` must contain between 1 and 8 steps".to_owned(),
                );
            }
            let mut steps = Vec::with_capacity(raw_steps.len());
            for raw_step in raw_steps {
                let step_map = raw_step
                    .as_object()
                    .ok_or_else(|| "task_update_plan steps must be objects".to_owned())?;
                let title = required_string(step_map, "title")?.trim().to_owned();
                let status_raw = required_string(step_map, "status")?;
                let status = match status_raw.trim().to_ascii_lowercase().as_str() {
                    "pending" => TaskPlanStatus::Pending,
                    "in_progress" => TaskPlanStatus::InProgress,
                    "done" => TaskPlanStatus::Done,
                    "blocked" => TaskPlanStatus::Blocked,
                    other => {
                        return Err(format!(
                            "`status` must be pending/in_progress/done/blocked, got `{other}`"
                        ));
                    }
                };
                steps.push(TaskPlanStep { title, status });
            }
            let note = optional_string(&map, "note")?
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            Ok(DesktopToolCall::TaskUpdatePlan { goal, steps, note })
        }
        "desktop_zoom_region" => {
            let region_image_xy = optional_region_box(&map, "region_image_xy")?
                .ok_or_else(|| "missing required array `region_image_xy`".to_owned())?;
            if region_image_xy[2] - region_image_xy[0] < 8.0
                || region_image_xy[3] - region_image_xy[1] < 8.0
            {
                return Err(
                    "`region_image_xy` crop width and height must both be at least 8 pixels"
                        .to_owned(),
                );
            }
            let annotate_som = optional_bool_or(&map, "annotate_som", true)?;
            let query = optional_trimmed_string(&map, "query")?;
            let max_marks = optional_i64(&map, "max_marks")?.unwrap_or(40).clamp(1, 80);
            let max_marks = usize::try_from(max_marks).unwrap_or(40);
            Ok(DesktopToolCall::DesktopZoomRegion {
                region_image_xy,
                annotate_som,
                query,
                max_marks,
            })
        }
        "desktop_find_and_act" => {
            let goal = required_string(&map, "goal")?.trim().to_owned();
            let region_hint_image_xy = optional_region_box(&map, "region_hint_image_xy")?;
            let max_steps = optional_i64(&map, "max_steps")?.unwrap_or(5).clamp(1, 5);
            let max_steps = usize::try_from(max_steps).unwrap_or(5);
            Ok(DesktopToolCall::DesktopFindAndAct {
                goal,
                region_hint_image_xy,
                max_steps,
            })
        }
        "ppt_inspect_slide" => {
            let slide_index =
                parse_ppt_slide_index(&map, "slide_index", false, "ppt_inspect_slide")?;
            Ok(DesktopToolCall::PptInspectSlide { slide_index })
        }
        "ppt_edit_slide" => {
            let request = parse_ppt_edit_request(&map)?;
            Ok(DesktopToolCall::PptEditSlide(request))
        }
        "discover_mcp_tools" => {
            let query = optional_string(&map, "query")?
                .map(|value| value.trim().to_owned())
                .unwrap_or_default();
            let limit = optional_i64(&map, "limit")?.unwrap_or(8);
            if !(1..=16).contains(&limit) {
                return Err("`limit` must be between 1 and 16".to_owned());
            }
            let limit = usize::try_from(limit).map_err(|_| "`limit` is out of range".to_owned())?;
            Ok(DesktopToolCall::DiscoverMcpTools { query, limit })
        }
        other => Err(format!("unsupported tool `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str, args: &str) -> FunctionCallRequest {
        FunctionCallRequest {
            call_id: "call_1".to_owned(),
            name: name.to_owned(),
            arguments_json: args.to_owned(),
            item_id: None,
            response_id: None,
        }
    }

    #[test]
    fn registers_exactly_seventeen_core_tools() {
        let definitions = core_tool_definitions();
        assert_eq!(definitions.len(), 17);
        let names: Vec<&str> = definitions.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "desktop_click",
                "desktop_type",
                "desktop_hotkey",
                "desktop_scroll",
                "desktop_inspect_ui",
                "system_open_app",
                "system_clipboard",
                "system_shell",
                "desktop_focus_window",
                "discover_mcp_tools",
                "desktop_read_screen_text",
                "desktop_batch",
                "task_update_plan",
                "desktop_zoom_region",
                "desktop_find_and_act",
                "ppt_inspect_slide",
                "ppt_edit_slide"
            ]
        );
        assert!(definitions
            .iter()
            .all(|tool| tool.parameters["type"] == "object"));
    }

    #[test]
    fn system_open_app_description_guides_url_and_app_launch() {
        let definitions = core_tool_definitions();
        let definition = definitions
            .iter()
            .find(|tool| tool.name == "system_open_app")
            .expect("system_open_app definition");
        assert!(definition.description.contains("http://"));
        assert!(definition.description.contains("https://"));
        assert!(definition.description.contains("https://www.bilibili.com"));
        assert!(definition.description.contains("默认浏览器"));
        assert!(definition.description.contains("应用名"));
        let name_or_path = &definition.parameters["properties"]["name_or_path"];
        let param_description = name_or_path["description"]
            .as_str()
            .expect("name_or_path description");
        assert!(param_description.contains("http://"));
        assert!(param_description.contains("https://"));
        assert!(param_description.contains("默认浏览器"));
        assert!(param_description.contains("应用名"));
        assert!(param_description.contains("路径"));
    }

    #[test]
    fn parses_valid_calls_for_all_tools() {
        let click = parse_tool_call(&request(
            "desktop_click",
            r#"{"target":"保存","button":"double"}"#,
        ))
        .expect("click parses");
        assert!(matches!(
            click,
            DesktopToolCall::DesktopClick {
                ref target,
                button: MouseButton::DoubleLeft,
                approx_xy: None,
                ..
            } if target.as_deref() == Some("保存")
        ));

        let typed = parse_tool_call(&request(
            "desktop_type",
            r#"{"text":"你好","target":"搜索框","press_enter":true,"clear_first":true}"#,
        ))
        .expect("type parses");
        assert!(matches!(
            typed,
            DesktopToolCall::DesktopType {
                ref text,
                press_enter: true,
                clear_first: true,
                ..
            } if text == "你好"
        ));

        let hotkey = parse_tool_call(&request(
            "desktop_hotkey",
            r#"{"keys":["Ctrl","Shift","Esc"]}"#,
        ))
        .expect("hotkey parses");
        assert!(matches!(
            hotkey,
            DesktopToolCall::DesktopHotkey { ref keys }
                if keys == &vec![VirtualKey::Ctrl, VirtualKey::Shift, VirtualKey::Escape]
        ));

        let scroll = parse_tool_call(&request(
            "desktop_scroll",
            r#"{"direction":"down","amount":5,"target":"列表"}"#,
        ))
        .expect("scroll parses");
        assert!(matches!(
            scroll,
            DesktopToolCall::DesktopScroll {
                direction: ScrollDirection::Down,
                amount: 5,
                ref target,
                image_xy: None
            } if target.as_deref() == Some("列表")
        ));

        let inspect = parse_tool_call(&request("desktop_inspect_ui", r#"{"limit":500}"#))
            .expect("inspect parses");
        assert!(matches!(
            inspect,
            DesktopToolCall::DesktopInspectUi {
                limit: 150,
                query: None,
                region_image_xy: None,
                include_popups: true,
                include_focused: true,
            }
        ));

        let open = parse_tool_call(&request(
            "system_open_app",
            r#"{"name_or_path":"notepad.exe","args":["a.txt"]}"#,
        ))
        .expect("open parses");
        assert!(matches!(
            open,
            DesktopToolCall::SystemOpenApp { ref name_or_path, ref args }
                if name_or_path == "notepad.exe" && args == &vec!["a.txt".to_owned()]
        ));

        let clipboard = parse_tool_call(&request(
            "system_clipboard",
            r#"{"action":"write","text":"hello"}"#,
        ))
        .expect("clipboard parses");
        assert!(matches!(
            clipboard,
            DesktopToolCall::SystemClipboard {
                action: ClipboardAction::Write,
                text: Some(ref value)
            } if value == "hello"
        ));

        let shell = parse_tool_call(&request(
            "system_shell",
            r#"{"command":"echo hi","cwd":"C:\\tmp"}"#,
        ))
        .expect("shell parses");
        assert!(matches!(
            shell,
            DesktopToolCall::SystemShell { ref command, cwd: Some(ref dir) }
                if command == "echo hi" && dir == r"C:\tmp"
        ));

        let approx = parse_tool_call(&request(
            "desktop_click",
            r#"{"approx_xy":[500,250],"button":"right"}"#,
        ))
        .expect("approx click parses");
        assert!(matches!(
            approx,
            DesktopToolCall::DesktopClick {
                target: None,
                button: MouseButton::Right,
                approx_xy: Some(NormalizedPoint { x: 500.0, y: 250.0 }),
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_json_and_missing_fields() {
        for (name, args) in [
            ("desktop_click", "not-json"),
            ("desktop_click", "{}"),
            ("desktop_click", r#"{"approx_xy":[2000,0]}"#),
            ("desktop_type", r#"{}"#),
            ("desktop_hotkey", r#"{"keys":[]}"#),
            ("desktop_hotkey", r#"{"keys":["notakey"]}"#),
            ("desktop_scroll", r#"{"direction":"sideways"}"#),
            ("desktop_scroll", r#"{"direction":"up","amount":0}"#),
            ("desktop_inspect_ui", r#"{"limit":0}"#),
            ("system_clipboard", r#"{"action":"write"}"#),
            ("system_clipboard", r#"{"action":"copy"}"#),
            ("system_shell", r#"{"command":"   "}"#),
            ("unknown_tool", r#"{}"#),
        ] {
            let error =
                parse_tool_call(&request(name, args)).expect_err("invalid call must be rejected");
            assert!(!error.is_empty(), "{name} {args}");
        }
    }

    #[test]
    fn summaries_and_classification_targets_are_safe() {
        let call = parse_tool_call(&request("system_shell", r#"{"command":"echo hello"}"#))
            .expect("shell parses");
        assert_eq!(call.tool_name(), "system_shell");
        assert_eq!(call.classification_target(), Some("echo hello"));
        assert!(call.summary().contains("system_shell"));
    }

    #[test]
    fn parses_desktop_focus_window_and_exposes_context_helpers() {
        let focus = parse_tool_call(&request(
            "desktop_focus_window",
            r#"{"action":"focus","query":"QQ"}"#,
        ))
        .expect("focus parses");
        assert_eq!(focus.classification_target(), Some("QQ"));
        match focus {
            DesktopToolCall::DesktopFocusWindow {
                action,
                query,
                hwnd,
            } => {
                assert_eq!(action, WindowFocusAction::Focus);
                assert_eq!(query.as_deref(), Some("QQ"));
                assert_eq!(hwnd, None);
            }
            other => panic!("unexpected call: {other:?}"),
        }
        let list = parse_tool_call(&request("desktop_focus_window", r#"{"action":"list"}"#))
            .expect("list parses");
        assert!(matches!(
            list,
            DesktopToolCall::DesktopFocusWindow {
                action: WindowFocusAction::List,
                ..
            }
        ));
        assert!(parse_tool_call(&request("desktop_focus_window", r#"{}"#)).is_err());
        assert!(parse_tool_call(&request(
            "desktop_focus_window",
            r#"{"action":"focus","hwnd":123}"#,
        ))
        .is_ok());

        let press_enter = parse_tool_call(&request(
            "desktop_type",
            r#"{"text":"hi","press_enter":true}"#,
        ))
        .expect("type parses");
        assert!(press_enter.press_enter());
        assert_eq!(press_enter.hotkey_combo(), None);
        let hotkey = parse_tool_call(&request("desktop_hotkey", r#"{"keys":["ctrl","enter"]}"#))
            .expect("hotkey parses");
        assert!(!hotkey.press_enter());
        assert_eq!(hotkey.hotkey_combo().as_deref(), Some("ctrl+enter"));
    }

    #[test]
    fn parses_image_xy_and_validates_bounds_and_coexistence() {
        let only = parse_tool_call(&request("desktop_click", r#"{"image_xy":[640,400]}"#))
            .expect("image_xy only parses");
        match only {
            DesktopToolCall::DesktopClick {
                target,
                approx_xy,
                image_xy,
                ..
            } => {
                assert_eq!(target, None);
                assert_eq!(approx_xy, None);
                assert_eq!(image_xy, Some(NormalizedPoint { x: 640.0, y: 400.0 }));
            }
            other => panic!("unexpected call: {other:?}"),
        }

        let both = parse_tool_call(&request(
            "desktop_click",
            r#"{"target":"保存","image_xy":[710,186],"approx_xy":[200,300]}"#,
        ))
        .expect("coexisting locators parse");
        let summary = both.summary();
        match both {
            DesktopToolCall::DesktopClick {
                target,
                approx_xy,
                image_xy,
                ..
            } => {
                assert_eq!(target.as_deref(), Some("保存"));
                assert_eq!(image_xy, Some(NormalizedPoint { x: 710.0, y: 186.0 }));
                assert_eq!(approx_xy, Some(NormalizedPoint { x: 200.0, y: 300.0 }));
                assert!(summary.contains("image_xy"));
                assert!(summary.contains("target"));
            }
            other => panic!("unexpected call: {other:?}"),
        }

        for invalid in [
            r#"{"image_xy":[-1,0]}"#,
            r#"{"image_xy":[0,-0.5]}"#,
            r#"{"image_xy":[16385,0]}"#,
            r#"{"image_xy":[640]}"#,
            r#"{"image_xy":[640,400,1]}"#,
            r#"{"image_xy":["x",400]}"#,
            r#"{"image_xy":[1e999,0]}"#,
        ] {
            assert!(
                parse_tool_call(&request("desktop_click", invalid)).is_err(),
                "invalid image_xy must be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn parses_discover_mcp_tools_with_defaults_and_limits() {
        let defaulted =
            parse_tool_call(&request("discover_mcp_tools", "{}")).expect("defaults parse");
        assert_eq!(defaulted.tool_name(), "discover_mcp_tools");
        assert_eq!(defaulted.classification_target(), None);
        assert!(!defaulted.press_enter());
        assert_eq!(defaulted.hotkey_combo(), None);
        assert!(defaulted.summary().contains("discover_mcp_tools"));
        match defaulted {
            DesktopToolCall::DiscoverMcpTools { query, limit } => {
                assert_eq!(query, "");
                assert_eq!(limit, 8);
            }
            other => panic!("unexpected call: {other:?}"),
        }

        let explicit = parse_tool_call(&request(
            "discover_mcp_tools",
            r#"{"query":"  read note  ","limit":3}"#,
        ))
        .expect("explicit values parse");
        match explicit {
            DesktopToolCall::DiscoverMcpTools { query, limit } => {
                assert_eq!(query, "read note");
                assert_eq!(limit, 3);
            }
            other => panic!("unexpected call: {other:?}"),
        }

        for invalid in [
            r#"{"limit":0}"#,
            r#"{"limit":17}"#,
            r#"{"limit":-1}"#,
            r#"{"query":5}"#,
        ] {
            assert!(
                parse_tool_call(&request("discover_mcp_tools", invalid)).is_err(),
                "invalid discover_mcp_tools args must be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn parses_desktop_read_screen_text_defaults_trim_and_clamp() {
        let defaulted =
            parse_tool_call(&request("desktop_read_screen_text", "{}")).expect("defaults parse");
        assert_eq!(defaulted.tool_name(), "desktop_read_screen_text");
        assert_eq!(defaulted.classification_target(), None);
        assert!(!defaulted.press_enter());
        assert_eq!(defaulted.hotkey_combo(), None);
        assert!(defaulted.summary().contains("desktop_read_screen_text"));
        match defaulted {
            DesktopToolCall::DesktopReadScreenText { query, max_lines } => {
                assert_eq!(query, None);
                assert_eq!(max_lines, 100);
            }
            other => panic!("unexpected call: {other:?}"),
        }

        let trimmed = parse_tool_call(&request(
            "desktop_read_screen_text",
            r#"{"query":"  天道超  ","max_lines":500}"#,
        ))
        .expect("query trim and clamp parse");
        match trimmed {
            DesktopToolCall::DesktopReadScreenText { query, max_lines } => {
                assert_eq!(query.as_deref(), Some("天道超"));
                assert_eq!(max_lines, 200);
            }
            other => panic!("unexpected call: {other:?}"),
        }

        let blank_query = parse_tool_call(&request(
            "desktop_read_screen_text",
            r#"{"query":"   ","max_lines":1}"#,
        ))
        .expect("blank query becomes None");
        match blank_query {
            DesktopToolCall::DesktopReadScreenText { query, max_lines } => {
                assert_eq!(query, None);
                assert_eq!(max_lines, 1);
            }
            other => panic!("unexpected call: {other:?}"),
        }

        for invalid in [
            r#"{"max_lines":0}"#,
            r#"{"max_lines":-1}"#,
            r#"{"max_lines":"5"}"#,
            r#"{"query":5}"#,
            "not-json",
        ] {
            assert!(
                parse_tool_call(&request("desktop_read_screen_text", invalid)).is_err(),
                "invalid desktop_read_screen_text args must be rejected: {invalid}"
            );
        }

        let def = core_tool_definitions()
            .into_iter()
            .find(|tool| tool.name == "desktop_read_screen_text")
            .expect("read screen text definition");
        assert!(def.description.contains("OCR"));
        assert!(def.description.contains("image_xy"));
        assert!(def.description.contains("省略 query"));
        assert_eq!(def.parameters["properties"]["max_lines"]["default"], 100);
        assert_eq!(def.parameters["properties"]["max_lines"]["maximum"], 200);
    }

    #[test]
    fn converts_mcp_descriptors_to_tool_definitions_with_schema_fallback() {
        let descriptors = vec![
            McpToolDescriptor {
                server_name: "notes".to_owned(),
                tool_name: "read_note".to_owned(),
                wire_name: "mcp__notes__read_note".to_owned(),
                description: "Read a note".to_owned(),
                input_schema: json!({"type": "object", "properties": {"name": {"type": "string"}}}),
                pinned: true,
            },
            McpToolDescriptor {
                server_name: "notes".to_owned(),
                tool_name: "ping".to_owned(),
                wire_name: "mcp__notes__ping".to_owned(),
                description: "  ".to_owned(),
                input_schema: json!(null),
                pinned: false,
            },
        ];
        let definitions = mcp_descriptors_to_tool_definitions(&descriptors);
        assert_eq!(definitions.len(), 2);
        assert_eq!(definitions[0].name, "mcp__notes__read_note");
        assert_eq!(definitions[0].description, "Read a note");
        assert_eq!(
            definitions[0].parameters["properties"]["name"]["type"],
            "string"
        );
        assert_eq!(definitions[1].name, "mcp__notes__ping");
        assert!(definitions[1].description.contains("ping"));
        assert_eq!(
            definitions[1].parameters,
            json!({"type": "object", "properties": {}})
        );
    }
    #[test]
    fn parses_desktop_scroll_image_xy_and_rejects_invalid() {
        let scroll = parse_tool_call(&request(
            "desktop_scroll",
            r#"{"direction":"down","amount":4,"image_xy":[640,400]}"#,
        ))
        .expect("scroll image_xy parses");
        match scroll {
            DesktopToolCall::DesktopScroll {
                direction: ScrollDirection::Down,
                amount: 4,
                target: None,
                image_xy: Some(point),
            } => {
                assert_eq!(point.x, 640.0);
                assert_eq!(point.y, 400.0);
            }
            other => panic!("unexpected scroll: {other:?}"),
        }
        for invalid in [
            r#"{"direction":"down","image_xy":[640,400,1]}"#,
            r#"{"direction":"down","image_xy":[-1,0]}"#,
            r#"{"direction":"down","image_xy":[20000,0]}"#,
            r#"{"direction":"down","image_xy":"x"}"#,
        ] {
            assert!(parse_tool_call(&request("desktop_scroll", invalid)).is_err());
        }
    }

    #[test]
    fn parses_desktop_batch_and_rejects_invalid_boundaries() {
        let batch = parse_tool_call(&request(
            "desktop_batch",
            r#"{"goal":"demo","stop_on_window_change":false,"steps":[
                {"op":"click","target":"保存","image_xy":[100,200]},
                {"op":"wait","ms":120},
                {"op":"type","text":"你好","press_enter":true},
                {"op":"hotkey","keys":["ctrl","f"]},
                {"op":"scroll","direction":"down","amount":2,"image_xy":[300,400]},
                {"op":"focus_window","query":"QQ"},
                {"op":"open_app","name_or_path":"notepad.exe","args":["a.txt"]}
            ]}"#,
        ))
        .expect("batch parses");
        match batch {
            DesktopToolCall::DesktopBatch {
                goal,
                stop_on_window_change,
                steps,
            } => {
                assert_eq!(goal.as_deref(), Some("demo"));
                assert!(!stop_on_window_change);
                assert_eq!(steps.len(), 7);
                assert_eq!(steps[0].op_name(), "click");
                assert!(steps[0].to_tool_call().is_some());
                assert!(matches!(steps[1], DesktopBatchStep::Wait { ms: 120 }));
                assert!(steps[1].to_tool_call().is_none());
                assert_eq!(steps[2].op_name(), "type");
            }
            other => panic!("unexpected batch: {other:?}"),
        }
        let defaulted = parse_tool_call(&request(
            "desktop_batch",
            r#"{"steps":[{"op":"wait","ms":50}]}"#,
        ))
        .expect("default stop_on_window_change");
        assert!(matches!(
            defaulted,
            DesktopToolCall::DesktopBatch {
                stop_on_window_change: true,
                ..
            }
        ));

        let too_many_steps = format!(
            r#"{{"steps":[{}]}}"#,
            (0..11)
                .map(|_| r#"{"op":"wait","ms":50}"#)
                .collect::<Vec<_>>()
                .join(",")
        );
        let over_wait =
            r#"{"steps":[{"op":"wait","ms":5000},{"op":"wait","ms":5000},{"op":"wait","ms":50}]}"#;
        for invalid in [
            r#"{"steps":[]}"#.to_owned(),
            too_many_steps,
            over_wait.to_owned(),
            r#"{"steps":[{"op":"wait","ms":49}]}"#.to_owned(),
            r#"{"steps":[{"op":"wait","ms":5001}]}"#.to_owned(),
            r#"{"steps":[{"op":"wait"}]}"#.to_owned(),
            r#"{"steps":[{"op":"system_shell","command":"echo hi"}]}"#.to_owned(),
            r#"{"steps":[{"op":"bogus"}]}"#.to_owned(),
            r#"{"steps":[{"op":"click"}]}"#.to_owned(),
            r#"{"steps":[{"op":"wait","ms":100}],"stop_on_window_change":"no"}"#.to_owned(),
            r#"{"steps":"not-array"}"#.to_owned(),
        ] {
            assert!(
                parse_tool_call(&request("desktop_batch", &invalid)).is_err(),
                "invalid desktop_batch args must be rejected: {invalid}"
            );
        }
        let too_many = format!(
            r#"{{"steps":[{}]}}"#,
            (0..11)
                .map(|_| r#"{"op":"wait","ms":50}"#)
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(parse_tool_call(&request("desktop_batch", &too_many)).is_err());
    }

    #[test]
    fn parses_task_update_plan_and_validates_steps() {
        let plan = parse_tool_call(&request(
            "task_update_plan",
            r#"{"goal":"制作封面","steps":[{"title":"收集素材","status":"done"},{"title":"排版","status":"in_progress"},{"title":"导出","status":"pending"}],"note":"先确认字体"}"#,
        ))
        .expect("plan parses");
        match plan {
            DesktopToolCall::TaskUpdatePlan { goal, steps, note } => {
                assert_eq!(goal, "制作封面");
                assert_eq!(steps.len(), 3);
                assert_eq!(steps[0].status, TaskPlanStatus::Done);
                assert_eq!(steps[1].status, TaskPlanStatus::InProgress);
                assert_eq!(steps[2].status, TaskPlanStatus::Pending);
                assert_eq!(note.as_deref(), Some("先确认字体"));
                assert_eq!(steps[1].status.marker(), "[>]");
            }
            other => panic!("unexpected plan: {other:?}"),
        }
        for invalid in [
            r#"{"goal":"x","steps":[]}"#,
            r#"{"goal":"","steps":[{"title":"a","status":"pending"}]}"#,
            r#"{"goal":"x","steps":[{"title":"a","status":"unknown"}]}"#,
            r#"{"goal":"x","steps":[{"status":"pending"}]}"#,
            r#"{"goal":"x","steps":[{"title":"a","status":"pending"},{"title":"b","status":"done"},{"title":"c","status":"done"},{"title":"d","status":"done"},{"title":"e","status":"done"},{"title":"f","status":"done"},{"title":"g","status":"done"},{"title":"h","status":"done"},{"title":"i","status":"done"}]}"#,
        ] {
            assert!(
                parse_tool_call(&request("task_update_plan", invalid)).is_err(),
                "invalid task_update_plan args must be rejected: {invalid}"
            );
        }
        let defs = core_tool_definitions();
        let batch_def = defs
            .iter()
            .find(|tool| tool.name == "desktop_batch")
            .expect("batch definition");
        assert_eq!(batch_def.parameters["properties"]["steps"]["minItems"], 1);
        assert_eq!(batch_def.parameters["properties"]["steps"]["maxItems"], 10);
        let plan_def = defs
            .iter()
            .find(|tool| tool.name == "task_update_plan")
            .expect("plan definition");
        assert_eq!(plan_def.parameters["properties"]["steps"]["maxItems"], 8);
    }
    #[test]
    fn parses_upgraded_desktop_inspect_ui_options_and_defaults() {
        let defaulted =
            parse_tool_call(&request("desktop_inspect_ui", "{}")).expect("defaults parse");
        match defaulted {
            DesktopToolCall::DesktopInspectUi {
                limit,
                query,
                region_image_xy,
                include_popups,
                include_focused,
            } => {
                assert_eq!(limit, 60);
                assert!(query.is_none());
                assert!(region_image_xy.is_none());
                assert!(include_popups);
                assert!(include_focused);
            }
            other => panic!("unexpected inspect: {other:?}"),
        }
        let parsed = parse_tool_call(&request(
            "desktop_inspect_ui",
            r#"{"limit":500,"query":" 背景格式 ","region_image_xy":[800,600,100,200],"include_popups":false,"include_focused":false}"#,
        ))
        .expect("explicit options parse");
        match parsed {
            DesktopToolCall::DesktopInspectUi {
                limit,
                query,
                region_image_xy,
                include_popups,
                include_focused,
            } => {
                assert_eq!(limit, 150);
                assert_eq!(query.as_deref(), Some("背景格式"));
                assert_eq!(region_image_xy, Some([100.0, 200.0, 800.0, 600.0]));
                assert!(!include_popups);
                assert!(!include_focused);
            }
            other => panic!("unexpected inspect: {other:?}"),
        }
        for invalid in [
            r#"{"region_image_xy":[1,2,3]}"#,
            r#"{"region_image_xy":[1,2,3,-4]}"#,
            r#"{"region_image_xy":[1,2,3,20000]}"#,
            r#"{"include_popups":"yes"}"#,
        ] {
            assert!(parse_tool_call(&request("desktop_inspect_ui", invalid)).is_err());
        }
    }

    #[test]
    fn parses_desktop_zoom_region_and_rejects_invalid_boundaries() {
        let parsed = parse_tool_call(&request(
            "desktop_zoom_region",
            r#"{"region_image_xy":[500,400,100,100],"annotate_som":false,"query":"红","max_marks":500}"#,
        ))
        .expect("zoom parse");
        match parsed {
            DesktopToolCall::DesktopZoomRegion {
                region_image_xy,
                annotate_som,
                query,
                max_marks,
            } => {
                assert_eq!(region_image_xy, [100.0, 100.0, 500.0, 400.0]);
                assert!(!annotate_som);
                assert_eq!(query.as_deref(), Some("红"));
                assert_eq!(max_marks, 80);
            }
            other => panic!("unexpected zoom: {other:?}"),
        }
        let defaulted = parse_tool_call(&request(
            "desktop_zoom_region",
            r#"{"region_image_xy":[10,20,100,100],"max_marks":0}"#,
        ))
        .expect("clamped defaults");
        assert!(matches!(
            defaulted,
            DesktopToolCall::DesktopZoomRegion {
                annotate_som: true,
                max_marks: 1,
                ..
            }
        ));
        for invalid in [
            r#"{}"#,
            r#"{"region_image_xy":[1,1,5,20]}"#,
            r#"{"region_image_xy":[1,1,20,5]}"#,
            r#"{"region_image_xy":[1,1,2,3,4]}"#,
            r#"{"region_image_xy":[0,0,-1,50]}"#,
            r#"{"region_image_xy":[0,0,20000,50]}"#,
            r#"{"region_image_xy":[0,0,50,50],"annotate_som":"no"}"#,
        ] {
            assert!(parse_tool_call(&request("desktop_zoom_region", invalid)).is_err());
        }
    }

    #[test]
    fn parses_desktop_find_and_act_and_clamps_max_steps() {
        let parsed = parse_tool_call(&request(
            "desktop_find_and_act",
            r#"{"goal":"打开设置背景格式","region_hint_image_xy":[900,900,100,100],"max_steps":99}"#,
        ))
        .expect("find_and_act parse");
        match parsed {
            DesktopToolCall::DesktopFindAndAct {
                goal,
                region_hint_image_xy,
                max_steps,
            } => {
                assert_eq!(goal, "打开设置背景格式");
                assert_eq!(region_hint_image_xy, Some([100.0, 100.0, 900.0, 900.0]));
                assert_eq!(max_steps, 5);
            }
            other => panic!("unexpected find_and_act: {other:?}"),
        }
        let defaulted = parse_tool_call(&request(
            "desktop_find_and_act",
            r#"{"goal":"查字体颜色","max_steps":0}"#,
        ))
        .expect("defaults parse");
        assert!(matches!(
            defaulted,
            DesktopToolCall::DesktopFindAndAct {
                max_steps: 1,
                region_hint_image_xy: None,
                ..
            }
        ));
        assert!(parse_tool_call(&request("desktop_find_and_act", r#"{}"#)).is_err());
        assert!(parse_tool_call(&request("desktop_find_and_act", r#"{"goal":"   "}"#)).is_err());
    }
    #[test]
    fn ppt_tool_definitions_expose_object_tree_and_declarative_schema() {
        let definitions = core_tool_definitions();
        assert_eq!(definitions.len(), 17);
        let inspect = definitions
            .iter()
            .find(|tool| tool.name == "ppt_inspect_slide")
            .expect("ppt_inspect_slide definition");
        assert_eq!(
            inspect.parameters["properties"]["slide_index"]["minimum"],
            1
        );
        assert!(inspect.description.contains("PowerPoint"));
        let edit = definitions
            .iter()
            .find(|tool| tool.name == "ppt_edit_slide")
            .expect("ppt_edit_slide definition");
        let operations = &edit.parameters["properties"]["operations"];
        assert_eq!(operations["minItems"], 1);
        assert_eq!(operations["maxItems"], 30);
        let op_enum = operations["items"]["properties"]["op"]["enum"]
            .as_array()
            .expect("op enum");
        for expected in [
            "set_background",
            "update_shape",
            "add_textbox",
            "add_shape",
            "add_image",
            "delete_shape",
            "add_slide",
            "select_slide",
        ] {
            assert!(
                op_enum.iter().any(|value| value == expected),
                "missing ppt op {expected}"
            );
        }
        assert_eq!(edit.parameters["required"][0], "operations");
    }

    #[test]
    fn parses_ppt_inspect_and_ppt_edit_calls_strictly() {
        let inspect_default = parse_tool_call(&request("ppt_inspect_slide", "{}"))
            .expect("ppt_inspect_slide default parse");
        assert_eq!(
            inspect_default,
            DesktopToolCall::PptInspectSlide { slide_index: None }
        );
        let inspect_two = parse_tool_call(&request("ppt_inspect_slide", r##"{"slide_index":2}"##))
            .expect("ppt_inspect_slide index parse");
        assert_eq!(
            inspect_two,
            DesktopToolCall::PptInspectSlide {
                slide_index: Some(2)
            }
        );
        for invalid in [
            r##"{"slide_index":0}"##,
            r##"{"slide_index":-1}"##,
            r##"{"slide_index":1.5}"##,
            r##"{"slide_index":"2"}"##,
        ] {
            assert!(
                parse_tool_call(&request("ppt_inspect_slide", invalid)).is_err(),
                "invalid inspect args must fail: {invalid}"
            );
        }

        let edit_json = r##"{
            "slide_index": 2,
            "auto_launch": false,
            "operations": [
                {"op":"set_background","color_hex":"#0B0D14"},
                {"op":"set_background","gradient":{"style":"linear","angle_deg":45,"stops":[{"position":0,"color_hex":"#6E1111"},{"position":1,"color_hex":"#FFD166"}]}},
                {"op":"update_shape","shape_id":2,"text":"新标题","font_name":"微软雅黑","font_size_pt":54,"bold":true,"italic":false,"font_color_hex":"#FFFFFF","align":"center","left_pt":80,"top_pt":100,"width_pt":800,"height_pt":120,"fill_color_hex":"none","fill_transparency":0.2,"line_color_hex":"#112233","line_weight_pt":1.5,"shadow":false,"z_order":"bring_to_front"},
                {"op":"update_shape","shape_name":"Card","fill_color_hex":"#6E1111","line_color_hex":"none","z_order":"send_to_back"},
                {"op":"add_textbox","text":"Hello","left_pt":10,"top_pt":20,"width_pt":300,"height_pt":60,"font_name":"黑体","font_size_pt":32,"bold":true,"italic":true,"font_color_hex":"#FFD166","align":"left","fill_color_hex":"none","fill_transparency":0.0,"line_color_hex":"none","line_weight_pt":0.0,"z_order":"bring_to_front"},
                {"op":"add_shape","kind":"rounded_rectangle","left_pt":10,"top_pt":20,"width_pt":200,"height_pt":80,"text":"Card","font_name":"Microsoft YaHei","font_size_pt":24,"bold":false,"italic":true,"font_color_hex":"#FFFFFF","align":"center","fill_color_hex":"#112233","fill_transparency":0.15,"line_color_hex":"#FFD166","line_weight_pt":1.0,"shadow":true,"z_order":"send_to_back"},
                {"op":"add_shape","kind":"line","left_pt":0,"top_pt":100,"width_pt":500,"height_pt":0,"line_color_hex":"#FFFFFF","line_weight_pt":2.0},
                {"op":"add_image","path":"C:/tmp/cover.png","left_pt":0,"top_pt":0,"width_pt":400,"height_pt":300,"z_order":"send_to_back"},
                {"op":"add_image","path":"C:/tmp/cover.png","left_pt":10,"top_pt":20},
                {"op":"delete_shape","shape_name":"Old"},
                {"op":"add_slide","layout":"title_content"},
                {"op":"add_slide","layout":"blank","select":false},
                {"op":"select_slide","slide_index":3}
            ]
        }"##;
        let parsed =
            parse_tool_call(&request("ppt_edit_slide", edit_json)).expect("ppt edit parse");
        let DesktopToolCall::PptEditSlide(edit) = parsed else {
            panic!("expected PptEditSlide");
        };
        assert_eq!(edit.slide_index, Some(2));
        assert!(!edit.auto_launch);
        assert_eq!(edit.operations.len(), 13);
        assert_eq!(edit.operations[0].op_name(), "set_background");
        assert!(matches!(
            &edit.operations[0],
            PptEditOp::SetBackground {
                color_hex: Some(color),
                gradient: None
            } if color == "#0B0D14"
        ));
        assert!(matches!(
            &edit.operations[1],
            PptEditOp::SetBackground {
                color_hex: None,
                gradient: Some(PptGradientSpec {
                    style: PptGradientStyle::Linear,
                    angle_deg: Some(45.0),
                    stops
                })
            } if stops.len() == 2
        ));
        match &edit.operations[2] {
            PptEditOp::UpdateShape {
                shape_id,
                shape_name,
                text,
                font_name,
                font_size_pt,
                bold,
                italic,
                align,
                fill_color_hex,
                fill_transparency,
                line_color_hex,
                shadow,
                z_order,
                ..
            } => {
                assert_eq!(*shape_id, Some(2));
                assert!(shape_name.is_none());
                assert_eq!(text.as_deref(), Some("新标题"));
                assert_eq!(font_name.as_deref(), Some("微软雅黑"));
                assert_eq!(*font_size_pt, Some(54.0));
                assert_eq!(*bold, Some(true));
                assert_eq!(*italic, Some(false));
                assert_eq!(*align, Some(PptTextAlign::Center));
                assert_eq!(fill_color_hex.as_deref(), Some("none"));
                assert_eq!(*fill_transparency, Some(0.2));
                assert_eq!(line_color_hex.as_deref(), Some("#112233"));
                assert_eq!(*shadow, Some(false));
                assert_eq!(*z_order, Some(PptZOrder::BringToFront));
            }
            other => panic!("unexpected update_shape: {other:?}"),
        }
        assert!(matches!(
            &edit.operations[3],
            PptEditOp::UpdateShape {
                shape_id: None,
                shape_name: Some(name),
                line_color_hex: Some(line),
                z_order: Some(PptZOrder::SendToBack),
                ..
            } if name == "Card" && line == "none"
        ));
        assert!(matches!(
            &edit.operations[5],
            PptEditOp::AddShape {
                kind: PptShapeKind::RoundedRectangle,
                italic: Some(true),
                shadow: Some(true),
                z_order: Some(PptZOrder::SendToBack),
                ..
            }
        ));
        assert!(matches!(
            &edit.operations[6],
            PptEditOp::AddShape {
                kind: PptShapeKind::Line,
                height_pt,
                ..
            } if *height_pt == 0.0
        ));
        assert!(matches!(
            &edit.operations[7],
            PptEditOp::AddImage {
                width_pt: Some(400.0),
                height_pt: Some(300.0),
                z_order: Some(PptZOrder::SendToBack),
                ..
            }
        ));
        assert!(matches!(
            &edit.operations[8],
            PptEditOp::AddImage {
                width_pt: None,
                height_pt: None,
                ..
            }
        ));
        assert!(matches!(
            &edit.operations[9],
            PptEditOp::DeleteShape {
                shape_id: None,
                shape_name: Some(name)
            } if name == "Old"
        ));
        assert!(matches!(
            &edit.operations[10],
            PptEditOp::AddSlide {
                layout: Some(PptSlideLayout::TitleContent),
                select: true
            }
        ));
        assert!(matches!(
            &edit.operations[11],
            PptEditOp::AddSlide {
                layout: Some(PptSlideLayout::Blank),
                select: false
            }
        ));
        assert!(matches!(
            &edit.operations[12],
            PptEditOp::SelectSlide { slide_index: 3 }
        ));

        // Defaults: auto_launch = true, select = true, layout = None.
        let defaulted = parse_tool_call(&request(
            "ppt_edit_slide",
            r##"{"operations":[{"op":"add_slide"},{"op":"set_background","color_hex":"#abc"}]}"##,
        ))
        .expect("defaults parse");
        match defaulted {
            DesktopToolCall::PptEditSlide(request) => {
                assert!(request.auto_launch);
                assert!(request.slide_index.is_none());
                assert!(matches!(
                    request.operations[0],
                    PptEditOp::AddSlide {
                        layout: None,
                        select: true
                    }
                ));
                assert!(matches!(
                    &request.operations[1],
                    PptEditOp::SetBackground {
                        color_hex: Some(color),
                        ..
                    } if color == "#abc"
                ));
            }
            other => panic!("unexpected defaulted edit: {other:?}"),
        }

        // Summary stays bounded and sanitized even for the maximum 30 operations.
        let ops = vec![r##"{"op":"select_slide","slide_index":1}"##; 30].join(",");
        let many = parse_tool_call(&request(
            "ppt_edit_slide",
            &format!(r##"{{"operations":[{ops}]}}"##),
        ))
        .expect("30 ops parse");
        let summary = many.summary();
        assert!(summary.contains("ppt_edit_slide"));
        assert!(summary.contains("ops=30"));
        assert!(
            summary.chars().count() <= 300,
            "summary too long: {summary}"
        );
        assert!(summary.contains("select_slide"));
        assert!(!summary.contains("text="));
    }

    #[test]
    fn rejects_invalid_ppt_edit_arguments_before_execution() {
        let invalid = vec![
            r##"{}"##,
            r##"{"operations":[]}"##,
            r##"{"slide_index":0,"operations":[{"op":"select_slide","slide_index":1}]}"##,
            r##"{"auto_launch":"no","operations":[{"op":"select_slide","slide_index":1}]}"##,
            r##"{"operations":[{"op":"set_background"}]}"##,
            r##"{"operations":[{"op":"set_background","color_hex":"#123456","gradient":{"style":"linear","stops":[{"position":0,"color_hex":"#000000"},{"position":1,"color_hex":"#FFFFFF"}]}}]}"##,
            r##"{"operations":[{"op":"set_background","color_hex":"#12"}]}"##,
            r##"{"operations":[{"op":"set_background","color_hex":"#GGGGGG"}]}"##,
            r##"{"operations":[{"op":"set_background","gradient":{"style":"diagonal","stops":[{"position":0,"color_hex":"#000000"},{"position":1,"color_hex":"#FFFFFF"}]}}]}"##,
            r##"{"operations":[{"op":"set_background","gradient":{"style":"radial","stops":[{"position":0,"color_hex":"#000000"}]}}]}"##,
            r##"{"operations":[{"op":"set_background","gradient":{"style":"radial","stops":[{"position":0,"color_hex":"#000000"},{"position":1,"color_hex":"#FFFFFF"},{"position":0.5,"color_hex":"#111111"},{"position":0.6,"color_hex":"#222222"},{"position":0.7,"color_hex":"#333333"},{"position":0.8,"color_hex":"#444444"},{"position":0.9,"color_hex":"#555555"}]}}]}"##,
            r##"{"operations":[{"op":"set_background","gradient":{"style":"radial","stops":[{"position":1.5,"color_hex":"#000000"},{"position":1,"color_hex":"#FFFFFF"}]}}]}"##,
            r##"{"operations":[{"op":"set_background","gradient":{"style":"radial","stops":[{"position":0,"color_hex":"#000000"},{"position":1,"color_hex":"zzz"}]}}]}"##,
            r##"{"operations":[{"op":"update_shape","text":"x"}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":0,"text":"x"}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_name":"   ","text":"x"}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"fill_transparency":1.1}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"fill_transparency":-0.1}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"width_pt":-5}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"height_pt":-0.1}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"fill_color_hex":"#12"}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"font_color_hex":"none"}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"font_size_pt":0}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"line_weight_pt":-1}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"z_order":"top"}]}"##,
            r##"{"operations":[{"op":"update_shape","shape_id":1,"align":"middle"}]}"##,
            r##"{"operations":[{"op":"add_textbox","left_pt":0,"top_pt":0,"width_pt":10,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_textbox","text":"x","left_pt":0,"top_pt":0,"width_pt":0,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_textbox","text":"x","left_pt":0,"top_pt":0,"width_pt":-1,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_textbox","text":"x","left_pt":0,"top_pt":0,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_shape","left_pt":0,"top_pt":0,"width_pt":10,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_shape","kind":"star","left_pt":0,"top_pt":0,"width_pt":10,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_shape","kind":"oval","left_pt":0,"top_pt":0,"width_pt":0,"height_pt":10}]}"##,
            r##"{"operations":[{"op":"add_shape","kind":"line","left_pt":0,"top_pt":0,"width_pt":-2,"height_pt":0}]}"##,
            r##"{"operations":[{"op":"add_image","path":"   ","left_pt":0,"top_pt":0}]}"##,
            r##"{"operations":[{"op":"add_image","path":"a.png","left_pt":0,"top_pt":0,"width_pt":-1}]}"##,
            r##"{"operations":[{"op":"add_image","path":"a.png","left_pt":0,"top_pt":0,"width_pt":0}]}"##,
            r##"{"operations":[{"op":"add_image","path":"a.png","top_pt":0}]}"##,
            r##"{"operations":[{"op":"delete_shape"}]}"##,
            r##"{"operations":[{"op":"add_slide","layout":"grid"}]}"##,
            r##"{"operations":[{"op":"select_slide","slide_index":0}]}"##,
            r##"{"operations":[{"op":"select_slide"}]}"##,
            r##"{"operations":[{"op":"unknown_op"}]}"##,
            r##"{"operations":[{"op":"add_textbox","text":"x","left_pt":0,"top_pt":0,"width_pt":1e999,"height_pt":10}]}"##,
        ];
        for payload in invalid {
            let result = parse_tool_call(&request("ppt_edit_slide", payload));
            assert!(
                result.is_err(),
                "invalid ppt_edit_slide must be rejected: {payload}"
            );
        }
        let too_many = vec![r##"{"op":"select_slide","slide_index":1}"##; 31].join(",");
        let too_many_payload = format!(r##"{{"operations":[{too_many}]}}"##);
        assert!(parse_tool_call(&request("ppt_edit_slide", &too_many_payload)).is_err());
    }
    #[test]
    fn ppt_tools_reject_non_ascii_colors_without_panicking() {
        let colors = ["红", "红色", "＃１２３", "🎨"];
        for color in colors {
            let payloads = [
                json!({"operations":[{"op":"set_background","color_hex": color}]}),
                json!({"operations":[{"op":"update_shape","shape_id":1,"fill_color_hex": color}]}),
                json!({"operations":[{"op":"update_shape","shape_id":1,"line_color_hex": color}]}),
                json!({"operations":[{"op":"update_shape","shape_id":1,"font_color_hex": color}]}),
                json!({"operations":[{"op":"set_background","gradient":{"style":"linear","stops":[{"position":0,"color_hex":color},{"position":1,"color_hex":"#FFFFFF"}]}}]}),
            ];
            for payload in payloads {
                let result = parse_tool_call(&request("ppt_edit_slide", &payload.to_string()));
                assert!(
                    result.is_err(),
                    "non-ASCII color `{color}` must be rejected: {payload}"
                );
                let message = result.expect_err("must reject").to_string();
                let lower = message.to_ascii_lowercase();
                assert!(
                    lower.contains("hex") || lower.contains("color"),
                    "unexpected error message for `{color}`: {message}"
                );
            }
        }
    }
}
