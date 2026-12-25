//! Win32 clipboard text access with RAII cleanup and bounded retry.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use crate::error::WindowsError;
use crate::input::ClipboardProvider;

const OPEN_CLIPBOARD_ATTEMPTS: u32 = 10;
const OPEN_CLIPBOARD_RETRY_DELAY_MS: u64 = 10;
static CLIPBOARD_RETRY_COUNT: AtomicU64 = AtomicU64::new(0);

/// Cumulative count of clipboard lock retries since process start.
pub fn clipboard_retry_count() -> u64 {
    CLIPBOARD_RETRY_COUNT.load(Ordering::Relaxed)
}

fn clipboard_format() -> u32 {
    u32::from(CF_UNICODETEXT.0)
}

/// RAII guard around an opened clipboard.
struct ClipboardGuard;

impl ClipboardGuard {
    fn open_with_retry() -> Result<Self, WindowsError> {
        let mut last_error = String::from("unknown error");
        for attempt in 0..OPEN_CLIPBOARD_ATTEMPTS {
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(error) => {
                    last_error = error.to_string();
                    if attempt + 1 < OPEN_CLIPBOARD_ATTEMPTS {
                        CLIPBOARD_RETRY_COUNT.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(OPEN_CLIPBOARD_RETRY_DELAY_MS));
                    }
                }
            }
        }
        Err(WindowsError::Clipboard(format!(
            "OpenClipboard failed after {OPEN_CLIPBOARD_ATTEMPTS} attempts: {last_error}"
        )))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// Releases the mapping of a global clipboard memory handle on drop.
struct GlobalLockGuard {
    handle: HGLOBAL,
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.handle) };
    }
}

/// Win32 clipboard backed by `CF_UNICODETEXT`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32Clipboard;

impl ClipboardProvider for Win32Clipboard {
    fn read_text(&self) -> Result<Option<String>, WindowsError> {
        let format = clipboard_format();
        let _clipboard = ClipboardGuard::open_with_retry()?;

        if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            return Ok(None);
        }

        let handle = unsafe { GetClipboardData(format) }.map_err(|error| {
            WindowsError::Clipboard(format!("GetClipboardData failed: {error}"))
        })?;
        let global = HGLOBAL(handle.0);
        let byte_len = unsafe { GlobalSize(global) };
        if byte_len < 2 {
            return Ok(Some(String::new()));
        }

        let raw = unsafe { GlobalLock(global) };
        if raw.is_null() {
            return Err(WindowsError::Clipboard(format!(
                "GlobalLock failed (last error: {})",
                unsafe { windows::Win32::Foundation::GetLastError().0 }
            )));
        }
        let _lock_guard = GlobalLockGuard { handle: global };
        let unit_capacity = byte_len / std::mem::size_of::<u16>();
        // SAFETY: GlobalLock returned a valid pointer to at least byte_len
        // readable bytes owned by the clipboard allocation.
        let units = unsafe { std::slice::from_raw_parts(raw.cast::<u16>(), unit_capacity) };
        let len = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(unit_capacity);
        Ok(Some(String::from_utf16_lossy(&units[..len])))
    }

    fn write_text(&self, text: &str) -> Result<(), WindowsError> {
        let format = clipboard_format();
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let byte_len = wide
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| WindowsError::Clipboard("text buffer size overflow".to_owned()))?;

        let _clipboard = ClipboardGuard::open_with_retry()?;
        unsafe { EmptyClipboard() }
            .map_err(|error| WindowsError::Clipboard(format!("EmptyClipboard failed: {error}")))?;

        let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
            .map_err(|error| WindowsError::Clipboard(format!("GlobalAlloc failed: {error}")))?;
        let raw = unsafe { GlobalLock(global) };
        if raw.is_null() {
            let _ = unsafe { windows::Win32::Foundation::GlobalFree(Some(global)) };
            return Err(WindowsError::Clipboard(format!(
                "GlobalLock failed (last error: {})",
                unsafe { windows::Win32::Foundation::GetLastError().0 }
            )));
        }
        // SAFETY: raw is valid for byte_len writable bytes and wide fits.
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), raw.cast::<u16>(), wide.len());
        }
        let _ = unsafe { GlobalUnlock(global) };

        match unsafe { SetClipboardData(format, Some(HANDLE(global.0))) } {
            Ok(_) => Ok(()),
            Err(error) => {
                let _ = unsafe { windows::Win32::Foundation::GlobalFree(Some(global)) };
                Err(WindowsError::Clipboard(format!(
                    "SetClipboardData failed: {error}"
                )))
            }
        }
    }
}
