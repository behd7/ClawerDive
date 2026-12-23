use crate::coords::PhysicalPoint;
use crate::error::WindowsError;

/// Mouse button used for synthesized clicks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Synthesizes a left double click.
    DoubleLeft,
}

/// Scroll direction for mouse wheel input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Structured virtual keys commonly used for hotkeys and text routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VirtualKey {
    Ctrl,
    Alt,
    Shift,
    Win,
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Space,
    Up,
    Down,
    Left,
    Right,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    /// ASCII letter `A`..=`Z` (uppercase).
    Letter(char),
    /// ASCII digit `0`..=`9`.
    Digit(u8),
}

impl VirtualKey {
    /// Parse a single key name (case-insensitive).
    pub fn parse_token(token: &str) -> Result<Self, WindowsError> {
        let normalized = token.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Err(WindowsError::InvalidInput(
                "hotkey token must not be empty".to_owned(),
            ));
        }

        let key = match normalized.as_str() {
            "ctrl" | "control" => Self::Ctrl,
            "alt" | "menu" => Self::Alt,
            "shift" => Self::Shift,
            "win" | "windows" | "super" => Self::Win,
            "enter" | "return" => Self::Enter,
            "esc" | "escape" => Self::Escape,
            "tab" => Self::Tab,
            "backspace" | "back" => Self::Backspace,
            "delete" | "del" => Self::Delete,
            "space" | "spacebar" => Self::Space,
            "up" | "arrowup" => Self::Up,
            "down" | "arrowdown" => Self::Down,
            "left" | "arrowleft" => Self::Left,
            "right" | "arrowright" => Self::Right,
            "f1" => Self::F1,
            "f2" => Self::F2,
            "f3" => Self::F3,
            "f4" => Self::F4,
            "f5" => Self::F5,
            "f6" => Self::F6,
            "f7" => Self::F7,
            "f8" => Self::F8,
            "f9" => Self::F9,
            "f10" => Self::F10,
            "f11" => Self::F11,
            "f12" => Self::F12,
            other => {
                let mut chars = other.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) if ch.is_ascii_lowercase() => {
                        Self::Letter(ch.to_ascii_uppercase())
                    }
                    (Some(ch), None) if ch.is_ascii_digit() => {
                        let digit = ch.to_digit(10).ok_or_else(|| {
                            WindowsError::InvalidInput(format!(
                                "invalid digit in hotkey token `{token}`"
                            ))
                        })?;
                        Self::Digit(u8::try_from(digit).map_err(|_| {
                            WindowsError::InvalidInput(format!(
                                "digit out of range in hotkey token `{token}`"
                            ))
                        })?)
                    }
                    _ => {
                        return Err(WindowsError::InvalidInput(format!(
                            "unknown hotkey token `{token}`"
                        )));
                    }
                }
            }
        };
        Ok(key)
    }
}

/// Parse a sequence of hotkey tokens such as `["ctrl", "shift", "space"]`.
pub fn parse_hotkey_tokens(tokens: &[&str]) -> Result<Vec<VirtualKey>, WindowsError> {
    if tokens.is_empty() {
        return Err(WindowsError::InvalidInput(
            "hotkey must contain at least one key".to_owned(),
        ));
    }
    tokens
        .iter()
        .map(|token| VirtualKey::parse_token(token))
        .collect()
}

/// Windows virtual-key code for a [`VirtualKey`].
pub fn virtual_key_code(key: VirtualKey) -> u16 {
    match key {
        VirtualKey::Ctrl => 0x11,
        VirtualKey::Alt => 0x12,
        VirtualKey::Shift => 0x10,
        VirtualKey::Win => 0x5B,
        VirtualKey::Enter => 0x0D,
        VirtualKey::Escape => 0x1B,
        VirtualKey::Tab => 0x09,
        VirtualKey::Backspace => 0x08,
        VirtualKey::Delete => 0x2E,
        VirtualKey::Space => 0x20,
        VirtualKey::Up => 0x26,
        VirtualKey::Down => 0x28,
        VirtualKey::Left => 0x25,
        VirtualKey::Right => 0x27,
        VirtualKey::F1 => 0x70,
        VirtualKey::F2 => 0x71,
        VirtualKey::F3 => 0x72,
        VirtualKey::F4 => 0x73,
        VirtualKey::F5 => 0x74,
        VirtualKey::F6 => 0x75,
        VirtualKey::F7 => 0x76,
        VirtualKey::F8 => 0x77,
        VirtualKey::F9 => 0x78,
        VirtualKey::F10 => 0x79,
        VirtualKey::F11 => 0x7A,
        VirtualKey::F12 => 0x7B,
        VirtualKey::Letter(ch) => u16::from(ch.to_ascii_uppercase() as u8),
        VirtualKey::Digit(digit) => u16::from(b'0').saturating_add(u16::from(digit)),
    }
}

/// Whether the key requires `KEYEVENTF_EXTENDEDKEY` when injected.
pub fn is_extended_key(key: VirtualKey) -> bool {
    matches!(
        key,
        VirtualKey::Win
            | VirtualKey::Up
            | VirtualKey::Down
            | VirtualKey::Left
            | VirtualKey::Right
            | VirtualKey::Delete
    )
}

/// Abstraction over synthesized desktop input.
///
/// The real `SendInput` implementation lives in `win32::input` on Windows.
pub trait InputController {
    /// Move the cursor to an absolute virtual-desktop physical point.
    fn move_cursor(&mut self, point: PhysicalPoint) -> Result<(), WindowsError>;

    /// Click a mouse button at an absolute virtual-desktop physical point.
    fn click(&mut self, point: PhysicalPoint, button: MouseButton) -> Result<(), WindowsError>;

    /// Double-click the left mouse button at a physical point.
    fn double_click(&mut self, point: PhysicalPoint) -> Result<(), WindowsError>;

    /// Scroll by `amount` wheel steps in `direction`, optionally after moving
    /// to `at`.
    fn scroll(
        &mut self,
        direction: ScrollDirection,
        amount: i32,
        at: Option<PhysicalPoint>,
    ) -> Result<(), WindowsError>;

    /// Hold `keys` in order, then release them in reverse order.
    fn hotkey(&mut self, keys: &[VirtualKey]) -> Result<(), WindowsError>;

    /// Type Unicode text, using clipboard paste with restore for long or
    /// multiline input.
    fn type_text(&mut self, text: &str) -> Result<(), WindowsError>;
}

/// Abstraction over clipboard text access used by input routing and tools.
pub trait ClipboardProvider {
    /// Read Unicode clipboard text; `None` when no text format is available.
    fn read_text(&self) -> Result<Option<String>, WindowsError>;

    /// Replace the clipboard with Unicode text.
    fn write_text(&self, text: &str) -> Result<(), WindowsError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_case_hotkey_tokens() {
        let keys = parse_hotkey_tokens(&["CTRL", "Shift", "Space"]).expect("valid hotkey");
        assert_eq!(
            keys,
            vec![VirtualKey::Ctrl, VirtualKey::Shift, VirtualKey::Space]
        );

        let alt_f4 = parse_hotkey_tokens(&["Alt", "f4"]).expect("valid alt+f4");
        assert_eq!(alt_f4, vec![VirtualKey::Alt, VirtualKey::F4]);
    }

    #[test]
    fn parses_letters_digits_and_named_keys() {
        let keys = parse_hotkey_tokens(&["w", "i", "n", "enter", "esc", "9", "f12"])
            .expect("valid key set");
        assert_eq!(
            keys,
            vec![
                VirtualKey::Letter('W'),
                VirtualKey::Letter('I'),
                VirtualKey::Letter('N'),
                VirtualKey::Enter,
                VirtualKey::Escape,
                VirtualKey::Digit(9),
                VirtualKey::F12,
            ]
        );
    }

    #[test]
    fn rejects_empty_and_unknown_hotkey_tokens() {
        let error = parse_hotkey_tokens(&[]).expect_err("empty list must be rejected");
        assert!(matches!(error, WindowsError::InvalidInput(_)));

        let error = parse_hotkey_tokens(&["ctrl", " "]).expect_err("empty token must fail");
        assert!(matches!(error, WindowsError::InvalidInput(_)));

        let error =
            parse_hotkey_tokens(&["ctrl", "hyperkey"]).expect_err("unknown token must fail");
        assert!(matches!(error, WindowsError::InvalidInput(_)));
    }

    #[test]
    fn maps_virtual_keys_to_win32_codes() {
        assert_eq!(virtual_key_code(VirtualKey::Ctrl), 0x11);
        assert_eq!(virtual_key_code(VirtualKey::Win), 0x5B);
        assert_eq!(virtual_key_code(VirtualKey::Escape), 0x1B);
        assert_eq!(virtual_key_code(VirtualKey::F4), 0x73);
        assert_eq!(virtual_key_code(VirtualKey::F12), 0x7B);
        assert_eq!(virtual_key_code(VirtualKey::Letter('v')), 0x56);
        assert_eq!(virtual_key_code(VirtualKey::Letter('V')), 0x56);
        assert_eq!(virtual_key_code(VirtualKey::Digit(7)), 0x37);
        assert!(is_extended_key(VirtualKey::Delete));
        assert!(is_extended_key(VirtualKey::Win));
        assert!(!is_extended_key(VirtualKey::Letter('A')));
        let win_key = parse_hotkey_tokens(&["Win", "r"]).expect("valid win hotkey");
        assert_eq!(win_key, vec![VirtualKey::Win, VirtualKey::Letter('R')]);
        assert!(is_extended_key(win_key[0]));
    }
}
