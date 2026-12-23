//! Platform-independent UI Automation snapshot types and filtering logic.
//!
//! The Windows `IUIAutomation` binding lives in `win32::uia`; filtering,
//! truncation and control-type naming stay pure so they can be unit tested on
//! any platform.

use crate::coords::MonitorRect;
use crate::error::WindowsError;

/// Maximum number of controls returned by a single UIA snapshot.
pub const UIA_MAX_ELEMENTS: usize = 150;

/// Maximum traversal depth for the UIA element tree.
pub const UIA_MAX_DEPTH: usize = 16;

/// Hard time budget for collecting a UIA snapshot.
pub const UIA_TIMEOUT_MS: u64 = 80;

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

/// Platform-independent interface for capturing a foreground UIA tree.
///
/// Core orchestration code can depend on this trait and inject a mock in unit
/// tests; the Windows implementation is `win32::uia::Win32UiaProvider`.
pub trait UiaProvider {
    /// Capture up to `limit` visible controls from the foreground window.
    fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError>;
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
            | "Edit"
            | "Hyperlink"
            | "MenuItem"
            | "TabItem"
            | "ListItem"
            | "CheckBox"
            | "ComboBox"
            | "RadioButton"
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
}
