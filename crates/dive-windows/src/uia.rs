//! Platform-independent UI Automation snapshot types and filtering logic.
//!
//! The Windows `IUIAutomation` binding lives in `win32::uia`; filtering,
//! truncation and control-type naming stay pure so they can be unit tested on
//! any platform.

use crate::coords::MonitorRect;
use crate::error::WindowsError;

/// Maximum number of controls returned by a single fast UIA snapshot.
pub const UIA_MAX_ELEMENTS: usize = 150;

/// Maximum number of controls returned by a deep "desktop DOM" UIA query.
pub const UIA_DEEP_MAX_ELEMENTS: usize = 250;

/// Maximum traversal depth for the UIA element tree.
pub const UIA_MAX_DEPTH: usize = 16;

/// Hard time budget for collecting a fast UIA snapshot.
pub const UIA_TIMEOUT_MS: u64 = 80;

/// Hard time budget for deep `FindAllBuildCache` UIA inspection.
pub const UIA_DEEP_TIMEOUT_MS: u64 = 220;

/// Compact snapshot of an interactive UI Automation control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaControlSnapshot {
    pub name: String,
    pub automation_id: String,
    pub control_type: String,
    pub bounds: MonitorRect,
    pub is_enabled: bool,
    pub is_offscreen: bool,
}

/// Result metadata and controls captured from a UIA tree walk.
#[derive(Debug, Clone, PartialEq)]
pub struct UiaTreeSnapshot {
    pub controls: Vec<UiaControlSnapshot>,
    pub elapsed_ms: f64,
    pub visited_nodes: usize,
    pub truncated: bool,
    pub timed_out: bool,
}

/// Options for a deep "desktop DOM" UIA inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaQueryOptions {
    /// Maximum controls returned (clamped to 1..=UIA_DEEP_MAX_ELEMENTS, default 80).
    pub limit: usize,
    /// Optional physical-pixel region filter; keep controls whose bounds intersect this rect.
    pub region: Option<MonitorRect>,
    /// Optional case-insensitive keyword filter on name / automation_id / control_type.
    pub query: Option<String>,
    /// Scan visible same-process top-level popup/menu/dialog HWNDs before the main window.
    pub include_same_process_popups: bool,
    /// Capture currently focused UIA element metadata (`GetFocusedElement`).
    pub include_focused: bool,
}

impl Default for UiaQueryOptions {
    fn default() -> Self {
        Self {
            limit: 80,
            region: None,
            query: None,
            include_same_process_popups: true,
            include_focused: true,
        }
    }
}

/// Deep UIA inspection result including the filtered tree, focused element and
/// the number of same-process popup windows scanned.
#[derive(Debug, Clone, PartialEq)]
pub struct UiaInspectResult {
    pub tree: UiaTreeSnapshot,
    pub focused: Option<UiaControlSnapshot>,
    pub popup_window_count: usize,
}

/// Platform-independent interface for capturing a foreground UIA tree.
///
/// Core orchestration code can depend on this trait and inject a mock in unit
/// tests; the Windows implementation is `win32::uia::Win32UiaProvider`.
pub trait UiaProvider {
    /// Capture up to `limit` visible controls from the foreground window.
    fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError>;

    /// Deep inspection with optional same-process popups, region/query filters
    /// and focused-element metadata. Existing mocks only need `foreground_tree`.
    fn inspect_with_options(
        &self,
        options: &UiaQueryOptions,
    ) -> Result<UiaInspectResult, WindowsError> {
        let limit = options.limit.clamp(1, UIA_DEEP_MAX_ELEMENTS);
        let tree = self.foreground_tree(limit)?;
        Ok(UiaInspectResult {
            tree: filter_tree_snapshot(tree, options),
            focused: None,
            popup_window_count: 0,
        })
    }
}

/// Whether two physical-pixel rectangles overlap (touching edges do not count).
pub fn rects_intersect(a: MonitorRect, b: MonitorRect) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    let a_left = i64::from(a.origin_x);
    let a_top = i64::from(a.origin_y);
    let a_right = a_left + i64::from(a.width);
    let a_bottom = a_top + i64::from(a.height);
    let b_left = i64::from(b.origin_x);
    let b_top = i64::from(b.origin_y);
    let b_right = b_left + i64::from(b.width);
    let b_bottom = b_top + i64::from(b.height);
    a_left < b_right && b_left < a_right && a_top < b_bottom && b_top < a_bottom
}

/// Case-insensitive keyword match on `name` / `automation_id` / `control_type`.
/// Supports full substring match as well as multi-word space-separated tokens
/// where every token matches somewhere in the combined metadata.
pub fn control_matches_query(control: &UiaControlSnapshot, query: &str) -> bool {
    let normalized_query = query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if normalized_query.is_empty() {
        return true;
    }
    let combined = format!(
        "{} {} {}",
        control.name, control.automation_id, control.control_type
    )
    .to_lowercase();
    if combined.contains(&normalized_query) {
        return true;
    }
    normalized_query
        .split_whitespace()
        .all(|token| combined.contains(token))
}

/// Apply region/query filters and clamp a tree snapshot to the requested
/// limit; preserves existing truncation/timing metadata.
pub fn filter_tree_snapshot(
    mut snapshot: UiaTreeSnapshot,
    options: &UiaQueryOptions,
) -> UiaTreeSnapshot {
    let limit = options.limit.clamp(1, UIA_DEEP_MAX_ELEMENTS);
    let query = options
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut filtered: Vec<UiaControlSnapshot> = snapshot
        .controls
        .into_iter()
        .filter(|control| {
            if let Some(region) = options.region {
                if !rects_intersect(control.bounds, region) {
                    return false;
                }
            }
            if let Some(query) = query {
                if !control_matches_query(control, query) {
                    return false;
                }
            }
            true
        })
        .collect();
    let truncated_by_limit = filtered.len() > limit;
    if truncated_by_limit {
        filtered.truncate(limit);
    }
    snapshot.controls = filtered;
    snapshot.truncated = snapshot.truncated || truncated_by_limit;
    snapshot
}

/// Map a UIA control type id to a readable stable name.
pub fn uia_control_type_name(control_type_id: i32) -> &'static str {
    match control_type_id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Unknown",
    }
}

/// Common interactive control types worth keeping even without a name/id.
pub fn is_interactive_control_type_name(name: &str) -> bool {
    matches!(
        name,
        "Button"
            | "SplitButton"
            | "Edit"
            | "Hyperlink"
            | "Menu"
            | "MenuItem"
            | "TabItem"
            | "ListItem"
            | "CheckBox"
            | "ComboBox"
            | "RadioButton"
            | "Slider"
            | "Spinner"
            | "DataItem"
            | "TreeItem"
    )
}

/// Whether a snapshot is a visible, non-empty, meaningful control candidate.
pub fn is_valid_control_snapshot(snapshot: &UiaControlSnapshot) -> bool {
    if snapshot.is_offscreen || snapshot.bounds.width == 0 || snapshot.bounds.height == 0 {
        return false;
    }
    let has_label = !snapshot.name.trim().is_empty() || !snapshot.automation_id.trim().is_empty();
    has_label || is_interactive_control_type_name(&snapshot.control_type)
}

/// Bounded collector enforcing the 150-node cap and visibility/name filters.
#[derive(Debug)]
pub struct UiaCollector {
    max_nodes: usize,
    controls: Vec<UiaControlSnapshot>,
    truncated: bool,
}

impl UiaCollector {
    /// Create a collector capped at `limit.min(UIA_MAX_ELEMENTS)`.
    pub fn new(limit: usize) -> Self {
        Self {
            max_nodes: limit.min(UIA_MAX_ELEMENTS),
            controls: Vec::new(),
            truncated: false,
        }
    }

    /// Effective maximum number of accepted nodes.
    pub fn max_nodes(&self) -> usize {
        self.max_nodes
    }

    /// Number of accepted controls.
    pub fn len(&self) -> usize {
        self.controls.len()
    }

    /// Whether no control has been accepted yet.
    pub fn is_empty(&self) -> bool {
        self.controls.is_empty()
    }

    /// Whether the configured cap or a caller-driven traversal limit was hit.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Whether the collector has reached its cap.
    pub fn is_full(&self) -> bool {
        self.controls.len() >= self.max_nodes
    }

    /// Note that traversal stopped early (time/depth/cap).
    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    /// Offer a candidate snapshot; returns whether it was accepted.
    pub fn offer(&mut self, snapshot: UiaControlSnapshot) -> bool {
        if !is_valid_control_snapshot(&snapshot) {
            return false;
        }
        if self.controls.len() >= self.max_nodes {
            self.truncated = true;
            return false;
        }
        self.controls.push(snapshot);
        true
    }

    /// Accepted controls.
    pub fn controls(&self) -> &[UiaControlSnapshot] {
        &self.controls
    }

    /// Consume the collector and return accepted controls.
    pub fn into_controls(self) -> Vec<UiaControlSnapshot> {
        self.controls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(
        name: &str,
        automation_id: &str,
        control_type: &str,
        width: u32,
        height: u32,
        is_offscreen: bool,
    ) -> UiaControlSnapshot {
        UiaControlSnapshot {
            name: name.to_owned(),
            automation_id: automation_id.to_owned(),
            control_type: control_type.to_owned(),
            bounds: MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width,
                height,
            },
            is_enabled: true,
            is_offscreen,
        }
    }

    #[test]
    fn filters_offscreen_and_zero_sized_controls() {
        let mut collector = UiaCollector::new(150);
        assert!(!collector.offer(snapshot("Hidden", "", "Button", 100, 40, true)));
        assert!(!collector.offer(snapshot("ZeroW", "", "Button", 0, 40, false)));
        assert!(!collector.offer(snapshot("ZeroH", "", "Button", 100, 0, false)));
        assert!(collector.is_empty());
        assert!(!collector.truncated());

        assert!(collector.offer(snapshot("Visible", "", "Button", 100, 40, false)));
        assert_eq!(collector.len(), 1);
    }

    #[test]
    fn keeps_named_or_common_interactive_controls() {
        let mut collector = UiaCollector::new(150);
        // Named non-interactive control is kept.
        assert!(collector.offer(snapshot("Window title", "", "Window", 800, 600, false)));
        // Unnamed interactive control is kept.
        assert!(collector.offer(snapshot("", "", "Button", 84, 32, false)));
        // AutomationId counts as a label.
        assert!(collector.offer(snapshot("", "searchBox", "Edit", 200, 30, false)));
        // Unnamed non-interactive control is dropped.
        assert!(!collector.offer(snapshot("", "", "Pane", 300, 200, false)));
        assert!(!collector.offer(snapshot("   ", "  ", "Group", 300, 200, false)));
        assert_eq!(collector.len(), 3);
    }

    #[test]
    fn truncates_to_at_most_150_controls() {
        let mut collector = UiaCollector::new(10_000);
        assert_eq!(collector.max_nodes(), 150);

        for index in 0..200 {
            let accepted = collector.offer(snapshot(
                &format!("item-{index}"),
                "",
                "Button",
                10,
                10,
                false,
            ));
            assert_eq!(accepted, index < 150);
        }

        assert_eq!(collector.len(), 150);
        assert!(collector.truncated());
        assert!(collector.is_full());
        assert_eq!(collector.controls().len(), 150);
        assert_eq!(collector.into_controls().len(), 150);
    }

    #[test]
    fn respects_custom_limit_and_names_control_types() {
        let mut collector = UiaCollector::new(2);
        assert!(collector.offer(snapshot("a", "", "Button", 10, 10, false)));
        assert!(collector.offer(snapshot("b", "", "Button", 10, 10, false)));
        assert!(collector.is_full());
        assert!(!collector.offer(snapshot("c", "", "Button", 10, 10, false)));
        assert!(collector.truncated());
        assert_eq!(collector.len(), 2);

        assert_eq!(uia_control_type_name(50000), "Button");
        assert_eq!(uia_control_type_name(50004), "Edit");
        assert_eq!(uia_control_type_name(50019), "TabItem");
        assert_eq!(uia_control_type_name(12345), "Unknown");
        assert!(is_interactive_control_type_name("Button"));
        assert!(!is_interactive_control_type_name("Window"));
    }

    #[test]
    fn uia_provider_trait_is_object_safe_and_mockable() {
        struct MockProvider;
        impl UiaProvider for MockProvider {
            fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
                let mut controls = vec![snapshot("Mock", "mock", "Button", 10, 10, false)];
                controls.truncate(limit);
                Ok(UiaTreeSnapshot {
                    controls,
                    elapsed_ms: 0.5,
                    visited_nodes: 1,
                    truncated: false,
                    timed_out: false,
                })
            }
        }

        let provider: &dyn UiaProvider = &MockProvider;
        let tree = provider.foreground_tree(150).expect("mock provider works");
        assert_eq!(tree.controls.len(), 1);
        assert_eq!(tree.controls[0].name, "Mock");
    }
    fn control_with_bounds(
        name: &str,
        automation_id: &str,
        control_type: &str,
        origin_x: i32,
        origin_y: i32,
        width: u32,
        height: u32,
    ) -> UiaControlSnapshot {
        UiaControlSnapshot {
            name: name.to_owned(),
            automation_id: automation_id.to_owned(),
            control_type: control_type.to_owned(),
            bounds: MonitorRect {
                origin_x,
                origin_y,
                width,
                height,
            },
            is_enabled: true,
            is_offscreen: false,
        }
    }

    #[test]
    fn rects_intersect_handles_edges_negative_origins_zero_and_extremes() {
        let a = MonitorRect {
            origin_x: 100,
            origin_y: 100,
            width: 100,
            height: 100,
        };
        assert!(rects_intersect(
            a,
            MonitorRect {
                origin_x: 150,
                origin_y: 150,
                width: 20,
                height: 20
            }
        ));
        // Touching edges are not intersection.
        assert!(!rects_intersect(
            a,
            MonitorRect {
                origin_x: 200,
                origin_y: 100,
                width: 50,
                height: 50
            }
        ));
        assert!(!rects_intersect(
            a,
            MonitorRect {
                origin_x: 100,
                origin_y: 200,
                width: 50,
                height: 50
            }
        ));
        // Negative-origin secondary monitor.
        let neg = MonitorRect {
            origin_x: -1920,
            origin_y: -200,
            width: 1920,
            height: 1200,
        };
        assert!(rects_intersect(
            neg,
            MonitorRect {
                origin_x: -100,
                origin_y: 100,
                width: 100,
                height: 100
            }
        ));
        assert!(!rects_intersect(
            neg,
            MonitorRect {
                origin_x: 0,
                origin_y: -200,
                width: 10,
                height: 10
            }
        ));
        // Zero-sized rects never intersect.
        assert!(!rects_intersect(
            a,
            MonitorRect {
                width: 0,
                height: 10,
                ..a
            }
        ));
        assert!(!rects_intersect(
            a,
            MonitorRect {
                width: 10,
                height: 0,
                ..a
            }
        ));
        // Extreme i32/u32 values must not overflow intermediate math.
        let huge = MonitorRect {
            origin_x: i32::MIN,
            origin_y: i32::MIN,
            width: u32::MAX,
            height: u32::MAX,
        };
        assert!(rects_intersect(
            huge,
            MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width: 1,
                height: 1
            }
        ));
        let far_right = MonitorRect {
            origin_x: i32::MAX,
            origin_y: i32::MAX,
            width: 100,
            height: 100,
        };
        assert!(rects_intersect(far_right, far_right));
        assert!(!rects_intersect(
            far_right,
            MonitorRect {
                origin_x: i32::MIN,
                origin_y: i32::MIN,
                width: 10,
                height: 10
            }
        ));
    }

    #[test]
    fn control_matches_query_supports_cjk_case_multiword_and_metadata() {
        let control =
            control_with_bounds("设置背景格式", "FormatBackgroundPane", "Pane", 0, 0, 10, 10);
        assert!(control_matches_query(&control, "背景"));
        assert!(control_matches_query(&control, "  formatbackground  "));
        assert!(control_matches_query(&control, "background pane"));
        assert!(control_matches_query(&control, "设置 PANE"));
        assert!(control_matches_query(&control, ""));
        assert!(control_matches_query(&control, "   "));
        assert!(!control_matches_query(&control, "不存在的关键词"));
        let english = control_with_bounds("Save As", "btnSave", "SplitButton", 0, 0, 10, 10);
        assert!(control_matches_query(&english, "save"));
        assert!(control_matches_query(&english, "SPLITBUTTON"));
        assert!(control_matches_query(&english, "save splitbutton"));
        assert!(!control_matches_query(&english, "save print"));
    }

    #[test]
    fn filter_tree_snapshot_applies_region_query_and_limit_truncation() {
        let tree = UiaTreeSnapshot {
            controls: vec![
                control_with_bounds("设置背景格式", "bgPane", "Pane", 100, 100, 200, 400),
                control_with_bounds("纯色填充", "solidFill", "RadioButton", 120, 160, 100, 30),
                control_with_bounds("红色色块", "colorRed", "DataItem", 120, 220, 30, 30),
                control_with_bounds("保存", "btnSave", "Button", 800, 40, 80, 30),
            ],
            elapsed_ms: 3.0,
            visited_nodes: 4,
            truncated: false,
            timed_out: false,
        };
        let options = UiaQueryOptions {
            limit: 2,
            region: Some(MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width: 400,
                height: 600,
            }),
            query: Some("填充".to_owned()),
            ..UiaQueryOptions::default()
        };
        let filtered = filter_tree_snapshot(tree.clone(), &options);
        assert_eq!(filtered.controls.len(), 1);
        assert_eq!(filtered.controls[0].name, "纯色填充");
        assert!(!filtered.truncated);

        let options_all = UiaQueryOptions {
            limit: 2,
            region: Some(MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width: 400,
                height: 600,
            }),
            query: Some("面板".to_owned()),
            ..UiaQueryOptions::default()
        };
        let none = filter_tree_snapshot(tree.clone(), &options_all);
        assert!(none.controls.is_empty());
        assert!(!none.truncated);

        let options_region = UiaQueryOptions {
            limit: 2,
            query: None,
            ..options
        };
        let region_filtered = filter_tree_snapshot(tree, &options_region);
        assert_eq!(region_filtered.controls.len(), 2);
        assert!(region_filtered.truncated);
        assert_eq!(region_filtered.controls[0].name, "设置背景格式");
        assert_eq!(region_filtered.controls[1].name, "纯色填充");
        // Zero limit clamps to 1; oversized limit clamps to deep max.
        assert_eq!(
            UiaQueryOptions {
                limit: 0,
                ..UiaQueryOptions::default()
            }
            .limit
            .clamp(1, UIA_DEEP_MAX_ELEMENTS),
            1
        );
        assert_eq!(UIA_DEEP_MAX_ELEMENTS, 250);
        assert!(is_interactive_control_type_name("SplitButton"));
        assert!(is_interactive_control_type_name("DataItem"));
        assert!(is_interactive_control_type_name("Slider"));
        assert!(is_interactive_control_type_name("Spinner"));
        assert!(is_interactive_control_type_name("Menu"));
    }

    #[test]
    fn inspect_with_options_default_impl_filters_mock_tree_and_reports_metadata() {
        struct MockDeepCompat {
            seen_limit: std::sync::atomic::AtomicUsize,
        }
        impl UiaProvider for MockDeepCompat {
            fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
                self.seen_limit
                    .store(limit, std::sync::atomic::Ordering::SeqCst);
                Ok(UiaTreeSnapshot {
                    controls: vec![
                        control_with_bounds("保存", "save", "Button", 10, 10, 40, 20),
                        control_with_bounds("背景格式", "bg", "Pane", 100, 100, 100, 100),
                    ],
                    elapsed_ms: 1.0,
                    visited_nodes: 2,
                    truncated: false,
                    timed_out: false,
                })
            }
        }
        let provider = MockDeepCompat {
            seen_limit: std::sync::atomic::AtomicUsize::new(0),
        };
        let options = UiaQueryOptions {
            limit: 9999,
            region: None,
            query: Some("保存".to_owned()),
            include_same_process_popups: true,
            include_focused: true,
        };
        let result = provider
            .inspect_with_options(&options)
            .expect("default inspect impl works");
        assert_eq!(
            provider
                .seen_limit
                .load(std::sync::atomic::Ordering::SeqCst),
            UIA_DEEP_MAX_ELEMENTS
        );
        assert_eq!(result.tree.controls.len(), 1);
        assert_eq!(result.tree.controls[0].name, "保存");
        assert!(result.focused.is_none());
        assert_eq!(result.popup_window_count, 0);
        assert_eq!(UiaQueryOptions::default().limit, 80);
        assert!(UiaQueryOptions::default().include_same_process_popups);
        assert!(UiaQueryOptions::default().include_focused);
    }
}
