//! Hotkey description.
//!
//! Lives in the wire contract because the configuration UI edits it, the core registers it, and
//! settings persist it — all three need the same notion of what `Ctrl+Space` means (spec §18).
//!
//! The text form is what a user sees and what settings store: modifiers then key, joined by
//! `+`, e.g. `Ctrl+Space`, `Ctrl+Shift+P`, `Win+F12`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Modifier keys held with the trigger key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
    /// The Windows key. Reserved by the OS for many combinations, so it often conflicts.
    pub win: bool,
}

impl Modifiers {
    #[must_use]
    pub fn is_empty(self) -> bool {
        !(self.alt || self.ctrl || self.shift || self.win)
    }
}

/// A global keyboard shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub modifiers: Modifiers,
    /// Windows virtual-key code of the trigger key.
    pub key: u16,
}

impl Hotkey {
    /// `Ctrl+Space`.
    ///
    /// Not `Alt+Space`: Raycast for Windows already uses that, and Flint should not fight a
    /// launcher the user may already have installed.
    #[must_use]
    pub fn default_palette() -> Self {
        Self {
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            key: VK_SPACE,
        }
    }
}

impl Default for Hotkey {
    fn default() -> Self {
        Self::default_palette()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyParseError {
    #[error("a hotkey cannot be empty")]
    Empty,

    #[error("a hotkey needs a key, not only modifiers")]
    ModifiersOnly,

    #[error("unknown key name: {0}")]
    UnknownKey(String),

    #[error("a hotkey can only name one non-modifier key, found '{first}' and '{second}'")]
    MultipleKeys { first: String, second: String },
}

impl FromStr for Hotkey {
    type Err = HotkeyParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut modifiers = Modifiers::default();
        let mut key: Option<(String, u16)> = None;

        let parts = text
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty());

        let mut saw_any = false;
        for part in parts {
            saw_any = true;
            let lowered = part.to_ascii_lowercase();

            match lowered.as_str() {
                "alt" => modifiers.alt = true,
                "ctrl" | "control" => modifiers.ctrl = true,
                "shift" => modifiers.shift = true,
                "win" | "super" | "meta" => modifiers.win = true,
                _ => {
                    let code = key_code(&lowered)
                        .ok_or_else(|| HotkeyParseError::UnknownKey(part.to_owned()))?;

                    if let Some((first, _)) = &key {
                        return Err(HotkeyParseError::MultipleKeys {
                            first: first.clone(),
                            second: part.to_owned(),
                        });
                    }

                    key = Some((part.to_owned(), code));
                }
            }
        }

        if !saw_any {
            return Err(HotkeyParseError::Empty);
        }

        let (_, code) = key.ok_or(HotkeyParseError::ModifiersOnly)?;

        Ok(Self {
            modifiers,
            key: code,
        })
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Fixed modifier order so a hotkey renders the same everywhere it is shown.
        for (active, name) in [
            (self.modifiers.ctrl, "Ctrl"),
            (self.modifiers.alt, "Alt"),
            (self.modifiers.shift, "Shift"),
            (self.modifiers.win, "Win"),
        ] {
            if active {
                write!(f, "{name}+")?;
            }
        }

        f.write_str(&key_name(self.key))
    }
}

// A deliberately small set: the keys a global shortcut realistically uses. Anything outside it
// is rejected with a clear message rather than silently mapped to something surprising.
const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_PRIOR: u16 = 0x21;
const VK_NEXT: u16 = 0x22;
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_INSERT: u16 = 0x2D;
const VK_DELETE: u16 = 0x2E;
const VK_F1: u16 = 0x70;
const VK_OEM_3: u16 = 0xC0;

/// Named keys, lower-cased. Letters and digits are handled separately.
const NAMED_KEYS: &[(&str, u16)] = &[
    ("backspace", VK_BACK),
    ("tab", VK_TAB),
    ("enter", VK_RETURN),
    ("return", VK_RETURN),
    ("escape", VK_ESCAPE),
    ("esc", VK_ESCAPE),
    ("space", VK_SPACE),
    ("pageup", VK_PRIOR),
    ("pagedown", VK_NEXT),
    ("end", VK_END),
    ("home", VK_HOME),
    ("left", VK_LEFT),
    ("up", VK_UP),
    ("right", VK_RIGHT),
    ("down", VK_DOWN),
    ("insert", VK_INSERT),
    ("delete", VK_DELETE),
    ("backtick", VK_OEM_3),
    ("grave", VK_OEM_3),
];

fn key_code(lowered: &str) -> Option<u16> {
    if let Some((_, code)) = NAMED_KEYS.iter().find(|(name, _)| *name == lowered) {
        return Some(*code);
    }

    // Single letter or digit: the virtual-key code equals the ASCII uppercase value.
    if lowered.len() == 1 {
        let ch = lowered.as_bytes()[0];
        if ch.is_ascii_alphanumeric() {
            return Some(u16::from(ch.to_ascii_uppercase()));
        }
    }

    // F1 through F24.
    if let Some(number) = lowered.strip_prefix('f')
        && let Ok(n) = number.parse::<u16>()
        && (1..=24).contains(&n)
    {
        return Some(VK_F1 + n - 1);
    }

    None
}

fn key_name(code: u16) -> String {
    if let Some((name, _)) = NAMED_KEYS.iter().find(|(_, value)| *value == code) {
        return capitalize(name);
    }

    if (VK_F1..VK_F1 + 24).contains(&code) {
        return format!("F{}", code - VK_F1 + 1);
    }

    if let Ok(byte) = u8::try_from(code)
        && byte.is_ascii_alphanumeric()
    {
        return (byte as char).to_string();
    }

    format!("VK({code:#04X})")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn parses_the_default_palette_hotkey() {
        let parsed: Hotkey = "Ctrl+Space".parse().expect("should parse");
        assert_eq!(parsed, Hotkey::default_palette());
    }

    #[test]
    fn parsing_ignores_case_and_spacing() {
        let parsed: Hotkey = " ctrl + SHIFT + p ".parse().expect("should parse");

        assert!(parsed.modifiers.ctrl);
        assert!(parsed.modifiers.shift);
        assert!(!parsed.modifiers.alt);
        assert_eq!(parsed.key, u16::from(b'P'));
    }

    #[test]
    fn accepts_control_as_a_spelling_of_ctrl() {
        let long: Hotkey = "Control+K".parse().expect("should parse");
        let short: Hotkey = "Ctrl+K".parse().expect("should parse");

        assert_eq!(long, short);
    }

    #[test]
    fn round_trips_through_text() {
        for text in [
            "Ctrl+Space",
            "Ctrl+Shift+P",
            "Win+F12",
            "Ctrl+Alt+Delete",
            "F1",
        ] {
            let parsed: Hotkey = text.parse().expect("should parse");
            assert_eq!(parsed.to_string(), text, "{text} did not round trip");
        }
    }

    #[test]
    fn function_keys_map_to_their_codes() {
        let f12: Hotkey = "F12".parse().expect("should parse");
        assert_eq!(f12.key, VK_F1 + 11);
    }

    #[test]
    fn rejects_modifiers_without_a_key() {
        assert_eq!(
            "Ctrl+Shift".parse::<Hotkey>(),
            Err(HotkeyParseError::ModifiersOnly)
        );
    }

    #[test]
    fn rejects_an_empty_hotkey() {
        assert_eq!("".parse::<Hotkey>(), Err(HotkeyParseError::Empty));
        assert_eq!("  +  ".parse::<Hotkey>(), Err(HotkeyParseError::Empty));
    }

    #[test]
    fn rejects_two_non_modifier_keys() {
        assert!(matches!(
            "Ctrl+A+B".parse::<Hotkey>(),
            Err(HotkeyParseError::MultipleKeys { .. })
        ));
    }

    #[test]
    fn rejects_an_unknown_key_name() {
        assert_eq!(
            "Ctrl+Frobnicate".parse::<Hotkey>(),
            Err(HotkeyParseError::UnknownKey("Frobnicate".to_owned()))
        );
        assert!(matches!(
            "F99".parse::<Hotkey>(),
            Err(HotkeyParseError::UnknownKey(_))
        ));
    }

    #[test]
    fn survives_a_json_round_trip() {
        let hotkey = Hotkey::default_palette();
        let text = serde_json::to_string(&hotkey).expect("should serialize");
        let decoded: Hotkey = serde_json::from_str(&text).expect("should deserialize");

        assert_eq!(decoded, hotkey);
    }
}
