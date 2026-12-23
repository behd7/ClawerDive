//! `SendInput` implementation of [`InputController`] with UIPI validation.

use std::time::Duration;

use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    VIRTUAL_KEY,
};

use crate::coords::{physical_to_sendinput_absolute, PhysicalPoint};
use crate::error::WindowsError;
use crate::input::{
    is_extended_key, virtual_key_code, ClipboardProvider, InputController, MouseButton,
    ScrollDirection, VirtualKey,
};

use super::clipboard::Win32Clipboard;
use super::dpi::virtual_desktop_rect;
use super::uipi::ensure_foreground_not_elevated;

const SHORT_TEXT_MAX_UTF16_UNITS: usize = 64;
const CLIPBOARD_PASTE_DELAY_MS: u64 = 50;
const DOUBLE_CLICK_DELAY_MS: u64 = 40;

fn mouse_move_flags() -> MOUSE_EVENT_FLAGS {
    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn keyboard_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), WindowsError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let cb_size = i32::try_from(std::mem::size_of::<INPUT>())
        .map_err(|_| WindowsError::Platform("INPUT structure size exceeds i32".to_owned()))?;
    let expected = u32::try_from(inputs.len()).unwrap_or(u32::MAX);
    let sent = unsafe { SendInput(inputs, cb_size) };
    if sent == expected {
        return Ok(());
    }

    // A failed SendInput can mean UIPI blocked input to an elevated window;
    // probe again before reporting a generic platform error.
    match ensure_foreground_not_elevated() {
        Err(WindowsError::ElevationRequired) => Err(WindowsError::ElevationRequired),
        _ => {
            let last_error = unsafe { GetLastError() };
            Err(WindowsError::Platform(format!(
                "SendInput inserted {sent} of {expected} events (Win32 error {})",
                last_error.0
            )))
        }
    }
}

fn key_input_event(key: VirtualKey, key_up: bool) -> INPUT {
    let vk = virtual_key_code(key);
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) };
    let scan = u16::try_from(scan).unwrap_or(0);
    let mut flags = KEYBD_EVENT_FLAGS::default();
    if is_extended_key(key) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard_input(vk, scan, flags)
}

fn absolute_position(point: PhysicalPoint) -> Result<(i32, i32), WindowsError> {
    let desktop = virtual_desktop_rect()?;
    physical_to_sendinput_absolute(point, desktop)
}

/// Win32 `SendInput` controller.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32InputController;

impl Win32InputController {
    /// Create a new input controller.
    pub fn new() -> Self {
        Self
    }

    fn click_events(point: PhysicalPoint, button: MouseButton) -> Result<Vec<INPUT>, WindowsError> {
        let (dx, dy) = absolute_position(point)?;
        let (down, up) = match button {
            MouseButton::Left | MouseButton::DoubleLeft => {
                (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
            }
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        };
        Ok(vec![
            mouse_input(dx, dy, 0, mouse_move_flags()),
            mouse_input(0, 0, 0, down),
            mouse_input(0, 0, 0, up),
        ])
    }

    fn double_click_impl(&self, point: PhysicalPoint) -> Result<(), WindowsError> {
        ensure_foreground_not_elevated()?;
        let single = Self::click_events(point, MouseButton::Left)?;
        send_inputs(&single)?;
        std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_DELAY_MS));
        let second = Self::click_events(point, MouseButton::Left)?;
        send_inputs(&second)
    }
}

impl InputController for Win32InputController {
    fn move_cursor(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        ensure_foreground_not_elevated()?;
        let (dx, dy) = absolute_position(point)?;
        send_inputs(&[mouse_input(dx, dy, 0, mouse_move_flags())])
    }

    fn click(&mut self, point: PhysicalPoint, button: MouseButton) -> Result<(), WindowsError> {
        if button == MouseButton::DoubleLeft {
            return self.double_click_impl(point);
        }
        ensure_foreground_not_elevated()?;
        let events = Self::click_events(point, button)?;
        send_inputs(&events)
    }

    fn double_click(&mut self, point: PhysicalPoint) -> Result<(), WindowsError> {
        self.double_click_impl(point)
    }

    fn scroll(
        &mut self,
        direction: ScrollDirection,
        amount: i32,
        at: Option<PhysicalPoint>,
    ) -> Result<(), WindowsError> {
        ensure_foreground_not_elevated()?;
        let steps = amount.max(0);
        if steps == 0 {
            return Ok(());
        }
        let magnitude = steps.saturating_mul(120);
        let (wheel_flag, delta) = match direction {
            ScrollDirection::Up => (MOUSEEVENTF_WHEEL, magnitude),
            ScrollDirection::Down => (MOUSEEVENTF_WHEEL, -magnitude),
            ScrollDirection::Right => (MOUSEEVENTF_HWHEEL, magnitude),
            ScrollDirection::Left => (MOUSEEVENTF_HWHEEL, -magnitude),
        };

        let mut events = Vec::with_capacity(2);
        if let Some(point) = at {
            let (dx, dy) = absolute_position(point)?;
            events.push(mouse_input(dx, dy, 0, mouse_move_flags()));
        }
        events.push(mouse_input(0, 0, delta as u32, wheel_flag));
        send_inputs(&events)
    }

    fn hotkey(&mut self, keys: &[VirtualKey]) -> Result<(), WindowsError> {
        if keys.is_empty() {
            return Err(WindowsError::InvalidInput(
                "hotkey requires at least one key".to_owned(),
            ));
        }
        ensure_foreground_not_elevated()?;
        let mut events = Vec::with_capacity(keys.len().saturating_mul(2));
        for key in keys {
            events.push(key_input_event(*key, false));
        }
        for key in keys.iter().rev() {
            events.push(key_input_event(*key, true));
        }
        send_inputs(&events)
    }

    fn type_text(&mut self, text: &str) -> Result<(), WindowsError> {
        if text.is_empty() {
            return Ok(());
        }
        ensure_foreground_not_elevated()?;

        let utf16: Vec<u16> = text.encode_utf16().collect();
        let single_line = !text.contains('\n') && !text.contains('\r');
        if single_line && utf16.len() <= SHORT_TEXT_MAX_UTF16_UNITS {
            let mut events = Vec::with_capacity(utf16.len().saturating_mul(2));
            for unit in utf16 {
                events.push(keyboard_input(0, unit, KEYEVENTF_UNICODE));
                events.push(keyboard_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
            return send_inputs(&events);
        }

        // Long or multiline text: save clipboard, paste, then restore.
        let clipboard = Win32Clipboard;
        let original = clipboard.read_text()?;
        clipboard.write_text(text)?;
        let paste_result = self.hotkey(&[VirtualKey::Ctrl, VirtualKey::Letter('V')]);
        std::thread::sleep(Duration::from_millis(CLIPBOARD_PASTE_DELAY_MS));
        let restore_text = original.as_deref().unwrap_or("");
        if let Err(error) = clipboard.write_text(restore_text) {
            tracing::warn!(%error, "failed to restore clipboard text after paste injection");
        }
        paste_result
    }
}
