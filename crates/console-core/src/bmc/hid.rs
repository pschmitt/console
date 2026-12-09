//! Keys as USB HID usages (keyboard page 0x07), which is how the ATEN iKVM
//! takes them. The viewer's keys are first named the way the PiKVM backend
//! names them (after `KeyboardEvent.code`), so both agree on which physical
//! key is which.

use crate::vnc::Key;

/// The HID usage of the key, if it has one.
pub(super) fn usage(key: &Key) -> Option<u8> {
    code_usage(crate::pikvm::key_code(key)?)
}

fn code_usage(code: &str) -> Option<u8> {
    if let Some(letter) = code.strip_prefix("Key")
        && let [c] = letter.as_bytes()
        && c.is_ascii_uppercase()
    {
        return Some(0x04 + (c - b'A'));
    }
    if let Some(digit) = code.strip_prefix("Digit")
        && let [c] = digit.as_bytes()
        && c.is_ascii_digit()
    {
        // 1 to 9 are 0x1E to 0x26, 0 is 0x27.
        return Some(if *c == b'0' { 0x27 } else { 0x1E + (c - b'1') });
    }
    if let Some(n) = code.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()) {
        return match n {
            1..=12 => Some(0x3A + n - 1),
            13..=24 => Some(0x68 + n - 13),
            _ => None,
        };
    }
    if let Some(digit) = code.strip_prefix("Numpad")
        && let [c] = digit.as_bytes()
        && c.is_ascii_digit()
    {
        return Some(if *c == b'0' { 0x62 } else { 0x59 + (c - b'1') });
    }
    Some(match code {
        "Enter" => 0x28,
        "Escape" => 0x29,
        "Backspace" => 0x2A,
        "Tab" => 0x2B,
        "Space" => 0x2C,
        "Minus" => 0x2D,
        "Equal" => 0x2E,
        "BracketLeft" => 0x2F,
        "BracketRight" => 0x30,
        "Backslash" => 0x31,
        "Semicolon" => 0x33,
        "Quote" => 0x34,
        "Backquote" => 0x35,
        "Comma" => 0x36,
        "Period" => 0x37,
        "Slash" => 0x38,
        "CapsLock" => 0x39,
        "PrintScreen" => 0x46,
        "ScrollLock" => 0x47,
        "Pause" => 0x48,
        "Insert" => 0x49,
        "Home" => 0x4A,
        "PageUp" => 0x4B,
        "Delete" => 0x4C,
        "End" => 0x4D,
        "PageDown" => 0x4E,
        "ArrowRight" => 0x4F,
        "ArrowLeft" => 0x50,
        "ArrowDown" => 0x51,
        "ArrowUp" => 0x52,
        "NumLock" => 0x53,
        "NumpadDivide" => 0x54,
        "NumpadMultiply" => 0x55,
        "NumpadSubtract" => 0x56,
        "NumpadAdd" => 0x57,
        "NumpadEnter" => 0x58,
        "NumpadDecimal" => 0x63,
        "IntlBackslash" => 0x64,
        "ContextMenu" => 0x65,
        "Power" => 0x66,
        "NumpadEqual" => 0x67,
        "IntlRo" => 0x87,
        "IntlYen" => 0x89,
        "ControlLeft" => 0xE0,
        "ShiftLeft" => 0xE1,
        "AltLeft" => 0xE2,
        "MetaLeft" => 0xE3,
        "ControlRight" => 0xE4,
        "ShiftRight" => 0xE5,
        "AltRight" => 0xE6,
        "MetaRight" => 0xE7,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(keysym: u32, scancode: Option<u16>) -> Key {
        Key {
            keysym,
            down: true,
            scancode,
        }
    }

    #[test]
    fn keys_map_to_hid_usages() {
        assert_eq!(code_usage("KeyA"), Some(0x04));
        assert_eq!(code_usage("KeyZ"), Some(0x1D));
        assert_eq!(code_usage("Digit1"), Some(0x1E));
        assert_eq!(code_usage("Digit0"), Some(0x27));
        assert_eq!(code_usage("F1"), Some(0x3A));
        assert_eq!(code_usage("F12"), Some(0x45));
        assert_eq!(code_usage("Numpad0"), Some(0x62));
        assert_eq!(code_usage("Numpad9"), Some(0x61));
        assert_eq!(code_usage("Keyboard"), None);
        // By scancode: XT 0x1c is Enter, 0x1d left Control.
        assert_eq!(usage(&key(0, Some(0x1c))), Some(0x28));
        assert_eq!(usage(&key(0, Some(0x1d))), Some(0xE0));
        // Without a scancode, by keysym: Escape and F2.
        assert_eq!(usage(&key(0xff1b, None)), Some(0x29));
        assert_eq!(usage(&key(0xffbf, None)), Some(0x3B));
    }
}
