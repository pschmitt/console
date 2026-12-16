//! scrcpy's control channel: the messages sent to the device, the ones it
//! sends back, and the mapping of pointer events to touches.
//!
//! The layouts are those of scrcpy 2.x and 3.x (`ControlMessage` in the
//! server). Integers are big-endian.

use anyhow::{Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::vnc::Pointer;

/// The pointer id scrcpy gives a finger that stands for the mouse
/// (`POINTER_ID_GENERIC_FINGER`, -2): the server injects it as touch input.
pub const FINGER: u64 = u64::MAX - 1;
/// Longest text one `INJECT_TEXT` carries.
pub const TEXT_MAX: usize = 300;
/// Longest clipboard text scrcpy accepts.
pub const CLIPBOARD_MAX: usize = (1 << 18) - 14;
/// The server refuses anything larger from the device.
const DEVICE_MESSAGE_MAX: usize = 1 << 20;

/// `AKEY_EVENT_ACTION_*`, `AMOTION_EVENT_ACTION_*`.
pub const DOWN: u8 = 0;
pub const UP: u8 = 1;
pub const MOVE: u8 = 2;

/// `AKEYCODE_*` values used outside the key table.
pub const KEYCODE_HOME: u32 = 3;

/// Something to tell the device.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    Keycode {
        action: u8,
        keycode: u32,
        repeat: u32,
        meta: u32,
    },
    Text(String),
    Touch {
        action: u8,
        x: u16,
        y: u16,
        screen: (u16, u16),
    },
    Scroll {
        x: u16,
        y: u16,
        screen: (u16, u16),
        /// Positive scrolls up, in -1.0 to 1.0.
        vertical: f32,
    },
    BackOrScreenOn {
        action: u8,
    },
    ExpandNotifications,
    CollapsePanels,
    Clipboard {
        text: String,
        paste: bool,
    },
    Rotate,
    /// Restart the video encoder: a fresh configuration and key frame.
    ResetVideo,
}

/// The longest prefix of TEXT that fits in MAX bytes, cut between characters.
fn prefix(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl Control {
    /// The bytes to write to the control socket. Text is cut to what scrcpy
    /// accepts; [`Control::split`] cuts it into several messages instead.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Control::Keycode {
                action,
                keycode,
                repeat,
                meta,
            } => {
                out.push(0);
                out.push(*action);
                out.extend_from_slice(&keycode.to_be_bytes());
                out.extend_from_slice(&repeat.to_be_bytes());
                out.extend_from_slice(&meta.to_be_bytes());
            }
            Control::Text(text) => {
                let text = prefix(text, TEXT_MAX);
                out.push(1);
                out.extend_from_slice(&(text.len() as u32).to_be_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            Control::Touch {
                action,
                x,
                y,
                screen,
            } => {
                out.push(2);
                out.push(*action);
                out.extend_from_slice(&FINGER.to_be_bytes());
                out.extend_from_slice(&u32::from(*x).to_be_bytes());
                out.extend_from_slice(&u32::from(*y).to_be_bytes());
                out.extend_from_slice(&screen.0.to_be_bytes());
                out.extend_from_slice(&screen.1.to_be_bytes());
                let pressure: u16 = if *action == UP { 0 } else { 0xffff };
                out.extend_from_slice(&pressure.to_be_bytes());
                out.extend_from_slice(&0u32.to_be_bytes()); // action button
                out.extend_from_slice(&0u32.to_be_bytes()); // buttons
            }
            Control::Scroll {
                x,
                y,
                screen,
                vertical,
            } => {
                out.push(3);
                out.extend_from_slice(&u32::from(*x).to_be_bytes());
                out.extend_from_slice(&u32::from(*y).to_be_bytes());
                out.extend_from_slice(&screen.0.to_be_bytes());
                out.extend_from_slice(&screen.1.to_be_bytes());
                out.extend_from_slice(&0i16.to_be_bytes());
                // Fixed point: 1.0 is 0x7fff.
                let v = (vertical.clamp(-1.0, 1.0) * 32767.0) as i16;
                out.extend_from_slice(&v.to_be_bytes());
                out.extend_from_slice(&0u32.to_be_bytes()); // buttons
            }
            Control::BackOrScreenOn { action } => {
                out.push(4);
                out.push(*action);
            }
            Control::ExpandNotifications => out.push(5),
            Control::CollapsePanels => out.push(7),
            Control::Clipboard { text, paste } => {
                let text = prefix(text, CLIPBOARD_MAX);
                out.push(9);
                out.extend_from_slice(&0u64.to_be_bytes()); // sequence: no ack wanted
                out.push(u8::from(*paste));
                out.extend_from_slice(&(text.len() as u32).to_be_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            Control::Rotate => out.push(11),
            Control::ResetVideo => out.push(17),
        }
        out
    }

    /// This message as the messages scrcpy accepts: text longer than one
    /// `INJECT_TEXT` becomes several.
    pub fn split(self) -> Vec<Control> {
        match self {
            Control::Text(text) if text.len() > TEXT_MAX => {
                let mut rest = text.as_str();
                let mut out = Vec::new();
                while !rest.is_empty() {
                    let part = prefix(rest, TEXT_MAX);
                    out.push(Control::Text(part.to_string()));
                    rest = &rest[part.len()..];
                }
                out
            }
            other => vec![other],
        }
    }
}

/// A message from the device.
#[derive(Debug, PartialEq)]
pub enum DeviceMessage {
    /// The device clipboard changed.
    Clipboard(String),
    /// Acknowledgements and UHID output: nothing to do.
    Ignored,
}

/// Read one message the device sent on the control socket.
pub async fn read_device_message<R: AsyncRead + Unpin>(r: &mut R) -> Result<DeviceMessage> {
    match r.read_u8().await? {
        0 => {
            let length = r.read_u32().await? as usize;
            if length > DEVICE_MESSAGE_MAX {
                bail!("the device sent a clipboard of {length} bytes");
            }
            let mut text = vec![0u8; length];
            r.read_exact(&mut text).await?;
            Ok(DeviceMessage::Clipboard(
                String::from_utf8_lossy(&text).into_owned(),
            ))
        }
        1 => {
            r.read_u64().await?;
            Ok(DeviceMessage::Ignored)
        }
        2 => {
            r.read_u16().await?;
            let size = usize::from(r.read_u16().await?);
            let mut skipped = vec![0u8; size];
            r.read_exact(&mut skipped).await?;
            Ok(DeviceMessage::Ignored)
        }
        other => bail!("unknown device message type {other}"),
    }
}

/// Turns the viewer's pointer (RFB button bits) into touches.
///
/// The left button is a finger: it goes down where it was pressed and moves
/// with the pointer. The right button is Back (or wakes the screen), the
/// middle one Home, as in scrcpy. A wheel click, which the viewer sends as a
/// press, scrolls.
#[derive(Debug, Default)]
pub struct PointerMapper {
    buttons: u8,
    at: (u16, u16),
}

const LEFT: u8 = 1;
const MIDDLE: u8 = 2;
const RIGHT: u8 = 4;
const WHEEL_UP: u8 = 8;
const WHEEL_DOWN: u8 = 16;

impl PointerMapper {
    /// The messages for P on a screen of SCREEN pixels.
    pub fn map(&mut self, p: Pointer, screen: (u16, u16)) -> Vec<Control> {
        let (w, h) = screen;
        if w == 0 || h == 0 {
            return Vec::new();
        }
        let before = self.buttons;
        let moved = self.at != (p.x, p.y);
        self.buttons = p.buttons;
        self.at = (p.x, p.y);
        let (x, y) = (p.x.min(w - 1), p.y.min(h - 1));
        let rose = p.buttons & !before;
        let fell = before & !p.buttons;
        let mut out = Vec::new();
        if rose & LEFT != 0 {
            out.push(Control::Touch {
                action: DOWN,
                x,
                y,
                screen,
            });
        } else if p.buttons & LEFT != 0 && before & LEFT != 0 && moved {
            out.push(Control::Touch {
                action: MOVE,
                x,
                y,
                screen,
            });
        }
        if fell & LEFT != 0 {
            out.push(Control::Touch {
                action: UP,
                x,
                y,
                screen,
            });
        }
        for (bit, action) in [(rose, DOWN), (fell, UP)] {
            if bit & RIGHT != 0 {
                out.push(Control::BackOrScreenOn { action });
            }
            if bit & MIDDLE != 0 {
                out.push(Control::Keycode {
                    action,
                    keycode: KEYCODE_HOME,
                    repeat: 0,
                    meta: 0,
                });
            }
        }
        for (bit, vertical) in [(WHEEL_UP, 1.0), (WHEEL_DOWN, -1.0)] {
            if rose & bit != 0 {
                out.push(Control::Scroll {
                    x,
                    y,
                    screen,
                    vertical,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: u16, y: u16, buttons: u8) -> Pointer {
        Pointer { x, y, buttons }
    }

    #[test]
    fn a_touch_is_thirty_two_bytes_with_the_screen_size() {
        let bytes = Control::Touch {
            action: DOWN,
            x: 100,
            y: 200,
            screen: (1080, 2400),
        }
        .encode();
        assert_eq!(bytes.len(), 32);
        assert_eq!(bytes[0], 2);
        assert_eq!(bytes[1], DOWN);
        assert_eq!(&bytes[2..10], &FINGER.to_be_bytes());
        assert_eq!(&bytes[10..14], &100u32.to_be_bytes());
        assert_eq!(&bytes[14..18], &200u32.to_be_bytes());
        assert_eq!(&bytes[18..20], &1080u16.to_be_bytes());
        assert_eq!(&bytes[20..22], &2400u16.to_be_bytes());
        assert_eq!(&bytes[22..24], &0xffffu16.to_be_bytes());
        let up = Control::Touch {
            action: UP,
            x: 1,
            y: 1,
            screen: (2, 2),
        }
        .encode();
        assert_eq!(&up[22..24], &[0, 0]);
    }

    #[test]
    fn keycodes_text_and_scrolls_have_scrcpys_layout() {
        let key = Control::Keycode {
            action: UP,
            keycode: 66,
            repeat: 0,
            meta: 0x1000,
        }
        .encode();
        assert_eq!(key, [0, 1, 0, 0, 0, 66, 0, 0, 0, 0, 0, 0, 0x10, 0]);
        let text = Control::Text("hé".into()).encode();
        assert_eq!(text, [1, 0, 0, 0, 3, b'h', 0xc3, 0xa9]);
        let scroll = Control::Scroll {
            x: 5,
            y: 6,
            screen: (10, 20),
            vertical: 1.0,
        }
        .encode();
        assert_eq!(scroll.len(), 21);
        assert_eq!(scroll[0], 3);
        assert_eq!(&scroll[13..15], &[0, 0]);
        assert_eq!(&scroll[15..17], &[0x7f, 0xff]);
        assert_eq!(Control::Rotate.encode(), [11]);
        assert_eq!(Control::BackOrScreenOn { action: DOWN }.encode(), [4, 0]);
    }

    #[test]
    fn a_clipboard_message_says_whether_to_paste() {
        let bytes = Control::Clipboard {
            text: "ab".into(),
            paste: true,
        }
        .encode();
        assert_eq!(
            bytes,
            [9, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, b'a', b'b']
        );
    }

    #[test]
    fn long_text_is_split_between_characters() {
        let text = "é".repeat(400);
        let parts = Control::Text(text.clone()).split();
        assert!(parts.len() > 1);
        let mut joined = String::new();
        for part in &parts {
            let Control::Text(t) = part else { panic!() };
            assert!(t.len() <= TEXT_MAX);
            joined.push_str(t);
        }
        assert_eq!(joined, text);
        // One message is cut, never split mid-character.
        let cut = Control::Text(text).encode();
        assert!(std::str::from_utf8(&cut[5..]).is_ok());
    }

    #[test]
    fn the_left_button_is_a_finger() {
        let mut m = PointerMapper::default();
        let screen = (100, 200);
        assert!(m.map(at(5, 5, 0), screen).is_empty());
        let down = m.map(at(10, 20, 1), screen);
        assert!(matches!(
            down[..],
            [Control::Touch {
                action: DOWN,
                x: 10,
                y: 20,
                ..
            }]
        ));
        let drag = m.map(at(12, 25, 1), screen);
        assert!(matches!(
            drag[..],
            [Control::Touch {
                action: MOVE,
                x: 12,
                y: 25,
                ..
            }]
        ));
        assert!(m.map(at(12, 25, 1), screen).is_empty());
        let up = m.map(at(12, 25, 0), screen);
        assert!(matches!(up[..], [Control::Touch { action: UP, .. }]));
    }

    #[test]
    fn other_buttons_and_the_wheel_become_navigation_and_scrolls() {
        let mut m = PointerMapper::default();
        let screen = (100, 200);
        assert_eq!(
            m.map(at(1, 1, 4), screen),
            vec![Control::BackOrScreenOn { action: DOWN }]
        );
        assert_eq!(
            m.map(at(1, 1, 0), screen),
            vec![Control::BackOrScreenOn { action: UP }]
        );
        let home = m.map(at(1, 1, 2), screen);
        assert!(matches!(
            home[..],
            [Control::Keycode {
                action: DOWN,
                keycode: KEYCODE_HOME,
                ..
            }]
        ));
        m.map(at(1, 1, 0), screen);
        let scroll = m.map(at(3, 4, 8), screen);
        assert!(matches!(scroll[..], [Control::Scroll { vertical, .. }] if vertical > 0.0));
        m.map(at(3, 4, 0), screen);
        let down = m.map(at(3, 4, 16), screen);
        assert!(matches!(down[..], [Control::Scroll { vertical, .. }] if vertical < 0.0));
    }

    #[test]
    fn coordinates_are_scaled_into_the_frame() {
        let mut m = PointerMapper::default();
        let down = m.map(at(5000, 9000, 1), (100, 200));
        assert!(matches!(down[..], [Control::Touch { x: 99, y: 199, .. }]));
        assert!(m.map(at(1, 1, 1), (0, 0)).is_empty());
    }

    #[tokio::test]
    async fn device_messages_are_read_in_order() {
        let mut data: Vec<u8> = vec![1, 0, 0, 0, 0, 0, 0, 0, 7];
        data.extend_from_slice(&[0, 0, 0, 0, 2, b'o', b'k']);
        data.extend_from_slice(&[2, 0, 1, 0, 1, 9]);
        data.push(77);
        let mut r = &data[..];
        assert_eq!(
            read_device_message(&mut r).await.unwrap(),
            DeviceMessage::Ignored
        );
        assert_eq!(
            read_device_message(&mut r).await.unwrap(),
            DeviceMessage::Clipboard("ok".into())
        );
        assert_eq!(
            read_device_message(&mut r).await.unwrap(),
            DeviceMessage::Ignored
        );
        assert!(read_device_message(&mut r).await.is_err());
    }
}
