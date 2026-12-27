//! Phase 1 core desktop tool definitions and argument parsing.

use dive_mcp::McpToolDescriptor;
use dive_providers::realtime::{FunctionCallRequest, ToolDefinition};
use dive_windows::{
    parse_hotkey_tokens, MouseButton, NormalizedPoint, ScrollDirection, VirtualKey,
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
    },
    DesktopInspectUi {
        limit: usize,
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
            } => format!(
                "desktop_scroll direction={direction:?} amount={amount} target={target:?}"
            ),
            Self::DesktopInspectUi { limit } => format!("desktop_inspect_ui limit={limit}"),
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
        };
        truncate_text(&raw, 300)
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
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
            description: "Scroll a target area or the current focus."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                    "amount": {"type": "integer", "minimum": 1, "default": 3},
                    "target": {"type": "string"}
                },
                "required": ["direction"]
            }),
        },
        ToolDefinition {
            name: "desktop_inspect_ui".to_owned(),
            description: "Read a bounded UI Automation snapshot of the foreground window."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 150, "default": 50}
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
            Ok(DesktopToolCall::DesktopScroll {
                direction,
                amount: i32::try_from(amount).map_err(|_| "`amount` is out of range".to_owned())?,
                target,
            })
        }
        "desktop_inspect_ui" => {
            let limit = optional_i64(&map, "limit")?.unwrap_or(50);
            if limit <= 0 {
                return Err("`limit` must be positive".to_owned());
            }
            let limit = usize::try_from(limit).unwrap_or(usize::MAX).min(150);
            Ok(DesktopToolCall::DesktopInspectUi { limit })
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
    fn registers_exactly_eleven_core_tools() {
        let definitions = core_tool_definitions();
        assert_eq!(definitions.len(), 11);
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
                "desktop_read_screen_text"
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
                ref target
            } if target.as_deref() == Some("列表")
        ));

        let inspect = parse_tool_call(&request("desktop_inspect_ui", r#"{"limit":500}"#))
            .expect("inspect parses");
        assert!(matches!(
            inspect,
            DesktopToolCall::DesktopInspectUi { limit: 150 }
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
}
