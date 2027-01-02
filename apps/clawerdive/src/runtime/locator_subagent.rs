//! Isolated short-context localizer subagent helpers.
//!
//! The subagent runs on a fresh realtime connection with a strict 7-tool
//! GUI-only whitelist, a compact system prompt and a hard step cap. This module
//! keeps the whitelist, prompt/session construction and cancellation wait
//! wrappers out of the main engine.

use dive_core::config::VadMode;
use dive_providers::realtime::{
    RealtimeEvent, RealtimeEventStream, RealtimeModality, RealtimeSessionConfig, ToolDefinition,
};
use tokio_util::sync::CancellationToken;

use super::tools::core_tool_definitions;

/// Hard cap on subagent localization/action steps.
pub const SUBAGENT_MAX_STEPS_HARD_CAP: usize = 5;

/// Strict GUI-only tool whitelist exposed to the isolated locator subagent.
pub const SUBAGENT_ALLOWED_TOOL_NAMES: &[&str] = &[
    "desktop_inspect_ui",
    "desktop_zoom_region",
    "desktop_read_screen_text",
    "desktop_click",
    "desktop_type",
    "desktop_hotkey",
    "desktop_scroll",
];

/// Whether a tool name is allowed inside the isolated locator subagent.
pub fn is_subagent_tool_allowed(tool_name: &str) -> bool {
    SUBAGENT_ALLOWED_TOOL_NAMES.contains(&tool_name)
}

/// Return only the 7 allowed GUI localization tools for the sub connection.
pub fn subagent_tool_definitions() -> Vec<ToolDefinition> {
    core_tool_definitions()
        .into_iter()
        .filter(|definition| is_subagent_tool_allowed(&definition.name))
        .collect()
}

/// Compact one-goal system prompt for the isolated locator subagent.
pub fn build_subagent_system_prompt(goal: &str, max_steps: usize) -> String {
    let budget = max_steps.clamp(1, SUBAGENT_MAX_STEPS_HARD_CAP);
    format!(
        "你是单点桌面定位与微操作专家，最多有 {budget} 步预算，只负责完成这一个目标 `{goal}`：优先用 desktop_inspect_ui(region/query) 或 desktop_zoom_region 看清控件/编号，或在 Office 里用 Alt+Q 搜索功能，完成点击/触发后立刻用 1~2 句简明中文汇报实际落点与结果并停止，不要做超出目标的额外操作。你仅可使用这些可视化工具：desktop_inspect_ui、desktop_zoom_region、desktop_read_screen_text、desktop_click、desktop_type、desktop_hotkey、desktop_scroll；禁止任何脚本、批量执行、打开应用或任务规划工具。"
    )
}

/// Build the isolated realtime session config for one locator subagent run.
pub fn build_subagent_session_config(goal: &str, max_steps: usize) -> RealtimeSessionConfig {
    RealtimeSessionConfig {
        modalities: vec![RealtimeModality::Text],
        instructions: Some(build_subagent_system_prompt(goal, max_steps)),
        voice: None,
        input_audio_format: None,
        vad_mode: VadMode::SemanticVad,
        tools: subagent_tool_definitions(),
    }
}

/// Cancellation-aware event wait for the isolated subagent event stream.
pub enum SubagentEventWait {
    Event(Option<RealtimeEvent>),
    Aborted,
}

/// Wait for the next subagent event while immediately honoring physical/user
/// cancellation tokens.
pub async fn wait_for_subagent_event(
    events: &mut RealtimeEventStream,
    kill_token: &CancellationToken,
    abort_signal: &CancellationToken,
) -> SubagentEventWait {
    tokio::select! {
        biased;
        _ = kill_token.cancelled() => SubagentEventWait::Aborted,
        _ = abort_signal.cancelled() => SubagentEventWait::Aborted,
        event = events.recv() => SubagentEventWait::Event(event),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_exposes_exactly_seven_gui_tools_and_blocks_recursion_shell_batch() {
        let definitions = subagent_tool_definitions();
        let names: Vec<&str> = definitions.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names.len(), 7);
        for allowed in SUBAGENT_ALLOWED_TOOL_NAMES {
            assert!(names.contains(allowed), "missing allowed tool {allowed}");
        }
        for forbidden in [
            "desktop_find_and_act",
            "desktop_batch",
            "system_shell",
            "system_open_app",
            "task_update_plan",
            "discover_mcp_tools",
            "system_clipboard",
            "desktop_focus_window",
        ] {
            assert!(
                !names.contains(&forbidden),
                "forbidden tool exposed: {forbidden}"
            );
            assert!(!is_subagent_tool_allowed(forbidden));
        }
        let session = build_subagent_session_config("打开设置背景格式面板", 99);
        assert_eq!(session.tools.len(), 7);
        assert_eq!(session.modalities, vec![RealtimeModality::Text]);
        let prompt = session.instructions.unwrap_or_default();
        assert!(prompt.contains("打开设置背景格式面板"));
        assert!(prompt.contains("5 步预算"));
        assert!(prompt.contains("单点桌面定位与微操作专家"));
        assert!(prompt.contains("desktop_zoom_region"));
        assert!(!prompt.contains("desktop_find_and_act"));
    }
}
