//! UIPI integrity-level probing for the current process and foreground window.

use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};

use crate::error::WindowsError;

/// Owns a Win32 handle and closes it on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Read-only UIPI integrity report for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityCheckReport {
    /// Integrity RID of the current process (for example 8192 = medium).
    pub current_rid: u32,
    /// Integrity RID of the foreground window's process when readable.
    pub foreground_rid: Option<u32>,
    /// Title of the foreground window (may be empty when unreadable).
    pub foreground_title: String,
    /// True when the foreground window runs at a higher integrity level or
    /// cannot be opened due to access denial (SendInput would be blocked).
    pub elevated_blocked: bool,
}

/// Foreground window process id and title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundWindowInfo {
    pub pid: u32,
    pub title: String,
}

fn integrity_rid_from_token(token: HANDLE) -> Result<u32, WindowsError> {
    let mut needed = 0u32;
    // First call queries the required buffer size and is expected to fail
    // with ERROR_INSUFFICIENT_BUFFER.
    let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed) };
    if needed == 0 {
        return Err(WindowsError::Platform(
            "GetTokenInformation(TokenIntegrityLevel) returned no required size".to_owned(),
        ));
    }

    let mut buffer = vec![0u8; needed as usize];
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut returned,
        )
    }
    .map_err(|error| {
        WindowsError::Platform(format!(
            "GetTokenInformation(TokenIntegrityLevel) failed: {error}"
        ))
    })?;

    // SAFETY: buffer contains a TOKEN_MANDATORY_LABEL written by Windows; use
    // read_unaligned because Vec<u8> only guarantees alignment 1.
    let label: TOKEN_MANDATORY_LABEL =
        unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()) };
    let sid = label.Label.Sid;
    if sid.is_invalid() {
        return Err(WindowsError::Platform(
            "integrity token has a null SID".to_owned(),
        ));
    }

    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return Err(WindowsError::Platform(
            "GetSidSubAuthorityCount returned null".to_owned(),
        ));
    }
    // SAFETY: Windows guarantees count_ptr points into the valid SID buffer.
    let count = unsafe { *count_ptr };
    if count == 0 {
        return Err(WindowsError::Platform(
            "integrity SID has zero sub-authorities".to_owned(),
        ));
    }
    let last_index = u32::from(count) - 1;
    let rid_ptr = unsafe { GetSidSubAuthority(sid, last_index) };
    if rid_ptr.is_null() {
        return Err(WindowsError::Platform(
            "GetSidSubAuthority returned null".to_owned(),
        ));
    }
    // SAFETY: rid_ptr points to the last RID inside the valid integrity SID.
    Ok(unsafe { *rid_ptr })
}

/// Integrity RID of the current process.
pub fn current_integrity_rid() -> Result<u32, WindowsError> {
    let mut token = HANDLE::default();
    match unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } {
        Ok(()) => {}
        Err(error) if error.code() == E_ACCESSDENIED => {
            return Err(WindowsError::ElevationRequired);
        }
        Err(error) => {
            return Err(WindowsError::Platform(format!(
                "OpenProcessToken(current) failed: {error}"
            )));
        }
    }
    let token = OwnedHandle(token);
    integrity_rid_from_token(token.0)
}

/// Integrity RID of another process by PID.
///
/// Returns [`WindowsError::ElevationRequired`] when the process cannot be
/// opened due to access denial.
pub fn process_integrity_rid(pid: u32) -> Result<u32, WindowsError> {
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => OwnedHandle(handle),
        Err(error) if error.code() == E_ACCESSDENIED => {
            return Err(WindowsError::ElevationRequired);
        }
        Err(error) => {
            return Err(WindowsError::Platform(format!(
                "OpenProcess(pid={pid}) failed: {error}"
            )));
        }
    };

    let mut token = HANDLE::default();
    match unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } {
        Ok(()) => {}
        Err(error) if error.code() == E_ACCESSDENIED => {
            return Err(WindowsError::ElevationRequired);
        }
        Err(error) => {
            return Err(WindowsError::Platform(format!(
                "OpenProcessToken(pid={pid}) failed: {error}"
            )));
        }
    }
    let token = OwnedHandle(token);
    integrity_rid_from_token(token.0)
}

/// Current foreground window's process id and title.
pub fn foreground_window_info() -> Result<Option<ForegroundWindowInfo>, WindowsError> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return Ok(None);
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return Ok(None);
    }

    let length = unsafe { GetWindowTextLengthW(hwnd) };
    let capped = usize::try_from(length.max(0)).unwrap_or(0).min(512);
    let mut buffer = vec![0u16; capped + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    let count = usize::try_from(copied.max(0))
        .unwrap_or(0)
        .min(buffer.len());
    let title = String::from_utf16_lossy(&buffer[..count]);
    Ok(Some(ForegroundWindowInfo { pid, title }))
}

/// Probe current and foreground integrity levels without modifying state.
pub fn probe_foreground_integrity() -> Result<IntegrityCheckReport, WindowsError> {
    let current_rid = current_integrity_rid()?;
    match foreground_window_info()? {
        Some(info) => match process_integrity_rid(info.pid) {
            Ok(foreground_rid) => Ok(IntegrityCheckReport {
                current_rid,
                foreground_rid: Some(foreground_rid),
                foreground_title: info.title,
                elevated_blocked: foreground_rid > current_rid,
            }),
            Err(WindowsError::ElevationRequired) => Ok(IntegrityCheckReport {
                current_rid,
                foreground_rid: None,
                foreground_title: info.title,
                elevated_blocked: true,
            }),
            Err(error) => Err(error),
        },
        None => Ok(IntegrityCheckReport {
            current_rid,
            foreground_rid: None,
            foreground_title: String::new(),
            elevated_blocked: false,
        }),
    }
}

/// Validate that synthesized input to the current foreground window is not
/// blocked by UIPI.
pub fn ensure_foreground_not_elevated() -> Result<(), WindowsError> {
    let report = probe_foreground_integrity()?;
    if report.elevated_blocked
        || report
            .foreground_rid
            .is_some_and(|rid| rid > report.current_rid)
    {
        Err(WindowsError::ElevationRequired)
    } else {
        Ok(())
    }
}
