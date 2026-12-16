//! The keyboard: X11 keysyms as the viewer reports them, turned into Android
//! key events and text.
//!
//! Characters go as `INJECT_TEXT`, so that the device types what the local
//! keyboard layout produced. Keys that have no character (arrows, Enter,
//! function keys) and characters typed with Ctrl or Alt (shortcuts) go as key
//! events with the modifiers in the meta state. A few Alt combinations are
//! shortcuts of their own, see [`SHORTCUTS`].

use std::collections::HashMap;

use super::control::{Control, DOWN, UP};

// X11 keysyms.
const SHIFT_L: u32 = 0xffe1;
const SHIFT_R: u32 = 0xffe2;
const CONTROL_L: u32 = 0xffe3;
const CONTROL_R: u32 = 0xffe4;
const META_L: u32 = 0xffe7;
const META_R: u32 = 0xffe8;
const ALT_L: u32 = 0xffe9;
const ALT_R: u32 = 0xffea;
const SUPER_L: u32 = 0xffeb;
const SUPER_R: u32 = 0xffec;
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const ISO_LEFT_TAB: u32 = 0xfe20;

// Android meta state (`AMETA_*`).
const META_SHIFT: u32 = 0x1 | 0x40;
const META_ALT: u32 = 0x2 | 0x10;
const META_CTRL: u32 = 0x1000 | 0x2000;
const META_SUPER: u32 = 0x10000 | 0x20000;

// Android key codes (`AKEYCODE_*`).
const MENU: u32 = 82;
const POWER: u32 = 26;
const BACK: u32 = 4;
const HOME: u32 = 3;
const APP_SWITCH: u32 = 187;
const VOLUME_UP: u32 = 24;
const VOLUME_DOWN: u32 = 25;

/// What an Alt combination does instead of being typed: (keysym of the
/// letter, what it does). Alt+Shift+N collapses the panels that Alt+N opens.
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Alt+H", "Home"),
    ("Alt+B", "Back"),
    ("Alt+S", "App switch"),
    ("Alt+P", "Power"),
    ("Alt+M", "Menu"),
    ("Alt+Up", "Volume up"),
    ("Alt+Down", "Volume down"),
    ("Alt+N", "Open the notifications (Alt+Shift+N closes them)"),
    ("Alt+R", "Rotate the device"),
];

/// The Android key code of a key that is not a character, or of a letter or
/// digit.
pub fn keycode(keysym: u32) -> Option<u32> {
    Some(match keysym {
        0x61..=0x7a => 29 + (keysym - 0x61),
        0x41..=0x5a => 29 + (keysym - 0x41),
        0x30..=0x39 => 7 + (keysym - 0x30),
        0xff0d | 0xff8d => 66, // Return, KP_Enter
        0xff09 | ISO_LEFT_TAB => 61,
        0xff08 => 67,                               // BackSpace: DEL
        0xffff => 112,                              // Delete: FORWARD_DEL
        0xff1b => 111,                              // Escape
        0xff52 => 19,                               // Up
        0xff54 => 20,                               // Down
        0xff51 => 21,                               // Left
        0xff53 => 22,                               // Right
        0xff50 => 122,                              // Home: MOVE_HOME
        0xff57 => 123,                              // End: MOVE_END
        0xff55 => 92,                               // Page_Up
        0xff56 => 93,                               // Page_Down
        0xff63 => 124,                              // Insert
        0xff67 => MENU,                             // Menu
        0xffbe..=0xffc9 => 131 + (keysym - 0xffbe), // F1 to F12
        0x20 => 62,                                 // space, when typed with Ctrl or Alt
        _ => return None,
    })
}

/// The character a keysym types.
pub fn character(keysym: u32) -> Option<char> {
    match keysym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
        0x0100_0100..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
        _ => None,
    }
}

fn modifier(keysym: u32) -> Option<u32> {
    match keysym {
        SHIFT_L | SHIFT_R => Some(META_SHIFT),
        CONTROL_L | CONTROL_R => Some(META_CTRL),
        ALT_L | ALT_R | ISO_LEVEL3_SHIFT => Some(META_ALT),
        META_L | META_R | SUPER_L | SUPER_R => Some(META_SUPER),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
enum Held {
    /// A key event is down and has to be released with the same code.
    Code(u32),
    /// The press was handled and its release means nothing.
    Done,
}

/// Remembers which modifiers and keys are down.
#[derive(Debug, Default)]
pub struct KeyMapper {
    /// Modifier bits held, counted per keysym so that two Shift keys work.
    modifiers: HashMap<u32, u32>,
    held: HashMap<u32, Held>,
}

impl KeyMapper {
    fn meta(&self) -> u32 {
        self.modifiers.values().fold(0, |all, bits| all | bits)
    }

    /// The messages for a key going down (`down`) or up.
    pub fn map(&mut self, keysym: u32, down: bool) -> Vec<Control> {
        if let Some(bits) = modifier(keysym) {
            if down {
                self.modifiers.insert(keysym, bits);
            } else {
                self.modifiers.remove(&keysym);
            }
            return Vec::new();
        }
        let meta = self.meta();
        if !down {
            return match self.held.remove(&keysym) {
                Some(Held::Code(keycode)) => vec![Control::Keycode {
                    action: UP,
                    keycode,
                    repeat: 0,
                    meta,
                }],
                _ => Vec::new(),
            };
        }
        let repeat = u32::from(self.held.contains_key(&keysym));
        if meta & META_ALT != 0 && meta & META_CTRL == 0 {
            let shift = meta & META_SHIFT != 0;
            if let Some(out) = self.shortcut(keysym, shift) {
                return out;
            }
        }
        let typed = meta & (META_CTRL | META_ALT | META_SUPER) == 0;
        if let Some(c) = character(keysym).filter(|_| typed) {
            self.held.insert(keysym, Held::Done);
            return vec![Control::Text(c.to_string())];
        }
        match keycode(keysym) {
            Some(keycode) => {
                self.held.insert(keysym, Held::Code(keycode));
                vec![Control::Keycode {
                    action: DOWN,
                    keycode,
                    repeat,
                    meta,
                }]
            }
            None => Vec::new(),
        }
    }

    fn shortcut(&mut self, keysym: u32, shift: bool) -> Option<Vec<Control>> {
        let letter = u8::try_from(keysym).ok().map(|b| b.to_ascii_lowercase());
        let code = match (keysym, letter) {
            (0xff52, _) => Some(VOLUME_UP),
            (0xff54, _) => Some(VOLUME_DOWN),
            (_, Some(b'h')) => Some(HOME),
            (_, Some(b'b')) => Some(BACK),
            (_, Some(b's')) => Some(APP_SWITCH),
            (_, Some(b'p')) => Some(POWER),
            (_, Some(b'm')) => Some(MENU),
            _ => None,
        };
        if let Some(keycode) = code {
            self.held.insert(keysym, Held::Code(keycode));
            return Some(vec![Control::Keycode {
                action: DOWN,
                keycode,
                repeat: 0,
                meta: 0,
            }]);
        }
        let control = match letter {
            Some(b'n') if shift => Control::CollapsePanels,
            Some(b'n') => Control::ExpandNotifications,
            Some(b'r') => Control::Rotate,
            _ => return None,
        };
        self.held.insert(keysym, Held::Done);
        Some(vec![control])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(m: &mut KeyMapper, keysym: u32) -> Vec<Control> {
        let mut out = m.map(keysym, true);
        out.extend(m.map(keysym, false));
        out
    }

    #[test]
    fn characters_are_typed_as_text() {
        let mut m = KeyMapper::default();
        assert_eq!(press(&mut m, 'a' as u32), vec![Control::Text("a".into())]);
        // Shift is part of the character, not a key of its own.
        m.map(SHIFT_L, true);
        assert_eq!(press(&mut m, 'A' as u32), vec![Control::Text("A".into())]);
        m.map(SHIFT_L, false);
        // Latin-1 and Unicode keysyms.
        assert_eq!(press(&mut m, 0xe4), vec![Control::Text("ä".into())]);
        assert_eq!(press(&mut m, 0x0100_20ac), vec![Control::Text("€".into())]);
    }

    #[test]
    fn named_keys_are_key_events_with_a_release() {
        let mut m = KeyMapper::default();
        let out = press(&mut m, 0xff0d);
        assert_eq!(
            out,
            vec![
                Control::Keycode {
                    action: DOWN,
                    keycode: 66,
                    repeat: 0,
                    meta: 0
                },
                Control::Keycode {
                    action: UP,
                    keycode: 66,
                    repeat: 0,
                    meta: 0
                },
            ]
        );
        assert!(matches!(
            press(&mut m, 0xff51)[0],
            Control::Keycode { keycode: 21, .. }
        ));
        assert!(matches!(
            press(&mut m, 0xffbe)[0],
            Control::Keycode { keycode: 131, .. }
        ));
        assert!(matches!(
            press(&mut m, 0xffc9)[0],
            Control::Keycode { keycode: 142, .. }
        ));
        // An unknown key does nothing, and neither does its release.
        assert!(press(&mut m, 0xfd01).is_empty());
    }

    #[test]
    fn ctrl_turns_a_character_into_a_key_event_with_meta() {
        let mut m = KeyMapper::default();
        m.map(CONTROL_L, true);
        let out = press(&mut m, 'c' as u32);
        assert_eq!(
            out[0],
            Control::Keycode {
                action: DOWN,
                keycode: 31,
                repeat: 0,
                meta: META_CTRL
            }
        );
        assert!(matches!(
            out[1],
            Control::Keycode {
                action: UP,
                keycode: 31,
                ..
            }
        ));
        m.map(CONTROL_L, false);
        assert_eq!(press(&mut m, 'c' as u32), vec![Control::Text("c".into())]);
    }

    #[test]
    fn alt_shortcuts_reach_the_device_buttons() {
        let mut m = KeyMapper::default();
        m.map(ALT_L, true);
        assert!(matches!(
            press(&mut m, 'h' as u32)[0],
            Control::Keycode {
                keycode: HOME,
                meta: 0,
                ..
            }
        ));
        assert!(matches!(
            press(&mut m, 'b' as u32)[0],
            Control::Keycode { keycode: BACK, .. }
        ));
        assert!(matches!(
            press(&mut m, 's' as u32)[0],
            Control::Keycode {
                keycode: APP_SWITCH,
                ..
            }
        ));
        assert!(matches!(
            press(&mut m, 'p' as u32)[0],
            Control::Keycode { keycode: POWER, .. }
        ));
        assert!(matches!(
            press(&mut m, 0xff52)[0],
            Control::Keycode {
                keycode: VOLUME_UP,
                ..
            }
        ));
        assert!(matches!(
            press(&mut m, 0xff54)[0],
            Control::Keycode {
                keycode: VOLUME_DOWN,
                ..
            }
        ));
        assert_eq!(
            press(&mut m, 'n' as u32),
            vec![Control::ExpandNotifications]
        );
        assert_eq!(press(&mut m, 'r' as u32), vec![Control::Rotate]);
        m.map(SHIFT_L, true);
        assert_eq!(press(&mut m, 'N' as u32), vec![Control::CollapsePanels]);
    }

    #[test]
    fn a_held_key_repeats_and_two_shift_keys_count_once_each() {
        let mut m = KeyMapper::default();
        m.map(0xff51, true);
        let again = m.map(0xff51, true);
        assert!(matches!(again[0], Control::Keycode { repeat: 1, .. }));
        m.map(SHIFT_L, true);
        m.map(SHIFT_R, true);
        m.map(SHIFT_L, false);
        assert_eq!(m.meta(), META_SHIFT);
        m.map(SHIFT_R, false);
        assert_eq!(m.meta(), 0);
    }

    #[test]
    fn letters_and_digits_have_their_android_codes() {
        assert_eq!(keycode('a' as u32), Some(29));
        assert_eq!(keycode('Z' as u32), Some(54));
        assert_eq!(keycode('0' as u32), Some(7));
        assert_eq!(keycode('9' as u32), Some(16));
    }
}
