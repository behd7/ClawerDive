//! Deep desktop-DOM UIA capture with same-process popup penetration and
//! strictly time-bounded `ControlViewWalker` BFS traversal.
//!
//! COM is initialized for the calling thread; traversal is bounded by a wall
//! clock budget, depth and a hard element cap. The main foreground window and
//! same-process popup roots never issue an unbounded `FindAllBuildCache`
//! subtree query (which can block for seconds on large Office windows); every
//! node and sibling step checks the deadline. Region-scoped queries also prune
//! off-screen spatial container subtrees early.

use std::collections::{HashSet, VecDeque};
use std::time::Instant;

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationTreeWalker, TreeScope, TreeScope_Element, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_NamePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};

use crate::coords::MonitorRect;
use crate::error::WindowsError;
use crate::uia::{
    control_matches_query, is_interactive_control_type_name, is_valid_control_snapshot,
    rects_intersect, uia_control_type_name, UiaControlSnapshot, UiaInspectResult, UiaProvider,
    UiaQueryOptions, UiaTreeSnapshot, UIA_DEEP_MAX_ELEMENTS, UIA_MAX_DEPTH, UIA_MAX_ELEMENTS,
    UIA_TIMEOUT_MS,
};

/// Safety cap on queued (not yet visited) elements to avoid unbounded BFS
/// queues for windows with thousands of children.
const UIA_MAX_PENDING_ELEMENTS: usize = 600;
/// Maximum number of visible same-process popup/menu/dialog windows scanned.
const POPUP_WINDOW_LIMIT: usize = 6;
/// Wall-clock budget for one deep `inspect_with_options` capture. Kept at
/// 160 ms (below the legacy 220 ms constant) so a heavy Office window cannot
/// stall callers waiting on UIA.
const WIN32_DEEP_INSPECT_BUDGET_MS: u64 = 160;
/// Spatial container control types whose off-region subtrees can be pruned
/// safely during region-scoped queries.
const SPATIAL_PRUNE_CONTAINER_TYPES: [&str; 10] = [
    "Pane",
    "Group",
    "ToolBar",
    "Tab",
    "List",
    "Tree",
    "TitleBar",
    "StatusBar",
    "MenuBar",
    "Document",
];

struct ComInit {
    should_uninitialize: bool,
}

impl ComInit {
    fn new() -> Result<Self, WindowsError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninitialize: false,
            })
        } else {
            Err(WindowsError::Platform(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) failed: 0x{:08X}",
                hr.0
            )))
        }
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe { CoUninitialize() };
        }
    }
}

fn map_uia_error(operation: &str, error: windows::core::Error) -> WindowsError {
    WindowsError::Platform(format!("UIA {operation} failed: {error}"))
}

fn elapsed_exceeded(start: Instant, budget_ms: u64) -> bool {
    let safety_margin_ms = if budget_ms >= 200 { 12 } else { 8 };
    let effective = budget_ms.saturating_sub(safety_margin_ms);
    start.elapsed().as_millis() >= u128::from(effective)
}

fn build_cache_request(
    automation: &IUIAutomation,
    scope: TreeScope,
) -> Result<IUIAutomationCacheRequest, WindowsError> {
    let cache = unsafe { automation.CreateCacheRequest() }
        .map_err(|error| map_uia_error("CreateCacheRequest", error))?;
    for property in [
        UIA_NamePropertyId,
        UIA_ControlTypePropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_IsEnabledPropertyId,
        UIA_IsOffscreenPropertyId,
    ] {
        unsafe { cache.AddProperty(property) }
            .map_err(|error| map_uia_error("CacheRequest::AddProperty", error))?;
    }
    unsafe { cache.SetTreeScope(scope) }
        .map_err(|error| map_uia_error("CacheRequest::SetTreeScope", error))?;
    Ok(cache)
}

fn read_cached_snapshot(element: &IUIAutomationElement) -> Option<UiaControlSnapshot> {
    let control_type_id = unsafe { element.CachedControlType() }.ok()?.0;
    let name = unsafe { element.CachedName() }
        .ok()
        .map(|value| value.to_string())
        .unwrap_or_default();
    let automation_id = unsafe { element.CachedAutomationId() }
        .ok()
        .map(|value| value.to_string())
        .unwrap_or_default();
    let is_enabled = unsafe { element.CachedIsEnabled() }
        .map(|value| value.as_bool())
        .unwrap_or(false);
    let is_offscreen = unsafe { element.CachedIsOffscreen() }
        .map(|value| value.as_bool())
        .unwrap_or(true);
    let rect = unsafe { element.CachedBoundingRectangle() }.ok()?;
    let width = i64::from(rect.right) - i64::from(rect.left);
    let height = i64::from(rect.bottom) - i64::from(rect.top);
    let (width, height) = if width > 0 && height > 0 {
        (
            u32::try_from(width).unwrap_or(u32::MAX),
            u32::try_from(height).unwrap_or(u32::MAX),
        )
    } else {
        (0, 0)
    };

    Some(UiaControlSnapshot {
        name,
        automation_id,
        control_type: uia_control_type_name(control_type_id).to_owned(),
        bounds: MonitorRect {
            origin_x: rect.left,
            origin_y: rect.top,
            width,
            height,
        },
        is_enabled,
        is_offscreen,
    })
}

struct PopupEnumContext {
    pid: u32,
    foreground: isize,
    results: Vec<HWND>,
}

unsafe extern "system" fn popup_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if hwnd.0.is_null() || lparam.0 == 0 {
        return BOOL(1);
    }
    let context = unsafe { &mut *(lparam.0 as *mut PopupEnumContext) };
    if context.results.len() >= POPUP_WINDOW_LIMIT {
        return BOOL(0);
    }
    if hwnd.0 as isize == context.foreground {
        return BOOL(1);
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid != context.pid || pid == 0 {
        return BOOL(1);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err()
        || rect.right <= rect.left
        || rect.bottom <= rect.top
    {
        return BOOL(1);
    }
    context.results.push(hwnd);
    if context.results.len() >= POPUP_WINDOW_LIMIT {
        BOOL(0)
    } else {
        BOOL(1)
    }
}

/// Collect visible, non-minimized same-process top-level popup/menu/dialog
/// windows in EnumWindows Z-order (front-most first), excluding the foreground
/// window itself and capped at six windows.
fn enumerate_same_process_popups(foreground: HWND) -> Vec<HWND> {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(foreground, Some(&mut pid));
    }
    if pid == 0 {
        return Vec::new();
    }
    let mut context = PopupEnumContext {
        pid,
        foreground: foreground.0 as isize,
        results: Vec::new(),
    };
    let _ = unsafe {
        EnumWindows(
            Some(popup_enum_proc),
            LPARAM(&mut context as *mut PopupEnumContext as isize),
        )
    };
    context.results
}

#[derive(Debug)]
struct ScanCandidate {
    root_order: usize,
    category: u8,
    sequence: usize,
    snapshot: UiaControlSnapshot,
}

struct ScanState {
    limit: usize,
    region: Option<MonitorRect>,
    query: Option<String>,
    filters_active: bool,
    candidates: Vec<ScanCandidate>,
    seen: HashSet<(i32, i32, u32, u32, String, String)>,
    sequence: usize,
    visited_nodes: usize,
    truncated: bool,
    timed_out: bool,
    start: Instant,
    budget_ms: u64,
}

impl ScanState {
    fn new(options: &UiaQueryOptions, start: Instant, budget_ms: u64, limit: usize) -> Self {
        let query = options
            .query
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        Self {
            limit: limit.clamp(1, UIA_DEEP_MAX_ELEMENTS),
            region: options.region,
            filters_active: options.region.is_some() || query.is_some(),
            query,
            candidates: Vec::new(),
            seen: HashSet::new(),
            sequence: 0,
            visited_nodes: 0,
            truncated: false,
            timed_out: false,
            start,
            budget_ms,
        }
    }

    fn timed_out_now(&self) -> bool {
        elapsed_exceeded(self.start, self.budget_ms)
    }

    fn is_done(&self) -> bool {
        self.timed_out || (!self.filters_active && self.candidates.len() >= self.limit)
    }

    fn offer(&mut self, snapshot: UiaControlSnapshot, root_order: usize) {
        if !is_valid_control_snapshot(&snapshot) {
            return;
        }
        if let Some(region) = self.region {
            if !rects_intersect(snapshot.bounds, region) {
                return;
            }
        }
        if let Some(query) = self.query.as_deref() {
            if !control_matches_query(&snapshot, query) {
                return;
            }
        }
        let dedup_key = (
            snapshot.bounds.origin_x,
            snapshot.bounds.origin_y,
            snapshot.bounds.width,
            snapshot.bounds.height,
            snapshot.name.clone(),
            snapshot.control_type.clone(),
        );
        if !self.seen.insert(dedup_key) {
            return;
        }
        let category = if is_interactive_control_type_name(&snapshot.control_type) {
            0
        } else if matches!(snapshot.control_type.as_str(), "Pane" | "Window" | "Text")
            && !snapshot.name.trim().is_empty()
        {
            1
        } else {
            2
        };
        self.sequence = self.sequence.saturating_add(1);
        let candidate = ScanCandidate {
            root_order,
            category,
            sequence: self.sequence,
            snapshot,
        };
        if self.candidates.len() < self.limit {
            self.candidates.push(candidate);
            if !self.filters_active && self.candidates.len() >= self.limit {
                self.truncated = true;
            }
            return;
        }
        self.truncated = true;
        if !self.filters_active {
            return;
        }
        // When filtering, reserve capacity for interactive controls and named
        // panels/titles even if generic containers appeared earlier.
        if let Some((worst_index, _)) = self
            .candidates
            .iter()
            .enumerate()
            .max_by_key(|(_, existing)| (existing.root_order, existing.category, existing.sequence))
        {
            let worst = &self.candidates[worst_index];
            if (candidate.root_order, candidate.category) < (worst.root_order, worst.category) {
                self.candidates[worst_index] = candidate;
            }
        }
    }

    fn finish(mut self) -> (Vec<UiaControlSnapshot>, usize, bool, bool) {
        self.candidates.sort_by_key(|candidate| {
            (candidate.root_order, candidate.category, candidate.sequence)
        });
        let controls = self
            .candidates
            .into_iter()
            .take(self.limit)
            .map(|candidate| candidate.snapshot)
            .collect();
        (controls, self.visited_nodes, self.truncated, self.timed_out)
    }
}

/// Whether a BFS node's entire subtree can be skipped because it is an
/// off-region spatial container while a region filter is active.
///
/// Root nodes (depth 0), `Window` nodes, zero-sized nodes and non-container
/// control types are never pruned so descendants are never lost accidentally.
fn should_prune_spatial_subtree(
    depth: u32,
    snapshot: Option<&UiaControlSnapshot>,
    region: Option<MonitorRect>,
) -> bool {
    let Some(region) = region else {
        return false;
    };
    if depth == 0 {
        return false;
    }
    let Some(snapshot) = snapshot else {
        return false;
    };
    if snapshot.control_type == "Window" {
        return false;
    }
    if snapshot.bounds.width == 0 || snapshot.bounds.height == 0 {
        return false;
    }
    if rects_intersect(snapshot.bounds, region) {
        return false;
    }
    SPATIAL_PRUNE_CONTAINER_TYPES
        .iter()
        .any(|control_type| *control_type == snapshot.control_type)
}

fn collect_root_bfs(
    root: IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    cache: &IUIAutomationCacheRequest,
    root_order: usize,
    scan: &mut ScanState,
) {
    let mut queue: VecDeque<(IUIAutomationElement, u32)> = VecDeque::new();
    queue.push_back((root, 0));
    let mut depth_limited = false;
    let mut queue_limited = false;

    while let Some((element, depth)) = queue.pop_front() {
        if scan.timed_out_now() {
            scan.timed_out = true;
            break;
        }
        scan.visited_nodes = scan.visited_nodes.saturating_add(1);
        let snapshot = read_cached_snapshot(&element);
        if let Some(snapshot) = snapshot.as_ref() {
            scan.offer(snapshot.clone(), root_order);
        }
        if scan.is_done() {
            break;
        }
        if scan.timed_out_now() {
            scan.timed_out = true;
            break;
        }
        if depth >= UIA_MAX_DEPTH as u32 {
            depth_limited = true;
            continue;
        }
        if should_prune_spatial_subtree(depth, snapshot.as_ref(), scan.region) {
            continue;
        }
        if scan.timed_out_now() {
            scan.timed_out = true;
            break;
        }
        let mut next_child = unsafe { walker.GetFirstChildElementBuildCache(&element, cache) };
        loop {
            if scan.timed_out_now() {
                scan.timed_out = true;
                break;
            }
            if scan.is_done() {
                break;
            }
            let child = match next_child {
                Ok(child) => child,
                Err(_) => break,
            };
            if queue.len() >= UIA_MAX_PENDING_ELEMENTS {
                queue_limited = true;
                break;
            }
            if scan.timed_out_now() {
                scan.timed_out = true;
                break;
            }
            let sibling = unsafe { walker.GetNextSiblingElementBuildCache(&child, cache) };
            queue.push_back((child, depth.saturating_add(1)));
            next_child = sibling;
        }
        if scan.timed_out {
            break;
        }
    }
    if depth_limited || queue_limited {
        scan.truncated = true;
    }
}

fn capture_foreground_with_options(
    options: &UiaQueryOptions,
    budget_ms: u64,
) -> Result<UiaInspectResult, WindowsError> {
    let start = Instant::now();
    let _com = ComInit::new()?;

    let hwnd: HWND = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return Err(WindowsError::Platform(
            "no foreground window available for UIA capture".to_owned(),
        ));
    }

    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|error| map_uia_error("CoCreateInstance(CUIAutomation)", error))?;
    let element_cache = build_cache_request(&automation, TreeScope_Element)?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|error| map_uia_error("ControlViewWalker", error))?;

    let popups = if options.include_same_process_popups {
        enumerate_same_process_popups(hwnd)
    } else {
        Vec::new()
    };
    let popup_window_count = popups.len();
    let limit = options.limit.clamp(1, UIA_DEEP_MAX_ELEMENTS);
    let mut scan = ScanState::new(options, start, budget_ms, limit);

    let mut roots: Vec<(HWND, bool)> = popups.into_iter().map(|popup| (popup, false)).collect();
    roots.push((hwnd, true));

    for (root_order, (window_hwnd, is_main)) in roots.into_iter().enumerate() {
        if scan.timed_out_now() {
            scan.timed_out = true;
            break;
        }
        if scan.is_done() {
            break;
        }
        let root =
            match unsafe { automation.ElementFromHandleBuildCache(window_hwnd, &element_cache) } {
                Ok(root) => root,
                Err(error) => {
                    if is_main {
                        return Err(map_uia_error("ElementFromHandleBuildCache", error));
                    }
                    continue;
                }
            };
        collect_root_bfs(root, &walker, &element_cache, root_order, &mut scan);
    }

    let focused = if options.include_focused && !scan.timed_out {
        match unsafe { automation.GetFocusedElementBuildCache(&element_cache) } {
            Ok(element) => read_cached_snapshot(&element),
            Err(_) => None,
        }
    } else {
        None
    };

    let (controls, visited_nodes, truncated, timed_out) = scan.finish();
    let tree = UiaTreeSnapshot {
        controls,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        visited_nodes,
        truncated,
        timed_out,
    };
    Ok(UiaInspectResult {
        tree,
        focused,
        popup_window_count,
    })
}

/// Capture a bounded cached UIA snapshot of the current foreground window.
/// The fast path scans visible same-process popups first with strictly
/// time-bounded `ControlViewWalker` BFS and enforces the 80 ms fast budget.
pub fn capture_foreground_ui_tree(limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
    let options = UiaQueryOptions {
        limit: limit.clamp(1, UIA_MAX_ELEMENTS),
        region: None,
        query: None,
        include_same_process_popups: true,
        include_focused: false,
    };
    capture_foreground_with_options(&options, UIA_TIMEOUT_MS).map(|result| result.tree)
}

/// Windows UI Automation provider backed by `IUIAutomationCacheRequest`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32UiaProvider;

impl UiaProvider for Win32UiaProvider {
    fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
        capture_foreground_ui_tree(limit)
    }

    fn inspect_with_options(
        &self,
        options: &UiaQueryOptions,
    ) -> Result<UiaInspectResult, WindowsError> {
        let clamped = UiaQueryOptions {
            limit: options.limit.clamp(1, UIA_DEEP_MAX_ELEMENTS),
            region: options.region,
            query: options.query.clone(),
            include_same_process_popups: options.include_same_process_popups,
            include_focused: options.include_focused,
        };
        capture_foreground_with_options(&clamped, WIN32_DEEP_INSPECT_BUDGET_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_uia_deep_inspect_smoke_is_readonly_and_bounded() {
        let provider = Win32UiaProvider;
        let started = Instant::now();
        let result = provider
            .inspect_with_options(&UiaQueryOptions::default())
            .expect("deep UIA inspect should succeed on the interactive desktop");
        let deep_elapsed = started.elapsed();
        assert!(
            deep_elapsed.as_millis() < 260,
            "deep UIA inspect must stay strictly bounded, took {}ms",
            deep_elapsed.as_millis()
        );
        assert!(result.tree.elapsed_ms >= 0.0);
        assert!(result.tree.controls.len() <= UIA_DEEP_MAX_ELEMENTS);
        assert!(result.popup_window_count <= POPUP_WINDOW_LIMIT);
        let _ = result.focused;

        let fast_started = Instant::now();
        let fast = provider
            .foreground_tree(150)
            .expect("fast foreground tree works");
        let fast_elapsed = fast_started.elapsed();
        assert!(
            fast_elapsed.as_millis() < 260,
            "fast UIA foreground_tree must stay strictly bounded, took {}ms",
            fast_elapsed.as_millis()
        );
        assert!(fast.controls.len() <= UIA_MAX_ELEMENTS);
    }

    #[test]
    fn region_query_prunes_off_region_spatial_containers_only() {
        let region = MonitorRect {
            origin_x: 1200,
            origin_y: 50,
            width: 600,
            height: 800,
        };
        let make = |control_type: &str, origin_x: i32, width: u32| UiaControlSnapshot {
            name: "node".to_owned(),
            automation_id: String::new(),
            control_type: control_type.to_owned(),
            bounds: MonitorRect {
                origin_x,
                origin_y: 100,
                width,
                height: 100,
            },
            is_enabled: true,
            is_offscreen: false,
        };
        let off_region_ribbon = make("Pane", 0, 1000);
        assert!(should_prune_spatial_subtree(
            2,
            Some(&off_region_ribbon),
            Some(region)
        ));
        // Root nodes are never pruned.
        assert!(!should_prune_spatial_subtree(
            0,
            Some(&off_region_ribbon),
            Some(region)
        ));
        // Window nodes are never pruned.
        let off_region_window = make("Window", 0, 1000);
        assert!(!should_prune_spatial_subtree(
            1,
            Some(&off_region_window),
            Some(region)
        ));
        // Intersecting containers are expanded.
        let intersecting_pane = make("Pane", 1300, 100);
        assert!(!should_prune_spatial_subtree(
            2,
            Some(&intersecting_pane),
            Some(region)
        ));
        // Zero-sized containers are not pruned (bounds unknown).
        let zero_pane = make("Pane", 0, 0);
        assert!(!should_prune_spatial_subtree(
            2,
            Some(&zero_pane),
            Some(region)
        ));
        // Non-spatial-container control types are not pruned.
        let off_region_text = make("Text", 0, 1000);
        assert!(!should_prune_spatial_subtree(
            2,
            Some(&off_region_text),
            Some(region)
        ));
        // Without a region no pruning happens.
        assert!(!should_prune_spatial_subtree(
            2,
            Some(&off_region_ribbon),
            None
        ));
        // Every documented spatial container type is eligible.
        for control_type in SPATIAL_PRUNE_CONTAINER_TYPES {
            let node = make(control_type, 0, 1000);
            assert!(
                should_prune_spatial_subtree(1, Some(&node), Some(region)),
                "{control_type} should be pruned when off-region"
            );
        }
        // Missing snapshot/read failure falls back to expanding.
        assert!(!should_prune_spatial_subtree(2, None, Some(region)));
    }
}
