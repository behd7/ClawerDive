//! Basic UIA tree snapshot using `IUIAutomationCacheRequest` batching.
//!
//! COM is initialized for the calling thread; traversal is bounded by an
//! 80 ms wall-clock budget, depth 16 and at most 150 returned controls.

use std::collections::VecDeque;
use std::time::Instant;

use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    TreeScope_Element, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ControlTypePropertyId, UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId,
    UIA_NamePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use crate::coords::MonitorRect;
use crate::error::WindowsError;
use crate::uia::{
    uia_control_type_name, UiaCollector, UiaControlSnapshot, UiaProvider, UiaTreeSnapshot,
    UIA_MAX_DEPTH, UIA_TIMEOUT_MS,
};

/// Safety cap on queued (not yet visited) elements to avoid unbounded BFS
/// queues for windows with thousands of children.
const UIA_MAX_PENDING_ELEMENTS: usize = 600;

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

fn elapsed_exceeded(start: Instant) -> bool {
    // Stop a few milliseconds before the hard 80 ms budget so the final COM
    // call and bookkeeping still finish within the limit on a busy system.
    const SAFETY_MARGIN_MS: u64 = 8;
    let budget_ms = UIA_TIMEOUT_MS.saturating_sub(SAFETY_MARGIN_MS);
    start.elapsed().as_millis() >= u128::from(budget_ms)
}

fn build_cache_request(
    automation: &IUIAutomation,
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
    unsafe { cache.SetTreeScope(TreeScope_Element) }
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

/// Capture a bounded cached UIA snapshot of the current foreground window.
pub fn capture_foreground_ui_tree(limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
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
    let cache = build_cache_request(&automation)?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|error| map_uia_error("ControlViewWalker", error))?;

    let root = unsafe { automation.ElementFromHandleBuildCache(hwnd, &cache) }
        .map_err(|error| map_uia_error("ElementFromHandleBuildCache", error))?;

    let mut collector = UiaCollector::new(limit);
    let mut queue: VecDeque<(IUIAutomationElement, u32)> = VecDeque::new();
    queue.push_back((root, 0));

    let mut visited_nodes = 0usize;
    let mut timed_out = false;
    let mut depth_limited = false;
    let mut queue_limited = false;
    let mut limit_reached = false;

    while let Some((element, depth)) = queue.pop_front() {
        if elapsed_exceeded(start) {
            timed_out = true;
            break;
        }
        visited_nodes = visited_nodes.saturating_add(1);

        if let Some(snapshot) = read_cached_snapshot(&element) {
            collector.offer(snapshot);
        }
        if collector.is_full() {
            limit_reached = true;
            break;
        }
        if elapsed_exceeded(start) {
            timed_out = true;
            break;
        }

        if depth >= UIA_MAX_DEPTH as u32 {
            depth_limited = true;
            continue;
        }

        let mut next_child = unsafe { walker.GetFirstChildElementBuildCache(&element, &cache) };
        loop {
            let child = match next_child {
                Ok(child) => child,
                Err(_) => break,
            };
            if elapsed_exceeded(start) {
                timed_out = true;
                break;
            }
            if queue.len() >= UIA_MAX_PENDING_ELEMENTS {
                queue_limited = true;
                break;
            }
            let sibling = unsafe { walker.GetNextSiblingElementBuildCache(&child, &cache) };
            queue.push_back((child, depth.saturating_add(1)));
            next_child = sibling;
        }
        if timed_out {
            break;
        }
    }

    let truncated =
        collector.truncated() || timed_out || depth_limited || queue_limited || limit_reached;
    Ok(UiaTreeSnapshot {
        controls: collector.into_controls(),
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        visited_nodes,
        truncated,
        timed_out,
    })
}

/// Windows UI Automation provider backed by `IUIAutomationCacheRequest`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32UiaProvider;

impl UiaProvider for Win32UiaProvider {
    fn foreground_tree(&self, limit: usize) -> Result<UiaTreeSnapshot, WindowsError> {
        capture_foreground_ui_tree(limit)
    }
}
