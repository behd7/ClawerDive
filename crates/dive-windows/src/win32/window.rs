//! Windows native top-level window enumeration and foreground activation.

use std::ffi::c_void;

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VK_MENU,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetForegroundWindow,
    SetWindowPos, ShowWindow, ASFW_ANY, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

use crate::coords::{MonitorRect, PhysicalPoint};
use crate::error::WindowsError;
use crate::win32::uipi::{current_integrity_rid, process_integrity_rid};
use crate::window::{select_best_window, WindowInfo, WindowManager, WindowMatch};

const MAX_WINDOW_TITLE_CHARS: usize = 1024;
const MAX_PROCESS_PATH_CHARS: usize = 1024;

/// Owns a Win32 handle and closes it on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn to_hwnd(hwnd: isize) -> HWND {
    HWND(hwnd as *mut c_void)
}

fn window_title(hwnd: HWND) -> String {
    let length = unsafe { GetWindowTextLengthW(hwnd) };
    if length <= 0 {
        return String::new();
    }
    let capped = usize::try_from(length)
        .unwrap_or(0)
        .min(MAX_WINDOW_TITLE_CHARS);
    if capped == 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; capped + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    let count = usize::try_from(copied.max(0)).unwrap_or(0).min(capped);
    String::from_utf16_lossy(&buffer[..count])
}

fn process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => OwnedHandle(handle),
        Err(_) => return String::new(),
    };
    let mut buffer = vec![0u16; MAX_PROCESS_PATH_CHARS + 1];
    let mut size = u32::try_from(MAX_PROCESS_PATH_CHARS).unwrap_or(1024);
    let result = unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    };
    if result.is_err() {
        return String::new();
    }
    let length = usize::try_from(size)
        .unwrap_or(0)
        .min(MAX_PROCESS_PATH_CHARS);
    let path = String::from_utf16_lossy(&buffer[..length]);
    path.rsplit(['\\', '/']).next().unwrap_or(&path).to_owned()
}

fn window_bounds(hwnd: HWND) -> MonitorRect {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect as *mut RECT) }.is_err() {
        return MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 0,
            height: 0,
        };
    }
    let width = i64::from(rect.right) - i64::from(rect.left);
    let height = i64::from(rect.bottom) - i64::from(rect.top);
    MonitorRect {
        origin_x: rect.left,
        origin_y: rect.top,
        width: if width > 0 {
            u32::try_from(width).unwrap_or(u32::MAX)
        } else {
            0
        },
        height: if height > 0 {
            u32::try_from(height).unwrap_or(u32::MAX)
        } else {
            0
        },
    }
}

fn query_window_info(hwnd: HWND) -> WindowInfo {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        title: window_title(hwnd),
        process_name: process_name(pid),
        bounds: window_bounds(hwnd),
        is_visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
        is_minimized: unsafe { IsIconic(hwnd) }.as_bool(),
        is_foreground: unsafe { GetForegroundWindow() } == hwnd,
    }
}

struct EnumContext {
    windows: Vec<WindowInfo>,
    include_hidden_titled: bool,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if hwnd.0.is_null() || lparam.0 == 0 {
        return BOOL(1);
    }
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && (ex_style & WS_EX_APPWINDOW.0) == 0 {
        return BOOL(1);
    }
    // SAFETY: `lparam` points to the stack-owned EnumContext for the duration
    // of the synchronous EnumWindows call.
    let context = unsafe { &mut *(lparam.0 as *mut EnumContext) };
    let info = query_window_info(hwnd);
    if info.bounds.width == 0 && info.bounds.height == 0 && !info.is_minimized {
        return BOOL(1);
    }
    let title_nonempty = !info.title.trim().is_empty();
    let process_nonempty = !info.process_name.trim().is_empty();
    if title_nonempty || process_nonempty {
        let include = if context.include_hidden_titled {
            title_nonempty
        } else {
            info.is_visible || (info.is_minimized && title_nonempty)
        };
        if include {
            context.windows.push(info);
        }
    }
    BOOL(1)
}

fn enumerate_windows(include_hidden_titled: bool) -> Result<Vec<WindowInfo>, WindowsError> {
    let mut context = EnumContext {
        windows: Vec::with_capacity(64),
        include_hidden_titled,
    };
    let context_ptr = (&mut context as *mut EnumContext) as isize;
    unsafe { EnumWindows(Some(enum_windows_proc), LPARAM(context_ptr)) }
        .map_err(|error| WindowsError::Platform(format!("EnumWindows failed: {error}")))?;
    Ok(context.windows)
}

fn ensure_target_not_elevated(hwnd: HWND) -> Result<(), WindowsError> {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return Ok(());
    }
    let current_rid = current_integrity_rid()?;
    let target_rid = match process_integrity_rid(pid) {
        Ok(rid) => rid,
        Err(WindowsError::ElevationRequired) => return Err(WindowsError::ElevationRequired),
        Err(_) => return Ok(()),
    };
    if target_rid > current_rid {
        Err(WindowsError::ElevationRequired)
    } else {
        Ok(())
    }
}

struct AttachThreadInputGuard {
    current_thread: u32,
    attached_threads: Vec<u32>,
}

impl AttachThreadInputGuard {
    fn attach(foreground_thread: u32, target_thread: u32) -> Self {
        let current_thread = unsafe { GetCurrentThreadId() };
        let mut attached_threads = Vec::new();
        for thread_id in [foreground_thread, target_thread] {
            if thread_id == 0
                || thread_id == current_thread
                || attached_threads.contains(&thread_id)
            {
                continue;
            }
            let attached = unsafe { AttachThreadInput(current_thread, thread_id, true) };
            if attached.as_bool() {
                attached_threads.push(thread_id);
            }
        }
        Self {
            current_thread,
            attached_threads,
        }
    }
}

impl Drop for AttachThreadInputGuard {
    fn drop(&mut self) {
        for thread_id in &self.attached_threads {
            let _ = unsafe { AttachThreadInput(self.current_thread, *thread_id, false) };
        }
    }
}

fn alt_key_input(key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_MENU,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_alt_tap() {
    let inputs = [alt_key_input(false), alt_key_input(true)];
    if let Ok(size) = i32::try_from(std::mem::size_of::<INPUT>()) {
        let _ = unsafe { SendInput(&inputs, size) };
    }
}

fn set_foreground_with_fallbacks(hwnd: HWND) -> bool {
    let _ = unsafe { BringWindowToTop(hwnd) };
    let mut focused = unsafe { SetForegroundWindow(hwnd) }.as_bool();
    if !focused || unsafe { GetForegroundWindow() } != hwnd {
        let foreground = unsafe { GetForegroundWindow() };
        let foreground_thread = if foreground.0.is_null() {
            0
        } else {
            unsafe { GetWindowThreadProcessId(foreground, None) }
        };
        let target_thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
        let guard = AttachThreadInputGuard::attach(foreground_thread, target_thread);
        let _ = unsafe { BringWindowToTop(hwnd) };
        focused = unsafe { SetForegroundWindow(hwnd) }.as_bool();
        drop(guard);
    }
    if !focused || unsafe { GetForegroundWindow() } != hwnd {
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
        let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
        let _ = unsafe { SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags) };
        let _ = unsafe { BringWindowToTop(hwnd) };
        focused = unsafe { SetForegroundWindow(hwnd) }.as_bool();
    }
    if !focused || unsafe { GetForegroundWindow() } != hwnd {
        send_alt_tap();
        let _ = unsafe { BringWindowToTop(hwnd) };
        focused = unsafe { SetForegroundWindow(hwnd) }.as_bool();
    }
    focused && unsafe { GetForegroundWindow() } == hwnd
}

/// Current physical virtual-desktop cursor position (`GetCursorPos`).
pub fn current_cursor_position() -> Result<PhysicalPoint, WindowsError> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }
        .map_err(|error| WindowsError::Platform(format!("GetCursorPos failed: {error}")))?;
    Ok(PhysicalPoint {
        x: point.x,
        y: point.y,
    })
}

/// Handle of the current foreground top-level window, if any.
pub fn foreground_window_handle() -> Option<isize> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        None
    } else {
        Some(hwnd.0 as isize)
    }
}

/// Process id owning `hwnd`; invalid handles and pid 0 return `None`.
pub fn window_process_id(hwnd: isize) -> Option<u32> {
    if hwnd == 0 {
        return None;
    }
    let hwnd = to_hwnd(hwnd);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }
    let mut pid = 0u32;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if thread_id == 0 || pid == 0 {
        None
    } else {
        Some(pid)
    }
}

/// Best-effort foreground restoration for an already visible, non-minimized
/// window. Minimized/invisible/destroyed windows return `Ok(false)` without
/// forcing `SW_RESTORE` (never disrupts maximized/normal window state).
pub fn restore_foreground_window(hwnd: isize) -> Result<bool, WindowsError> {
    if hwnd == 0 {
        return Ok(false);
    }
    let hwnd = to_hwnd(hwnd);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Ok(false);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return Ok(false);
    }
    if unsafe { GetForegroundWindow() } == hwnd {
        return Ok(true);
    }
    ensure_target_not_elevated(hwnd)?;
    Ok(set_foreground_with_fallbacks(hwnd))
}

/// Native Windows window manager backed by `EnumWindows`/Win32 focus APIs.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32WindowManager;

impl Win32WindowManager {
    fn focus_validated_window(&self, hwnd: HWND) -> Result<WindowInfo, WindowsError> {
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Err(WindowsError::InvalidInput(
                "cannot focus an invalid window handle".to_owned(),
            ));
        }
        ensure_target_not_elevated(hwnd)?;
        if unsafe { IsIconic(hwnd) }.as_bool() || !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
            }
        }

        if !set_foreground_with_fallbacks(hwnd) {
            return Err(WindowsError::Platform(format!(
                "SetForegroundWindow failed for hwnd {:#x}",
                hwnd.0 as isize
            )));
        }
        Ok(query_window_info(hwnd))
    }
}

impl WindowManager for Win32WindowManager {
    fn list_windows(&self) -> Result<Vec<WindowInfo>, WindowsError> {
        enumerate_windows(false)
    }

    fn focus_window(&self, hwnd: isize) -> Result<WindowInfo, WindowsError> {
        if hwnd == 0 {
            return Err(WindowsError::InvalidInput(
                "window handle must not be zero".to_owned(),
            ));
        }
        self.focus_validated_window(to_hwnd(hwnd))
    }

    fn foreground_window(&self) -> Result<Option<WindowInfo>, WindowsError> {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return Ok(None);
        }
        Ok(Some(query_window_info(hwnd)))
    }

    fn focus_by_query(&self, query: &str) -> Result<WindowInfo, WindowsError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(WindowsError::InvalidInput(
                "window query must not be empty".to_owned(),
            ));
        }
        let visible = self.list_windows()?;
        let best: Option<WindowMatch> = select_best_window(&visible, query);
        let chosen = match best {
            Some(found) => found,
            None => {
                let all_titled = enumerate_windows(true)?;
                select_best_window(&all_titled, query).ok_or_else(|| {
                    WindowsError::InvalidInput(format!(
                        "no top-level window matched query `{query}`"
                    ))
                })?
            }
        };
        self.focus_window(chosen.window.hwnd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn current_cursor_position_smoke() {
        let point = current_cursor_position().expect("GetCursorPos should succeed");
        let _ = (point.x, point.y);
    }

    #[test]
    fn foreground_window_handle_and_process_id_smoke() {
        assert_eq!(window_process_id(0), None);
        if let Some(hwnd) = foreground_window_handle() {
            assert_ne!(hwnd, 0);
            assert!(window_process_id(hwnd).is_some());
        }
    }

    #[test]
    fn restore_foreground_window_zero_is_safe_noop() {
        assert!(!restore_foreground_window(0).expect("zero handle must be safe"));
    }

    #[test]
    fn list_windows_readonly_smoke_fast_and_non_empty() {
        let manager = Win32WindowManager;
        let started = Instant::now();
        let windows = manager.list_windows().expect("EnumWindows should succeed");
        let elapsed = started.elapsed();
        assert!(
            !windows.is_empty(),
            "expected at least one top-level window"
        );
        assert!(
            elapsed < Duration::from_millis(100),
            "list_windows took {elapsed:?}"
        );
    }
}
