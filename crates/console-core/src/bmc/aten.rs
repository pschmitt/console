//! ATEN's RFB dialect, as Supermicro's iKVM speaks it over its WebSocket.
//!
//! What differs from RFB (the details are from smkvm's protocol notes, MIT,
//! and from watching the BMC's own HTML5 client):
//!
//! * The version is `RFB 055.008`, echoed back as is.
//! * Security type 16: the server sends 24 bytes to skip, the client two
//!   24-byte fields. The HTML5 client puts its session token in the first
//!   and leaves the second empty. The BMC wants `ClientInit` within about
//!   100 ms of the result, so it goes out together with the credentials.
//! * `ServerInit` has a 12-byte trailer; its size and pixel format are
//!   placeholders.
//! * Every rectangle header carries two more `u32`s: a mode and the length
//!   of its data. Encoding `0x57` is AST2100 video ([`super::ast2100`]).
//!   A rectangle larger than 1920x1280, or one without data, means the
//!   host's screen is off; the BMC is then asked again once a second.
//! * Key events are 18 bytes and carry a USB HID usage; pointer events are
//!   18 bytes too. A keep-alive goes out every three seconds.
//!
//! The server's other messages are skipped; for the ones whose length is not
//! known, the rest of what arrived is dropped, as the HTML5 client does.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use zeroize::Zeroizing;

use super::Error;
use super::ast2100::Decoder;

/// How long the handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound for one rectangle's data.
const MAX_RECT: usize = 16 * 1024 * 1024;
/// Frames in a row that may fail to decode before the session gives up.
const MAX_BAD_FRAMES: u32 = 10;
/// The largest picture the HTML5 client accepts; anything larger is the
/// BMC's way of saying the screen is off.
const MAX_WIDTH: u16 = 1920;
const MAX_HEIGHT: u16 = 1280;
const AST2100: u32 = 0x57;

// ------------------------------------------------------------ client side

/// The credentials: the token in the first field, the second left empty.
fn credentials(token: &str) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(vec![0u8; 48]);
    let bytes = token.as_bytes();
    let n = bytes.len().min(24);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

pub(super) fn update_request(incremental: bool, width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![3, u8::from(incremental), 0, 0, 0, 0];
    out.extend_from_slice(&width.max(1).to_be_bytes());
    out.extend_from_slice(&height.max(1).to_be_bytes());
    out
}

pub(super) fn key_event(usage: u8, down: bool) -> Vec<u8> {
    let mut out = vec![4, 0, u8::from(down), 0, 0];
    out.extend_from_slice(&u32::from(usage).to_be_bytes());
    out.extend_from_slice(&[0; 9]);
    out
}

pub(super) fn pointer_event(x: u16, y: u16, buttons: u8) -> Vec<u8> {
    let mut out = vec![5, 0, buttons];
    out.extend_from_slice(&x.to_be_bytes());
    out.extend_from_slice(&y.to_be_bytes());
    out.extend_from_slice(&[0; 11]);
    out
}

const KEEPALIVE: [u8; 9] = [0x15, 0, 0, 0, 1, 0, 0, 0, 0];

// ------------------------------------------------------------ server side

/// One rectangle of a framebuffer update.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Rect {
    pub width: u16,
    pub height: u16,
    pub encoding: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ServerMessage {
    Update(Vec<Rect>),
    Bell,
    /// Asks for a keep-alive.
    Ping,
    /// A session notice (another user took over, say): two codes and text.
    Notice(u32, u32, String),
    /// Something of no interest here.
    Other,
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The message at the start of BUF and how many bytes it took, or `None`
/// until it has all arrived.
pub(super) fn parse(buf: &[u8]) -> Result<Option<(ServerMessage, usize)>, Error> {
    let Some(&kind) = buf.first() else {
        return Ok(None);
    };
    let need = |n: usize| buf.len() >= n;
    Ok(match kind {
        0x00 => {
            if !need(4) {
                return Ok(None);
            }
            let rects = usize::from(be16(buf, 2));
            let mut at = 4;
            let mut out = Vec::with_capacity(rects);
            for _ in 0..rects {
                if !need(at + 20) {
                    return Ok(None);
                }
                let h = &buf[at..at + 20];
                let len = be32(h, 16) as usize;
                if len > MAX_RECT {
                    return Err(Error::Protocol(format!("a video rectangle of {len} bytes")));
                }
                if !need(at + 20 + len) {
                    return Ok(None);
                }
                out.push(Rect {
                    width: be16(h, 4),
                    height: be16(h, 6),
                    encoding: be32(h, 8),
                    data: buf[at + 20..at + 20 + len].to_vec(),
                });
                at += 20 + len;
            }
            Some((ServerMessage::Update(out), at))
        }
        0x02 => Some((ServerMessage::Bell, 1)),
        // The pointer's position, and its shape when the flag is set.
        0x04 => {
            if !need(21) {
                return Ok(None);
            }
            let mut len = 21;
            if be32(buf, 17) == 1 {
                let (w, h) = (be32(buf, 9) as usize, be32(buf, 13) as usize);
                let shape = w
                    .checked_mul(h)
                    .and_then(|n| n.checked_mul(2))
                    .filter(|n| *n <= MAX_RECT)
                    .ok_or_else(|| Error::Protocol("an oversized pointer shape".into()))?;
                len += 4 + shape;
            }
            if !need(len) {
                return Ok(None);
            }
            Some((ServerMessage::Other, len))
        }
        0x16 => {
            if !need(2) {
                return Ok(None);
            }
            Some((ServerMessage::Ping, 2))
        }
        // The mouse mode.
        0x37 => {
            if !need(4) {
                return Ok(None);
            }
            Some((ServerMessage::Other, 4))
        }
        0x39 => {
            if !need(265) {
                return Ok(None);
            }
            let text = &buf[9..265];
            let end = text.iter().position(|b| *b == 0).unwrap_or(text.len());
            let text = String::from_utf8_lossy(&text[..end]).trim().to_string();
            Some((ServerMessage::Notice(be32(buf, 1), be32(buf, 5), text), 265))
        }
        // Anything else: drop what is there, as the HTML5 client does.
        _ => Some((ServerMessage::Other, buf.len())),
    })
}

// --------------------------------------------------------------- the wire

/// A byte stream over the WebSocket.
pub(super) struct Wire<S> {
    ws: WebSocketStream<S>,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Wire<S> {
    pub(super) fn new(ws: WebSocketStream<S>) -> Self {
        Self {
            ws,
            buf: Vec::new(),
        }
    }

    async fn take(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        while self.buf.len() < n {
            match self.ws.next().await {
                Some(Ok(Message::Binary(b))) => self.buf.extend_from_slice(&b),
                Some(Ok(Message::Close(_)) | Err(_)) | None => {
                    return Err(Error::Connect("the BMC closed the KVM connection"));
                }
                Some(Ok(_)) => {}
            }
        }
        Ok(self.buf.drain(..n).collect())
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.ws
            .send(Message::Binary(bytes.to_vec().into()))
            .await
            .map_err(|_| Error::Connect("the KVM connection was lost"))
    }
}

/// What `ServerInit` said.
#[derive(Debug)]
pub(super) struct Init {
    pub name: String,
}

/// From the version to `ServerInit`, then the first update request.
pub(super) async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<S>,
    token: &str,
) -> Result<Init, Error> {
    let run = async {
        let version = wire.take(12).await?;
        if !version.starts_with(b"RFB ") {
            return Err(Error::Protocol("the KVM did not greet with RFB".into()));
        }
        wire.send(&version).await?;
        let n = usize::from(wire.take(1).await?[0]);
        if n == 0 {
            let len = be32(&wire.take(4).await?, 0) as usize;
            let reason = wire.take(len.min(1024)).await?;
            return Err(Error::Refused(
                String::from_utf8_lossy(&reason).trim().to_string(),
            ));
        }
        let types = wire.take(n).await?;
        if !types.contains(&16) {
            return Err(Error::Protocol(format!(
                "the KVM offers no ATEN login (security types {types:?})"
            )));
        }
        wire.send(&[16]).await?;
        wire.take(24).await?;
        let mut hello = credentials(token);
        hello.push(1); // ClientInit: shared
        wire.send(&hello).await?;
        match be32(&wire.take(4).await?, 0) {
            0 => {}
            _ => return Err(Error::Auth),
        }
        let init = wire.take(24).await?;
        let len = be32(&init, 20) as usize;
        if len > 4096 {
            return Err(Error::Protocol("an oversized desktop name".into()));
        }
        let name = String::from_utf8_lossy(&wire.take(len).await?)
            .trim()
            .to_string();
        wire.take(12).await?;
        let (width, height) = (be16(&init, 0), be16(&init, 2));
        wire.send(&update_request(false, width, height)).await?;
        Ok(Init { name })
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, run)
        .await
        .map_err(|_| Error::Connect("the KVM handshake timed out"))?
}

// ------------------------------------------------------------ the session

/// A picture for the viewer.
#[derive(Debug)]
pub(super) struct Frame {
    pub width: u16,
    pub height: u16,
    pub bgra: Vec<u8>,
}

/// Run the session until the connection ends: decode the video into FRAMES,
/// send INPUT, keep the session alive. The reason it ended goes to ERRORS.
pub(super) async fn run<S: AsyncRead + AsyncWrite + Unpin>(
    wire: Wire<S>,
    mut input: mpsc::UnboundedReceiver<Vec<u8>>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    errors: mpsc::UnboundedSender<String>,
) {
    let Wire { ws, mut buf } = wire;
    let (mut sink, mut stream) = ws.split();
    let mut session = Session::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ticks = 0u32;
    let lost = || "the KVM connection to the BMC was lost".to_string();
    loop {
        let mut out: Vec<Vec<u8>> = Vec::new();
        tokio::select! {
            message = stream.next() => match message {
                Some(Ok(Message::Binary(b))) => {
                    buf.extend_from_slice(&b);
                    if let Err(e) = session.process(&mut buf, &mut out, &frames) {
                        let _ = errors.send(e);
                        return;
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => {
                    let _ = errors.send(lost());
                    return;
                }
                Some(Ok(_)) => {}
            },
            bytes = input.recv() => match bytes {
                Some(bytes) => out.push(bytes),
                None => return,
            },
            _ = tick.tick() => {
                ticks = ticks.wrapping_add(1);
                if ticks.is_multiple_of(3) {
                    out.push(KEEPALIVE.to_vec());
                }
                if session.screen_off {
                    out.push(update_request(false, session.width, session.height));
                }
            }
        }
        for bytes in out {
            if sink.send(Message::Binary(bytes.into())).await.is_err() {
                let _ = errors.send(lost());
                return;
            }
        }
    }
}

#[derive(Default)]
struct Session {
    decoder: Decoder,
    width: u16,
    height: u16,
    screen_off: bool,
    bad_frames: u32,
}

impl Session {
    /// Handle the complete messages in BUF; replies go to OUT.
    fn process(
        &mut self,
        buf: &mut Vec<u8>,
        out: &mut Vec<Vec<u8>>,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> Result<(), String> {
        while let Some((message, used)) = parse(buf).map_err(|e| e.to_string())? {
            buf.drain(..used);
            match message {
                ServerMessage::Update(rects) => self.update(rects, out, frames)?,
                ServerMessage::Ping => out.push(KEEPALIVE.to_vec()),
                ServerMessage::Notice(..) | ServerMessage::Bell | ServerMessage::Other => {}
            }
        }
        Ok(())
    }

    fn update(
        &mut self,
        rects: Vec<Rect>,
        out: &mut Vec<Vec<u8>>,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> Result<(), String> {
        let mut painted = false;
        let mut resized = false;
        for rect in rects {
            if rect.data.is_empty()
                || rect.width == 0
                || rect.height == 0
                || rect.width > MAX_WIDTH
                || rect.height > MAX_HEIGHT
            {
                if !self.screen_off {
                    self.screen_off = true;
                    // No signal: a black picture of the last size.
                    let (w, h) = if self.width == 0 {
                        (640, 480)
                    } else {
                        (self.width, self.height)
                    };
                    frames.send_replace(Some(Arc::new(Frame {
                        width: w,
                        height: h,
                        bgra: [0, 0, 0, 0xff].repeat(usize::from(w) * usize::from(h)),
                    })));
                }
                continue;
            }
            self.screen_off = false;
            if rect.encoding != AST2100 {
                return Err(format!(
                    "the BMC sends video in an unsupported encoding ({:#x})",
                    rect.encoding
                ));
            }
            if (rect.width, rect.height) != (self.width, self.height) {
                self.width = rect.width;
                self.height = rect.height;
                resized = true;
            }
            match self.decoder.decode(
                &rect.data,
                usize::from(rect.width),
                usize::from(rect.height),
            ) {
                Ok(()) => {
                    self.bad_frames = 0;
                    painted = true;
                }
                Err(e) => {
                    self.bad_frames += 1;
                    if self.bad_frames > MAX_BAD_FRAMES {
                        return Err(format!("the BMC's video cannot be decoded: {e}"));
                    }
                    // Start over from a full picture.
                    resized = true;
                }
            }
        }
        if painted {
            frames.send_replace(Some(Arc::new(Frame {
                width: self.width,
                height: self.height,
                bgra: self.decoder.bgra(),
            })));
        }
        // While the screen is off, the one-second tick asks instead.
        if !self.screen_off {
            out.push(update_request(!resized, self.width, self.height));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A framebuffer update with one rectangle.
    pub(crate) fn update(width: u16, height: u16, encoding: u32, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1];
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&encoding.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn client_messages_have_aten_layouts() {
        assert_eq!(
            key_event(0x04, true),
            [4, 0, 1, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            pointer_event(0x0102, 0x0304, 1),
            [5, 0, 1, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            update_request(true, 1024, 768),
            [3, 1, 0, 0, 0, 0, 4, 0, 3, 0]
        );
        let c = credentials("abcdefghijklmnopqrstuvwxyz0123");
        assert_eq!(c.len(), 48);
        assert_eq!(&c[..24], b"abcdefghijklmnopqrstuvwx");
        assert!(c[24..].iter().all(|b| *b == 0));
        assert_eq!(&credentials("tok")[..4], b"tok\0");
    }

    #[test]
    fn server_messages_are_split_whole() {
        let data = [9u8, 8, 7];
        let mut buf = update(800, 600, AST2100, &data);
        // Not all there yet.
        assert_eq!(parse(&buf[..buf.len() - 1]).unwrap(), None);
        buf.extend_from_slice(&[0x16, 0]);
        let (m, used) = parse(&buf).unwrap().unwrap();
        assert_eq!(
            m,
            ServerMessage::Update(vec![Rect {
                width: 800,
                height: 600,
                encoding: AST2100,
                data: data.to_vec(),
            }])
        );
        assert_eq!(parse(&buf[used..]).unwrap(), Some((ServerMessage::Ping, 2)));

        // A pointer position with a 2x2 shape.
        let mut p = vec![0x04];
        for v in [1u32, 2, 2, 2, 1] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        p.extend_from_slice(&[0; 4 + 8]);
        assert_eq!(parse(&p[..p.len() - 1]).unwrap(), None);
        assert_eq!(parse(&p).unwrap(), Some((ServerMessage::Other, p.len())));

        let mut notice = vec![0x39, 0, 0, 0, 1, 0, 0, 0, 4];
        notice.extend_from_slice(b"someone else");
        notice.resize(265, 0);
        assert_eq!(
            parse(&notice).unwrap(),
            Some((ServerMessage::Notice(1, 4, "someone else".into()), 265))
        );
        // Unknown messages swallow what arrived.
        assert_eq!(
            parse(&[0x3f, 1, 2, 3]).unwrap(),
            Some((ServerMessage::Other, 4))
        );
        // Lengths are bounded.
        let mut huge = vec![0, 0, 0, 1];
        huge.extend_from_slice(&[0; 16]);
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse(&huge).is_err());
    }

    #[test]
    fn a_dark_screen_is_polled_and_the_picture_follows() {
        let (frames, rx) = watch::channel(None);
        let mut session = Session::default();
        let mut out = Vec::new();
        let mut buf = update(0xFD80, 0xFE20, AST2100, &[]);
        session.process(&mut buf, &mut out, &frames).unwrap();
        assert!(buf.is_empty());
        assert!(session.screen_off);
        assert!(out.is_empty(), "the tick asks while the screen is off");
        let black = rx.borrow().clone().unwrap();
        assert_eq!((black.width, black.height), (640, 480));

        // A one-block VQ frame (white) of 8x8.
        let frame = [0, 0, 0x01, 0xBC, 0x00, 0x00, 0x20, 0x53];
        let mut buf = update(8, 8, AST2100, &frame);
        session.process(&mut buf, &mut out, &frames).unwrap();
        assert!(!session.screen_off);
        assert_eq!(out, vec![update_request(false, 8, 8)]);
        let f = rx.borrow().clone().unwrap();
        assert_eq!((f.width, f.height), (8, 8));
        assert_eq!(&f.bgra[..4], &[255, 255, 255, 255]);

        // Another encoding ends the session with a reason.
        let mut buf = update(8, 8, 0x59, &[1]);
        let e = session.process(&mut buf, &mut out, &frames).unwrap_err();
        assert!(e.contains("0x59"), "{e}");
    }
}
