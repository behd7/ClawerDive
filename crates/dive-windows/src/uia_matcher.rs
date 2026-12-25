//! Multi-dimensional UIA control scorer (text + control type + state + space).
//!
//! Pure and platform-independent so it can be tested without COM/Win32.

use crate::coords::{
    clamp_point_to_monitor, normalized_to_physical, MonitorRect, NormalizedPoint, PhysicalPoint,
};
use crate::uia::{is_interactive_control_type_name, UiaControlSnapshot};

/// Default confidence threshold for accepting a UIA match.
pub const DEFAULT_UIA_CONFIDENCE_THRESHOLD: f64 = 0.72;
/// Coordinate scale used by model-provided `approx_xy`.
pub const UIA_APPROX_COORD_SCALE: f64 = 1000.0;

/// How a UIA control was matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiaMatchKind {
    ExactName,
    ExactAutomationId,
    ContainsName,
    ContainsAutomationId,
    FuzzySpatial,
}

/// Scored candidate control with its clamped center point.
#[derive(Debug, Clone, PartialEq)]
pub struct UiaMatchResult {
    pub control: UiaControlSnapshot,
    pub point: PhysicalPoint,
    pub confidence: f64,
    pub kind: UiaMatchKind,
}

fn is_shortcut_annotation(inner: &str) -> bool {
    let lower = inner.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if let Some(rest) = lower.strip_prefix('&') {
        if rest.chars().count() == 1 {
            return true;
        }
    }
    if lower.contains('+') {
        return lower.split('+').all(|part| !part.trim().is_empty());
    }
    if matches!(
        lower.as_str(),
        "enter"
            | "return"
            | "esc"
            | "escape"
            | "space"
            | "tab"
            | "delete"
            | "del"
            | "backspace"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "pgup"
            | "pgdn"
    ) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix('f') {
        if let Ok(number) = rest.parse::<u8>() {
            return (1..=24).contains(&number);
        }
    }
    false
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize a UIA label/query: trim + lowercase + collapse whitespace +
/// strip common shortcut annotations such as `(&S)`, `(Alt+S)`, `(Enter)`.
pub fn normalize_uia_label(raw: &str) -> String {
    let mut text = collapse_whitespace(&raw.to_lowercase());
    loop {
        let trimmed = text.trim_end();
        if !trimmed.ends_with(')') {
            text = trimmed.to_owned();
            break;
        }
        let Some(open_index) = trimmed.rfind('(') else {
            text = trimmed.to_owned();
            break;
        };
        let inner = &trimmed[open_index + 1..trimmed.len() - 1];
        if is_shortcut_annotation(inner) {
            text = trimmed[..open_index].trim_end().to_owned();
        } else {
            text = trimmed.to_owned();
            break;
        }
    }
    collapse_whitespace(&text)
}

fn is_word_match(candidate: &str, target: &str) -> bool {
    candidate
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| word == target)
}

fn bigram_dice(left: &str, right: &str) -> f64 {
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    if left_chars.len() < 2 || right_chars.len() < 2 {
        return 0.0;
    }
    let left_grams: Vec<(char, char)> = left_chars
        .windows(2)
        .map(|pair| (pair[0], pair[1]))
        .collect();
    let mut right_grams: Vec<(char, char)> = right_chars
        .windows(2)
        .map(|pair| (pair[0], pair[1]))
        .collect();
    let mut matches = 0usize;
    for gram in left_grams {
        if let Some(index) = right_grams.iter().position(|candidate| *candidate == gram) {
            right_grams.swap_remove(index);
            matches += 1;
        }
    }
    let total = (left_chars.len() - 1) + (right_chars.len() - 1);
    (2.0 * matches as f64) / total as f64
}

fn semantic_score(
    candidate: &str,
    target: &str,
    exact_kind: UiaMatchKind,
    contains_kind: UiaMatchKind,
) -> Option<(f64, UiaMatchKind)> {
    if candidate.is_empty() || target.is_empty() {
        return None;
    }
    if candidate == target {
        return Some((0.85, exact_kind));
    }
    if candidate.starts_with(target) || is_word_match(candidate, target) {
        return Some((0.72, contains_kind));
    }
    if candidate.contains(target) {
        let target_len = target.chars().count() as f64;
        let candidate_len = candidate.chars().count().max(1) as f64;
        let coverage = (target_len / candidate_len).clamp(0.0, 1.0);
        return Some((0.50 + 0.18 * coverage, contains_kind));
    }
    let similarity = bigram_dice(candidate, target);
    Some((similarity * 0.42, UiaMatchKind::FuzzySpatial))
}

fn is_container_type(control_type: &str) -> bool {
    matches!(
        control_type.to_ascii_lowercase().as_str(),
        "window" | "pane" | "group" | "document"
    )
}

fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn control_center(control: &UiaControlSnapshot, monitor: MonitorRect) -> PhysicalPoint {
    let center_x = i64::from(control.bounds.origin_x) + i64::from(control.bounds.width / 2);
    let center_y = i64::from(control.bounds.origin_y) + i64::from(control.bounds.height / 2);
    let raw = PhysicalPoint {
        x: clamp_i32(center_x),
        y: clamp_i32(center_y),
    };
    clamp_point_to_monitor(raw, monitor).unwrap_or(raw)
}

fn spatial_delta(
    control: &UiaControlSnapshot,
    approx_xy: NormalizedPoint,
    monitor: MonitorRect,
) -> f64 {
    if monitor.width == 0 || monitor.height == 0 {
        return 0.0;
    }
    let Ok(approx_point) = normalized_to_physical(approx_xy, monitor, UIA_APPROX_COORD_SCALE)
    else {
        return 0.0;
    };
    let center = control_center(control, monitor);
    let left = i64::from(control.bounds.origin_x);
    let top = i64::from(control.bounds.origin_y);
    let right = left + i64::from(control.bounds.width) - 1;
    let bottom = top + i64::from(control.bounds.height) - 1;
    let approx_x = i64::from(approx_point.x);
    let approx_y = i64::from(approx_point.y);
    if approx_x >= left && approx_x <= right && approx_y >= top && approx_y <= bottom {
        return 0.12;
    }
    let dx = f64::from(approx_point.x) - f64::from(center.x);
    let dy = f64::from(approx_point.y) - f64::from(center.y);
    let diagonal = (f64::from(monitor.width).powi(2) + f64::from(monitor.height).powi(2)).sqrt();
    if diagonal <= 0.0 {
        return 0.0;
    }
    let distance = (dx * dx + dy * dy).sqrt() / diagonal;
    if distance < 0.05 {
        0.12
    } else if distance > 0.35 {
        -0.12
    } else {
        0.0
    }
}

fn rank_single(
    control: &UiaControlSnapshot,
    target: &str,
    approx_xy: Option<NormalizedPoint>,
    monitor: MonitorRect,
) -> Option<UiaMatchResult> {
    if control.is_offscreen || control.bounds.width == 0 || control.bounds.height == 0 {
        return None;
    }
    let name = normalize_uia_label(&control.name);
    let automation_id = normalize_uia_label(&control.automation_id);
    let name_match = semantic_score(
        &name,
        target,
        UiaMatchKind::ExactName,
        UiaMatchKind::ContainsName,
    );
    let id_match = semantic_score(
        &automation_id,
        target,
        UiaMatchKind::ExactAutomationId,
        UiaMatchKind::ContainsAutomationId,
    );
    let (mut confidence, kind) = match (name_match, id_match) {
        (Some(left), Some(right)) => {
            if left.0 >= right.0 {
                left
            } else {
                right
            }
        }
        (Some(left), None) => left,
        (None, Some(right)) => right,
        (None, None) => return None,
    };
    if is_interactive_control_type_name(&control.control_type) {
        confidence += 0.10;
    }
    if is_container_type(&control.control_type) {
        confidence -= 0.12;
    }
    if !control.is_enabled {
        confidence -= 0.35;
    }
    if let Some(approx_xy) = approx_xy {
        confidence += spatial_delta(control, approx_xy, monitor);
    }
    Some(UiaMatchResult {
        control: control.clone(),
        point: control_center(control, monitor),
        confidence: confidence.clamp(0.0, 1.0),
        kind,
    })
}

/// Rank UIA controls by multi-dimensional confidence (highest first).
pub fn rank_uia_controls(
    controls: &[UiaControlSnapshot],
    target: &str,
    approx_xy: Option<NormalizedPoint>,
    monitor: MonitorRect,
) -> Vec<UiaMatchResult> {
    let target = normalize_uia_label(target);
    if target.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<UiaMatchResult> = controls
        .iter()
        .filter_map(|control| rank_single(control, &target, approx_xy, monitor))
        .collect();
    ranked.sort_by(|left, right| right.confidence.total_cmp(&left.confidence));
    ranked
}

/// Return the highest-confidence UIA match for `target`, if any.
pub fn match_uia_control(
    controls: &[UiaControlSnapshot],
    target: &str,
    approx_xy: Option<NormalizedPoint>,
    monitor: MonitorRect,
) -> Option<UiaMatchResult> {
    rank_uia_controls(controls, target, approx_xy, monitor)
        .into_iter()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(
        name: &str,
        automation_id: &str,
        control_type: &str,
        bounds: MonitorRect,
        enabled: bool,
        offscreen: bool,
    ) -> UiaControlSnapshot {
        UiaControlSnapshot {
            name: name.to_owned(),
            automation_id: automation_id.to_owned(),
            control_type: control_type.to_owned(),
            bounds,
            is_enabled: enabled,
            is_offscreen: offscreen,
        }
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> MonitorRect {
        MonitorRect {
            origin_x: x,
            origin_y: y,
            width,
            height,
        }
    }

    fn monitor() -> MonitorRect {
        rect(0, 0, 1920, 1080)
    }

    #[test]
    fn normalizes_shortcut_annotations_to_exact_name_match() {
        assert_eq!(normalize_uia_label("  保存(&S)  "), "保存");
        assert_eq!(normalize_uia_label("Save (Alt+S)"), "save");
        assert_eq!(normalize_uia_label("Open (Ctrl+O)"), "open");
        let controls = vec![control(
            "保存(&S)",
            "btn_save",
            "Button",
            rect(100, 100, 80, 30),
            true,
            false,
        )];
        let matched = match_uia_control(&controls, "保存", None, monitor()).expect("match");
        assert_eq!(matched.kind, UiaMatchKind::ExactName);
        assert_eq!(matched.confidence, 0.95);
        assert_eq!(matched.point, PhysicalPoint { x: 140, y: 115 });
    }

    #[test]
    fn exact_name_outranks_contains_and_disabled_exact() {
        let controls = vec![
            control("保存", "a", "Button", rect(0, 0, 100, 40), false, false),
            control(
                "保存按钮",
                "b",
                "Button",
                rect(200, 0, 100, 40),
                true,
                false,
            ),
            control("保存", "c", "Button", rect(400, 0, 100, 40), true, false),
        ];
        let ranked = rank_uia_controls(&controls, "保存", None, monitor());
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].control.automation_id, "c");
        assert_eq!(ranked[1].control.automation_id, "b");
        assert_eq!(ranked[2].control.automation_id, "a");
        assert!(ranked[0].confidence > ranked[1].confidence);
        assert!(ranked[1].confidence > ranked[2].confidence);
    }

    #[test]
    fn interactive_button_outranks_window_and_pane_containers() {
        let controls = vec![
            control("设置", "w", "Window", rect(0, 0, 800, 600), true, false),
            control("设置", "p", "Pane", rect(100, 100, 800, 600), true, false),
            control("设置", "b", "Button", rect(200, 200, 80, 32), true, false),
        ];
        let ranked = rank_uia_controls(&controls, "设置", None, monitor());
        assert_eq!(ranked[0].control.automation_id, "b");
        assert!(ranked[0].confidence > ranked[1].confidence);
        assert_eq!(ranked[1].confidence, ranked[2].confidence);
    }

    #[test]
    fn approx_xy_disambiguates_same_named_controls_by_space() {
        let controls = vec![
            control("发送", "left", "Button", rect(0, 0, 100, 50), true, false),
            control(
                "发送",
                "right",
                "Button",
                rect(850, 900, 100, 100),
                true,
                false,
            ),
        ];
        let square_monitor = rect(0, 0, 1000, 1000);
        let left_approx = NormalizedPoint { x: 50.0, y: 25.0 };
        let right_approx = NormalizedPoint { x: 900.0, y: 950.0 };
        let left_ranked = rank_uia_controls(&controls, "发送", Some(left_approx), square_monitor);
        assert_eq!(left_ranked[0].control.automation_id, "left");
        assert_eq!(left_ranked[1].control.automation_id, "right");
        assert!(left_ranked[0].confidence > left_ranked[1].confidence);
        let right_ranked = rank_uia_controls(&controls, "发送", Some(right_approx), square_monitor);
        assert_eq!(right_ranked[0].control.automation_id, "right");
        assert_eq!(right_ranked[1].control.automation_id, "left");
        assert!(right_ranked[0].confidence > right_ranked[1].confidence);
        assert!(right_ranked[1].confidence > 0.80);
    }

    #[test]
    fn unrelated_query_stays_below_confidence_threshold() {
        let controls = vec![control(
            "保存",
            "btn_save",
            "Button",
            rect(0, 0, 100, 40),
            true,
            false,
        )];
        let matched = match_uia_control(&controls, "删除", None, monitor()).expect("scored");
        assert!(matched.confidence < DEFAULT_UIA_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn offscreen_and_zero_size_controls_are_filtered_out() {
        let controls = vec![
            control("保存", "off", "Button", rect(0, 0, 100, 40), true, true),
            control("保存", "zero_w", "Button", rect(0, 0, 0, 40), true, false),
            control("保存", "zero_h", "Button", rect(0, 0, 100, 0), true, false),
            control("保存", "ok", "Button", rect(300, 300, 100, 40), true, false),
        ];
        let ranked = rank_uia_controls(&controls, "保存", None, monitor());
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].control.automation_id, "ok");
        assert!(rank_uia_controls(&controls, "  ", None, monitor()).is_empty());
        assert!(match_uia_control(&controls, "", None, monitor()).is_none());
    }

    #[test]
    fn negative_origin_secondary_monitor_center_is_clamped() {
        let secondary = rect(-1920, -1080, 1920, 1080);
        let controls = vec![control(
            "保存",
            "edge",
            "Button",
            rect(-2100, -1300, 200, 100),
            true,
            false,
        )];
        let matched = match_uia_control(&controls, "保存", None, secondary).expect("match");
        assert_eq!(matched.point, PhysicalPoint { x: -1920, y: -1080 });
        assert!(matched.confidence >= DEFAULT_UIA_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn automation_id_exact_match_is_labeled() {
        let controls = vec![control(
            "",
            "btn_submit",
            "Button",
            rect(50, 60, 80, 30),
            true,
            false,
        )];
        let matched =
            match_uia_control(&controls, "BTN_SUBMIT", None, monitor()).expect("id match");
        assert_eq!(matched.kind, UiaMatchKind::ExactAutomationId);
        assert!(matched.confidence >= 0.9);
    }
}
