//! Platform-independent native window metadata and query ranking.

use crate::coords::MonitorRect;
use crate::error::WindowsError;

/// Snapshot of a top-level native window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub process_name: String,
    pub bounds: MonitorRect,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_foreground: bool,
}

/// One ranked window query match with confidence in `[0.0, 1.0]`.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowMatch {
    pub window: WindowInfo,
    pub score: f64,
}

/// Platform abstraction over native window enumeration and foregrounding.
pub trait WindowManager: Send + Sync {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowsError>;
    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, WindowsError>;
    fn focus_by_query(&self, query: &str) -> Result<WindowInfo, WindowsError>;

    /// Cheap foreground-window lookup. The default adapter scans
    /// `list_windows()` so existing mock implementations keep working; native
    /// implementations should override it with a single-handle query.
    fn foreground_window(&self) -> Result<Option<WindowInfo>, WindowsError> {
        Ok(self
            .list_windows()?
            .into_iter()
            .find(|window| window.is_foreground))
    }
}

fn normalize_query(raw: &str) -> String {
    raw.trim().to_lowercase()
}

fn strip_exe(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if let Some(stripped) = lower.strip_suffix(".exe") {
        stripped.to_owned()
    } else {
        lower
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

const APP_ALIAS_GROUPS: &[&[&str]] = &[
    &["微信", "weixin", "wechat"],
    &["记事本", "notepad"],
    &["计算器", "calc", "calculator"],
    &["资源管理器", "explorer"],
    &["浏览器", "msedge", "chrome"],
];

fn expand_alias_variants(term: &str) -> Vec<String> {
    let normalized = term.trim().to_lowercase();
    if normalized.is_empty() {
        return Vec::new();
    }
    let mut variants = vec![normalized.clone()];
    if let Some(group) = APP_ALIAS_GROUPS
        .iter()
        .find(|group| group.iter().any(|alias| *alias == normalized))
    {
        for alias in *group {
            let value = alias.to_lowercase();
            if !variants.contains(&value) {
                variants.push(value);
            }
        }
    }
    variants
}

fn text_tier(candidate: &str, query: &str) -> Option<f64> {
    if candidate.is_empty() || query.is_empty() {
        return None;
    }
    if candidate == query {
        Some(0.84)
    } else if candidate.starts_with(query) {
        Some(0.64)
    } else if candidate.contains(query) {
        Some(0.44)
    } else {
        None
    }
}

fn score_window(window: &WindowInfo, query: &str) -> Option<f64> {
    let title = collapse_whitespace(&window.title.to_lowercase());
    let process = strip_exe(&window.process_name);
    if title.is_empty() && process.is_empty() {
        return None;
    }
    let query_proc = strip_exe(query);
    let mut query_variants = expand_alias_variants(query);
    for variant in expand_alias_variants(&query_proc) {
        if !query_variants.contains(&variant) {
            query_variants.push(variant);
        }
    }
    let tier = query_variants
        .iter()
        .flat_map(|variant| [text_tier(&title, variant), text_tier(&process, variant)])
        .flatten()
        .fold(None, |best: Option<f64>, value| {
            Some(best.map_or(value, |current| current.max(value)))
        })?;

    // Tie-breakers (visibility, state, size, area) stay below the gap between
    // semantic tiers so exact text always outranks prefix/substring matches.
    let mut bonus = 0.0;
    if window.is_visible {
        bonus += 0.06;
    }
    if !window.is_minimized {
        bonus += 0.03;
    }
    if window.bounds.width > 0 && window.bounds.height > 0 {
        bonus += 0.02;
    }
    let area = f64::from(window.bounds.width) * f64::from(window.bounds.height);
    let area_ratio = (area / (1920.0 * 1080.0)).clamp(0.0, 1.0);
    bonus += area_ratio.sqrt() * 0.05;
    if !window.is_visible
        && !window.is_foreground
        && (window.bounds.width < 200 || window.bounds.height < 150)
    {
        bonus -= 0.12;
    }
    Some((tier + bonus).clamp(0.0, 1.0))
}

/// Rank windows for a natural-language query (title/process match, then
/// visibility/minimized/size tie-breakers). Empty queries return an empty list.
pub fn rank_windows(windows: &[WindowInfo], query: &str) -> Vec<WindowMatch> {
    let query = normalize_query(query);
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<WindowMatch> = windows
        .iter()
        .filter_map(|window| {
            score_window(window, &query).map(|score| WindowMatch {
                window: window.clone(),
                score,
            })
        })
        .collect();
    matches.sort_by(|left, right| right.score.total_cmp(&left.score));
    matches
}

/// Select the highest-scoring window for `query`, if any matches.
pub fn select_best_window(windows: &[WindowInfo], query: &str) -> Option<WindowMatch> {
    rank_windows(windows, query).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(
        hwnd: isize,
        title: &str,
        process_name: &str,
        visible: bool,
        minimized: bool,
        bounds: (i32, i32, u32, u32),
    ) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid: 100,
            title: title.to_owned(),
            process_name: process_name.to_owned(),
            bounds: MonitorRect {
                origin_x: bounds.0,
                origin_y: bounds.1,
                width: bounds.2,
                height: bounds.3,
            },
            is_visible: visible,
            is_minimized: minimized,
            is_foreground: false,
        }
    }

    #[test]
    fn exact_title_outranks_prefix_and_substring() {
        let windows = vec![
            window(1, "QQ Music", "music.exe", true, false, (0, 0, 800, 600)),
            window(2, "Chat - QQ", "chat.exe", true, false, (0, 0, 800, 600)),
            window(3, "QQ", "qq.exe", true, false, (0, 0, 800, 600)),
        ];
        let ranked = rank_windows(&windows, "QQ");
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].window.hwnd, 3);
        assert!(ranked[0].score > ranked[1].score);
        assert!(ranked[1].score > ranked[2].score);
    }

    #[test]
    fn matches_process_name_with_exe_suffix_stripped_case_insensitively() {
        let windows = vec![window(
            10,
            "Some unrelated title",
            "WeChat.exe",
            true,
            false,
            (0, 0, 800, 600),
        )];
        let match_result = select_best_window(&windows, "wechat.exe").expect("process match");
        assert_eq!(match_result.window.hwnd, 10);
        assert!(match_result.score >= 0.82);
        assert!(select_best_window(&windows, "WECHAT").is_some());
    }

    #[test]
    fn subtitle_substring_match_is_case_insensitive() {
        let windows = vec![window(
            11,
            "My Phone - QQ Chat Window",
            "QQ.exe",
            true,
            false,
            (0, 0, 1000, 800),
        )];
        let match_result = select_best_window(&windows, "qq chat").expect("substring match");
        assert_eq!(match_result.window.hwnd, 11);
        assert!(match_result.score < 0.8);
    }

    #[test]
    fn same_text_prefers_visible_non_minimized_sized_window() {
        let windows = vec![
            window(20, "QQ", "qq.exe", false, true, (0, 0, 0, 0)),
            window(21, "QQ", "qq.exe", true, true, (0, 0, 800, 600)),
            window(22, "QQ", "qq.exe", true, false, (0, 0, 800, 600)),
        ];
        let ranked = rank_windows(&windows, "QQ");
        assert_eq!(ranked[0].window.hwnd, 22);
        assert_eq!(ranked[1].window.hwnd, 21);
        assert_eq!(ranked[2].window.hwnd, 20);
        assert!(ranked[0].score > ranked[1].score);
        assert!(ranked[1].score > ranked[2].score);
    }

    #[test]
    fn hidden_titled_main_window_can_still_be_recalled() {
        let windows = vec![
            window(30, "Calculator", "calc.exe", true, false, (0, 0, 500, 500)),
            window(
                31,
                "QQ Main Panel",
                "QQ.exe",
                false,
                false,
                (0, 0, 800, 600),
            ),
        ];
        let match_result = select_best_window(&windows, "QQ Main").expect("hidden main window");
        assert_eq!(match_result.window.hwnd, 31);
        assert!(!match_result.window.is_visible);
        assert!(match_result.score > 0.6);
    }

    #[test]
    fn empty_query_and_unnamed_windows_are_rejected() {
        let windows = vec![
            window(40, "   ", "", true, false, (0, 0, 800, 600)),
            window(41, "QQ", "qq.exe", true, false, (0, 0, 800, 600)),
        ];
        assert!(rank_windows(&windows, "").is_empty());
        assert!(rank_windows(&windows, "   ").is_empty());
        assert!(select_best_window(&windows, " ").is_none());
        let matching = rank_windows(&windows, "QQ");
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].window.hwnd, 41);
    }

    #[test]
    fn alias_and_main_window_ranking_prefers_weixin_main_window() {
        let windows = vec![
            window(
                50,
                "微信",
                "Weixin.exe",
                true,
                false,
                (100, 100, 1341, 1091),
            ),
            window(
                51,
                "WeChatAppEx",
                "WeChatAppEx.exe",
                false,
                true,
                (200, 120, 175, 197),
            ),
            window(
                52,
                "微信小程序",
                "WeChatAppEx.exe",
                false,
                false,
                (0, 0, 175, 197),
            ),
        ];
        for query in ["WeChat", "微信", "wechat", "Weixin.exe"] {
            let matched = select_best_window(&windows, query).expect("window match");
            assert_eq!(matched.window.hwnd, 50, "query `{query}`");
            assert_eq!(matched.window.process_name, "Weixin.exe");
        }
    }

    #[test]
    fn same_title_qq_hidden_windows_pick_largest_main_window() {
        let windows = vec![
            window(60, "QQ", "QQ.exe", false, false, (0, 0, 47, 37)),
            window(61, "QQ", "QQ.exe", false, false, (0, 0, 350, 510)),
            window(62, "QQ", "QQ.exe", false, false, (0, 0, 721, 641)),
            window(63, "QQ", "QQ.exe", false, false, (0, 0, 800, 600)),
            window(64, "QQ", "QQ.exe", false, false, (0, 0, 1260, 843)),
        ];
        let ranked = rank_windows(&windows, "QQ");
        assert_eq!(ranked.len(), 5);
        assert_eq!(ranked[0].window.hwnd, 64);
        assert_eq!(ranked[0].window.bounds.width, 1260);
        assert!(ranked[0].score > ranked[1].score);
    }

    #[test]
    fn small_hidden_non_foreground_window_gets_penalized() {
        let windows = vec![
            window(70, "QQ", "QQ.exe", false, false, (0, 0, 47, 37)),
            window(71, "QQ", "QQ.exe", false, false, (0, 0, 800, 600)),
        ];
        let ranked = rank_windows(&windows, "QQ");
        assert_eq!(ranked[0].window.hwnd, 71);
        assert!(ranked[0].score - ranked[1].score > 0.1);
    }
}
