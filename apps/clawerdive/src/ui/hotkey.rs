//! Global hotkey specification parsing and registration wrapper.

use std::fmt;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

/// One non-modifier key supported by the hotkey parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    Space,
    Letter(char),
    Digit(u8),
    Function(u8),
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Space => f.write_str("Space"),
            Self::Letter(ch) => write!(f, "{ch}"),
            Self::Digit(digit) => write!(f, "{digit}"),
            Self::Function(number) => write!(f, "F{number}"),
        }
    }
}

/// Parsed global hotkey with canonical modifier flags and main key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParsedHotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: HotkeyKey,
}

impl ParsedHotkey {
    /// Convert modifiers into the `global-hotkey` bitflags type.
    pub fn modifiers(self) -> Modifiers {
        let mut modifiers = Modifiers::empty();
        if self.ctrl {
            modifiers |= Modifiers::CONTROL;
        }
        if self.alt {
            modifiers |= Modifiers::ALT;
        }
        if self.shift {
            modifiers |= Modifiers::SHIFT;
        }
        if self.win {
            modifiers |= Modifiers::SUPER;
        }
        modifiers
    }

    /// Convert the main key into the `global-hotkey` `Code` enum.
    pub fn code(self) -> Code {
        match self.key {
            HotkeyKey::Space => Code::Space,
            HotkeyKey::Letter(ch) => match ch {
                'A' => Code::KeyA,
                'B' => Code::KeyB,
                'C' => Code::KeyC,
                'D' => Code::KeyD,
                'E' => Code::KeyE,
                'F' => Code::KeyF,
                'G' => Code::KeyG,
                'H' => Code::KeyH,
                'I' => Code::KeyI,
                'J' => Code::KeyJ,
                'K' => Code::KeyK,
                'L' => Code::KeyL,
                'M' => Code::KeyM,
                'N' => Code::KeyN,
                'O' => Code::KeyO,
                'P' => Code::KeyP,
                'Q' => Code::KeyQ,
                'R' => Code::KeyR,
                'S' => Code::KeyS,
                'T' => Code::KeyT,
                'U' => Code::KeyU,
                'V' => Code::KeyV,
                'W' => Code::KeyW,
                'X' => Code::KeyX,
                'Y' => Code::KeyY,
                'Z' => Code::KeyZ,
                _ => Code::KeyA,
            },
            HotkeyKey::Digit(digit) => match digit {
                0 => Code::Digit0,
                1 => Code::Digit1,
                2 => Code::Digit2,
                3 => Code::Digit3,
                4 => Code::Digit4,
                5 => Code::Digit5,
                6 => Code::Digit6,
                7 => Code::Digit7,
                8 => Code::Digit8,
                _ => Code::Digit9,
            },
            HotkeyKey::Function(number) => match number {
                1 => Code::F1,
                2 => Code::F2,
                3 => Code::F3,
                4 => Code::F4,
                5 => Code::F5,
                6 => Code::F6,
                7 => Code::F7,
                8 => Code::F8,
                9 => Code::F9,
                10 => Code::F10,
                11 => Code::F11,
                _ => Code::F12,
            },
        }
    }

    /// Build a `global-hotkey` hotkey descriptor.
    pub fn to_global_hotkey(self) -> HotKey {
        let modifiers = self.modifiers();
        let mods = if modifiers.is_empty() {
            None
        } else {
            Some(modifiers)
        };
        HotKey::new(mods, self.code())
    }

    /// Canonical human-readable representation.
    pub fn to_spec_string(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if self.alt {
            parts.push("Alt".to_owned());
        }
        if self.shift {
            parts.push("Shift".to_owned());
        }
        if self.win {
            parts.push("Win".to_owned());
        }
        parts.push(self.key.to_string());
        parts.join("+")
    }
}

impl fmt::Display for ParsedHotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_spec_string())
    }
}

/// Parse a hotkey specification such as `Ctrl+Shift+Space`.
pub fn parse_hotkey_spec(spec: &str) -> Result<ParsedHotkey, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("热键不能为空".to_owned());
    }
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut win = false;
    let mut key: Option<HotkeyKey> = None;
    for raw in trimmed.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(format!("热键 `{spec}` 包含空段"));
        }
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "win" => win = true,
            _ => {
                if key.is_some() {
                    return Err(format!("热键 `{spec}` 只能包含一个主键，发现 `{token}`"));
                }
                key = Some(parse_key_token(token)?);
            }
        }
    }
    let Some(key) = key else {
        return Err(format!("热键 `{spec}` 缺少主键（仅有修饰键）"));
    };
    Ok(ParsedHotkey {
        ctrl,
        alt,
        shift,
        win,
        key,
    })
}

fn parse_key_token(token: &str) -> Result<HotkeyKey, String> {
    let upper = token.to_ascii_uppercase();
    if upper == "SPACE" {
        return Ok(HotkeyKey::Space);
    }
    if upper.len() == 1 {
        let ch = upper.chars().next().unwrap_or('A');
        if ch.is_ascii_alphabetic() {
            return Ok(HotkeyKey::Letter(ch));
        }
        if let Some(digit) = ch.to_digit(10) {
            return Ok(HotkeyKey::Digit(u8::try_from(digit).unwrap_or(0)));
        }
    }
    if let Some(rest) = upper.strip_prefix('F') {
        if !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(number) = rest.parse::<u8>() {
                if (1..=12).contains(&number) {
                    return Ok(HotkeyKey::Function(number));
                }
            }
        }
    }
    Err(format!("未知热键键名 `{token}`"))
}

/// Registered global hotkey handle with graceful failure state.
pub struct GlobalHotkeyHandle {
    manager: Option<GlobalHotKeyManager>,
    hotkey: Option<HotKey>,
    parsed: Option<ParsedHotkey>,
    registered: bool,
    status: String,
}

impl GlobalHotkeyHandle {
    /// Parse and register `spec`. Failures are reported in `status()` and via
    /// `tracing::warn!` instead of panicking the application.
    pub fn register(spec: &str) -> Self {
        let parsed = match parse_hotkey_spec(spec) {
            Ok(parsed) => parsed,
            Err(error) => {
                let status = format!("热键未注册: {error}");
                tracing::warn!(%status, "invalid global hotkey specification");
                return Self {
                    manager: None,
                    hotkey: None,
                    parsed: None,
                    registered: false,
                    status,
                };
            }
        };
        Self::register_parsed(parsed)
    }

    fn register_parsed(parsed: ParsedHotkey) -> Self {
        let manager = match GlobalHotKeyManager::new() {
            Ok(manager) => manager,
            Err(error) => {
                let status = format!("热键管理器初始化失败: {error}");
                tracing::warn!(%status, "failed to initialize global hotkey manager");
                return Self {
                    manager: None,
                    hotkey: None,
                    parsed: Some(parsed),
                    registered: false,
                    status,
                };
            }
        };
        let hotkey = parsed.to_global_hotkey();
        match manager.register(hotkey) {
            Ok(()) => Self {
                manager: Some(manager),
                hotkey: Some(hotkey),
                parsed: Some(parsed),
                registered: true,
                status: format!("已注册全局热键: {}", parsed.to_spec_string()),
            },
            Err(error) => {
                let status = format!("热键注册失败 ({}): {error}", parsed.to_spec_string());
                tracing::warn!(%status, "failed to register global hotkey");
                Self {
                    manager: None,
                    hotkey: None,
                    parsed: Some(parsed),
                    registered: false,
                    status,
                }
            }
        }
    }

    /// Human-readable registration status suitable for the settings panel.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Whether the hotkey registered successfully.
    pub fn is_registered(&self) -> bool {
        self.registered
    }

    /// Parsed hotkey when parsing succeeded, even if OS registration failed.
    #[allow(dead_code)]
    pub fn parsed(&self) -> Option<ParsedHotkey> {
        self.parsed
    }

    /// Non-blocking poll for a press of this hotkey.
    pub fn poll_pressed(&self) -> bool {
        if !self.registered {
            return false;
        }
        let Some(hotkey) = self.hotkey else {
            return false;
        };
        let mut pressed = false;
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.id == hotkey.id() && event.state == HotKeyState::Pressed {
                pressed = true;
            }
        }
        pressed
    }

    /// Unregister the hotkey if it was registered.
    pub fn unregister(&mut self) {
        if let (Some(manager), Some(hotkey)) = (self.manager.take(), self.hotkey.take()) {
            if let Err(error) = manager.unregister(hotkey) {
                tracing::warn!(%error, "failed to unregister global hotkey");
            }
        }
        self.registered = false;
    }
}

impl Drop for GlobalHotkeyHandle {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_hotkey_combinations() {
        let space = parse_hotkey_spec("Ctrl+Shift+Space").expect("parse Ctrl+Shift+Space");
        assert!(space.ctrl && space.shift && !space.alt && !space.win);
        assert_eq!(space.key, HotkeyKey::Space);

        let alt_space = parse_hotkey_spec("Alt+Space").expect("parse Alt+Space");
        assert!(alt_space.alt && !alt_space.ctrl);
        assert_eq!(alt_space.key, HotkeyKey::Space);

        let f4 = parse_hotkey_spec("Alt+F4").expect("parse Alt+F4");
        assert!(f4.alt);
        assert_eq!(f4.key, HotkeyKey::Function(4));

        let win_d = parse_hotkey_spec("Win+Shift+D").expect("parse Win+Shift+D");
        assert!(win_d.win && win_d.shift);
        assert_eq!(win_d.key, HotkeyKey::Letter('D'));
    }

    #[test]
    fn parser_is_case_and_whitespace_insensitive() {
        let parsed = parse_hotkey_spec("  ctrl + alt + k  ").expect("parse spaced lowercase");
        assert!(parsed.ctrl && parsed.alt);
        assert_eq!(parsed.key, HotkeyKey::Letter('K'));
        assert_eq!(parsed.to_spec_string(), "Ctrl+Alt+K");

        let digits = parse_hotkey_spec("ctrl+shift+9").expect("parse digit");
        assert_eq!(digits.key, HotkeyKey::Digit(9));
        assert_eq!(digits.code(), Code::Digit9);

        let f12 = parse_hotkey_spec("f12").expect("parse function key");
        assert_eq!(f12.key, HotkeyKey::Function(12));
        assert_eq!(f12.code(), Code::F12);
    }

    #[test]
    fn parser_rejects_empty_modifier_only_and_unknown_specs() {
        for invalid in [
            "",
            "   ",
            "Ctrl",
            "Ctrl+Shift",
            "Ctrl+",
            "Ctrl++K",
            "Ctrl+Banana",
            "Ctrl+A+B",
            "F13",
            "Ctrl+F0",
        ] {
            assert!(
                parse_hotkey_spec(invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
    }

    #[test]
    fn parsed_hotkey_maps_to_global_hotkey_descriptor() {
        let parsed = parse_hotkey_spec("Ctrl+Alt+K").expect("parse");
        let hotkey = parsed.to_global_hotkey();
        assert_eq!(hotkey.key, Code::KeyK);
        assert!(hotkey.mods.contains(Modifiers::CONTROL));
        assert!(hotkey.mods.contains(Modifiers::ALT));
        assert!(!hotkey.mods.contains(Modifiers::SHIFT));
    }

    #[test]
    fn invalid_or_unavailable_registration_degrades_without_panicking() {
        let invalid = GlobalHotkeyHandle::register("Ctrl+DefinitelyUnknown");
        assert!(!invalid.is_registered());
        assert!(invalid.status().contains("热键"));
        assert!(!invalid.poll_pressed());
    }
}
