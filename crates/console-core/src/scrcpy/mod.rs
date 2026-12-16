//! An Android device's screen through scrcpy, for the viewer.
//!
//! The backend speaks the adb server's host protocol directly ([`adb`]), pushes
//! the scrcpy server (a jar that comes with scrcpy and has to match the
//! version it is told), starts it with video and control, and connects to its
//! abstract socket through adb. The video is H.264: [`video`] decodes it to
//! BGRA pictures. The pointer and keyboard of the viewer become scrcpy control
//! messages ([`control`], [`keys`]).
//!
//! Pictures are pushed: the backend announces [`Update::Pushing`] and keeps
//! only the newest picture the viewer has not taken yet, so a slow terminal
//! makes frames drop, never queue up.
//!
//! | Viewer input | On the device |
//! |---|---|
//! | left button, drag | touch down, move, up |
//! | right button | Back (wakes the screen when it is off) |
//! | middle button | Home |
//! | wheel | scroll |
//! | typed characters | text |
//! | Enter, Tab, arrows, F1 to F12, ... | key events (Ctrl, Shift and Alt as meta state) |
//! | Alt+H, B, S, P, M | Home, Back, App switch, Power, Menu |
//! | Alt+Up, Alt+Down | Volume up, down |
//! | Alt+N, Alt+Shift+N | open, close the notifications |
//! | Alt+R | rotate |
//! | terminal paste | clipboard set, then pasted |

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::vnc::api::{Backend, Connect, ConnectError, Input, Rect, Screen, Update};

pub mod adb;
pub mod control;
pub mod keys;
pub mod video;

use adb::Adb;
use control::{Control, DeviceMessage, PointerMapper};
use keys::KeyMapper;

/// Where the jar goes on the device; the version is part of the name so that
/// two versions never overwrite each other while one runs.
const REMOTE_JAR_DIR: &str = "/data/local/tmp";
/// The Nix package sets these: the server of the scrcpy it was built with,
/// and its version.
pub const SERVER_ENV: &str = "CONSOLE_SCRCPY_SERVER";
pub const VERSION_ENV: &str = "CONSOLE_SCRCPY_VERSION";
/// Places a distribution puts the jar.
const SERVER_PATHS: &[&str] = &[
    "/run/current-system/sw/share/scrcpy/scrcpy-server",
    "/usr/share/scrcpy/scrcpy-server",
    "/usr/local/share/scrcpy/scrcpy-server",
];
const JAR_MAX: u64 = 8 << 20;
/// Time to wait for the server to open its socket.
const SOCKET_ATTEMPTS: u32 = 60;
const SOCKET_WAIT: Duration = Duration::from_millis(100);
/// Pictures are converted and handed on at most this often.
const FRAME_GAP: Duration = Duration::from_millis(25);
/// Decode errors in a row after which a new key frame is asked for.
const ERRORS_BEFORE_RESET: u32 = 3;
const DEFAULT_MAX_SIZE: u16 = 1024;

/// A device to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The adb serial; the only attached device when not set.
    pub serial: Option<String>,
    /// `host:port` of the adb server.
    pub adb_server: String,
    /// The scrcpy server jar; see [`SERVER_ENV`].
    pub server_jar: Option<PathBuf>,
    /// The version the jar belongs to (the server refuses another); see
    /// [`VERSION_ENV`].
    pub server_version: Option<String>,
    /// The longer side of the picture, in pixels. Smaller pictures are cheaper
    /// to send, decode and draw.
    pub max_size: Option<u16>,
    /// The video bit rate, bits per second.
    pub bit_rate: Option<u32>,
    pub max_fps: Option<u16>,
    /// Keep the device clipboard and the viewer's in step.
    pub clipboard: bool,
}

impl Options {
    pub fn new(serial: Option<String>) -> Self {
        Self {
            serial,
            adb_server: adb::default_server(),
            server_jar: None,
            server_version: None,
            max_size: None,
            bit_rate: None,
            max_fps: None,
            clipboard: false,
        }
    }

    /// What to call the device while connecting.
    pub fn label(&self) -> String {
        self.serial
            .clone()
            .unwrap_or_else(|| "the Android device".into())
    }

    /// Settings that cannot be right. The serial and the version end up in
    /// adb requests and a shell command.
    pub fn validate(&self) -> Result<()> {
        if let Some(serial) = &self.serial
            && (serial.is_empty() || serial.chars().any(|c| c.is_control() || c.is_whitespace()))
        {
            bail!("serial must be an adb serial (no spaces or control characters)");
        }
        if let Some(version) = &self.server_version
            && (version.is_empty()
                || !version
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        {
            bail!("server_version must be a version such as 3.3.4");
        }
        valid_adb_server(&self.adb_server)?;
        if self.max_size == Some(0) {
            bail!("max_size must be at least 1");
        }
        if self.bit_rate == Some(0) {
            bail!("bit_rate must be at least 1");
        }
        if self.max_fps == Some(0) {
            bail!("max_fps must be at least 1");
        }
        Ok(())
    }

    /// The jar and its version: the settings, else the environment the Nix
    /// package sets, else a jar in a well-known place (whose version then has
    /// to be given).
    pub fn server(&self) -> Result<(PathBuf, String)> {
        let jar = self
            .server_jar
            .clone()
            .or_else(|| std::env::var_os(SERVER_ENV).map(PathBuf::from))
            .or_else(|| {
                SERVER_PATHS
                    .iter()
                    .map(PathBuf::from)
                    .find(|p| p.is_file())
            })
            .context(
                "no scrcpy server jar: set server_jar, or CONSOLE_SCRCPY_SERVER (it ships with scrcpy)",
            )?;
        let version = self
            .server_version
            .clone()
            .or_else(|| std::env::var(VERSION_ENV).ok())
            .filter(|v| !v.is_empty())
            .context("no scrcpy server version: set server_version, or CONSOLE_SCRCPY_VERSION (the jar only works with the version it belongs to)")?;
        let checked = Options {
            server_version: Some(version.clone()),
            ..self.clone()
        };
        checked.validate()?;
        Ok((jar, version))
    }
}

/// `host:port`, with an IPv6 literal in brackets.
pub fn valid_adb_server(server: &str) -> Result<()> {
    let ok = server
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p != 0))
        && !server.chars().any(|c| c.is_control() || c.is_whitespace());
    if !ok {
        bail!("adb_server must be HOST:PORT (the adb server listens on 127.0.0.1:5037)");
    }
    Ok(())
}

/// The command that starts the server on the device. `scid` is the hex id
/// that names its socket.
pub fn server_command(opts: &Options, jar: &str, version: &str, scid: &str) -> String {
    let mut args = vec![
        format!("CLASSPATH={jar}"),
        "app_process".into(),
        "/".into(),
        "com.genymobile.scrcpy.Server".into(),
        version.to_string(),
        format!("scid={scid}"),
        "log_level=info".into(),
        "tunnel_forward=true".into(),
        "video=true".into(),
        "audio=false".into(),
        "control=true".into(),
        "video_codec=h264".into(),
        "send_device_meta=true".into(),
        "send_frame_meta=true".into(),
        "send_dummy_byte=true".into(),
        format!("max_size={}", opts.max_size.unwrap_or(DEFAULT_MAX_SIZE)),
    ];
    if let Some(rate) = opts.bit_rate {
        args.push(format!("video_bit_rate={rate}"));
    }
    if let Some(fps) = opts.max_fps {
        args.push(format!("max_fps={fps}"));
    }
    if !opts.clipboard {
        args.push("clipboard_autosync=false".into());
    }
    args.join(" ")
}

/// A random 31-bit id, as eight hex digits: it names the server's socket, so
/// that several viewers (and adbhub's web stream) can use one device.
fn new_scid() -> String {
    let mut bytes = [0u8; 4];
    let read = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    let n = if read.is_ok() {
        u32::from_be_bytes(bytes)
    } else {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        t.subsec_nanos() ^ std::process::id().rotate_left(16)
    };
    format!("{:08x}", n & 0x7fff_ffff)
}

/// A picture the decoder made.
struct Frame {
    width: u16,
    height: u16,
    bgra: Vec<u8>,
}

/// A live device, for the viewer.
pub struct Scrcpy {
    name: String,
    input: mpsc::Sender<Input>,
    receivers: tokio::sync::Mutex<Receivers>,
    pending: Mutex<VecDeque<Update>>,
    size: Arc<AtomicU32>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

struct Receivers {
    events: mpsc::Receiver<Update>,
    frames: watch::Receiver<Option<Arc<Frame>>>,
}

fn pack(width: u16, height: u16) -> u32 {
    u32::from(width) << 16 | u32::from(height)
}

fn unpack(size: u32) -> (u16, u16) {
    ((size >> 16) as u16, size as u16)
}

/// Push the server, start it and connect to it. `status` is told about the
/// steps that take a while.
pub async fn connect(opts: &Options, status: impl Fn(&str)) -> Result<Scrcpy> {
    opts.validate()?;
    let (jar_path, version) = opts.server()?;
    let jar = read_jar(&jar_path)?;
    let adb = Adb::new(opts.adb_server.clone());
    status("looking for the device");
    let device = adb.pick(opts.serial.as_deref()).await?;
    let serial = device.serial.clone();

    let remote = format!("{REMOTE_JAR_DIR}/console-scrcpy-server-{version}.jar");
    status("copying the scrcpy server to the device");
    adb.push_unless_present(&serial, &remote, &jar)
        .await
        .context("copying the scrcpy server")?;

    let scid = new_scid();
    status("starting the scrcpy server");
    let command = server_command(opts, &remote, &version, &scid);
    let mut shell = adb
        .service(&serial, &format!("shell:{command}"))
        .await
        .context("starting the scrcpy server")?;

    status("connecting to the device's screen");
    let connected = open_sockets(&adb, &serial, &scid).await;
    let (video, control_socket, header) = match connected {
        Ok(v) => v,
        Err(e) => {
            // What the server printed says why it quit.
            let tail = server_tail(&mut shell).await;
            return Err(if tail.is_empty() {
                e
            } else {
                e.context(format!("scrcpy server: {tail}"))
            });
        }
    };
    let name = if header.device.is_empty() {
        device.model.clone().unwrap_or(serial.clone())
    } else {
        header.device.clone()
    };

    let width = u16::try_from(header.width).unwrap_or(u16::MAX);
    let height = u16::try_from(header.height).unwrap_or(u16::MAX);
    let size = Arc::new(AtomicU32::new(pack(width, height)));
    let (events_tx, events_rx) = mpsc::channel::<Update>(32);
    let (frames_tx, frames_rx) = watch::channel::<Option<Arc<Frame>>>(None);
    let (packets_tx, packets_rx) = mpsc::channel::<video::Packet>(64);
    let (input_tx, input_rx) = mpsc::channel::<Input>(512);
    let (control_tx, control_rx) = mpsc::channel::<Control>(64);
    let (control_read, control_write) = control_socket.into_split();

    let decoder = video::Decoder::new()?;
    spawn_decoder(
        decoder,
        packets_rx,
        frames_tx,
        events_tx.clone(),
        control_tx.clone(),
        size.clone(),
    )?;
    let tasks = vec![
        tokio::spawn(video_task(
            video,
            header.sessions,
            packets_tx,
            events_tx.clone(),
        )),
        tokio::spawn(input_task(input_rx, control_tx, size.clone())),
        tokio::spawn(control_writer(control_write, control_rx, events_tx.clone())),
        tokio::spawn(device_task(control_read, events_tx.clone(), opts.clipboard)),
        tokio::spawn(server_task(shell, events_tx)),
    ];
    Ok(Scrcpy {
        name,
        input: input_tx,
        receivers: tokio::sync::Mutex::new(Receivers {
            events: events_rx,
            frames: frames_rx,
        }),
        // Pictures come unasked.
        pending: Mutex::new(VecDeque::from([
            Update::Pushing(true),
            Update::Resolution(Screen { width, height }),
        ])),
        size,
        tasks: Mutex::new(tasks),
    })
}

fn read_jar(path: &std::path::Path) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read the scrcpy server jar {}", path.display()))?;
    if !meta.is_file() || meta.len() > JAR_MAX {
        bail!("{} is not a scrcpy server jar", path.display());
    }
    std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

/// The video socket (with its header) and the control socket. The server
/// accepts the video connection first and sends a dummy byte on it, which
/// tells that the tunnel works.
async fn open_sockets(
    adb: &Adb,
    serial: &str,
    scid: &str,
) -> Result<(TcpStream, TcpStream, video::Header)> {
    let socket = format!("localabstract:scrcpy_{scid}");
    let mut video = None;
    for attempt in 0..SOCKET_ATTEMPTS {
        tokio::time::sleep(SOCKET_WAIT).await;
        match adb.service(serial, &socket).await {
            Ok(mut stream) => {
                let mut dummy = [0u8; 1];
                let read =
                    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut dummy))
                        .await;
                if matches!(read, Ok(Ok(_))) {
                    video = Some(stream);
                    break;
                }
            }
            Err(e) if attempt + 1 == SOCKET_ATTEMPTS => {
                return Err(e.context("the scrcpy server did not open its socket"));
            }
            Err(_) => {}
        }
    }
    let mut video = video.context("the scrcpy server did not answer")?;
    let control = adb
        .service(serial, &socket)
        .await
        .context("connecting the control socket")?;
    let header = tokio::time::timeout(Duration::from_secs(10), video::read_header(&mut video))
        .await
        .context("the device sent no video")??;
    Ok((video, control, header))
}

/// What the server printed, last lines only, on one line.
async fn server_tail(shell: &mut TcpStream) -> String {
    let mut out = vec![0u8; 4096];
    let mut len = 0;
    while len < out.len() {
        match tokio::time::timeout(Duration::from_millis(500), shell.read(&mut out[len..])).await {
            Ok(Ok(n)) if n > 0 => len += n,
            _ => break,
        }
    }
    let text = String::from_utf8_lossy(&out[..len]);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(4)..].join(" | ")
}

async fn video_task(
    mut video: TcpStream,
    sessions: bool,
    packets: mpsc::Sender<video::Packet>,
    events: mpsc::Sender<Update>,
) {
    loop {
        match video::read_packet(&mut video, sessions).await {
            Ok(packet) => {
                if packets.send(packet).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                let _ = events
                    .send(Update::Error(format!("the video stream ended: {e:#}")))
                    .await;
                return;
            }
        }
    }
}

/// The decoder runs on a thread of its own: decoding is CPU work, and the
/// session's runtime has one thread.
fn spawn_decoder(
    mut decoder: video::Decoder,
    mut packets: mpsc::Receiver<video::Packet>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    events: mpsc::Sender<Update>,
    control: mpsc::Sender<Control>,
    size: Arc<AtomicU32>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("scrcpy-decode".into())
        .spawn(move || {
            let mut shown = unpack(size.load(Ordering::Relaxed));
            let mut last = Instant::now() - FRAME_GAP;
            let mut errors = 0u32;
            while let Some(packet) = packets.blocking_recv() {
                let video::Packet::Media { data, .. } = packet else {
                    // A new session: the encoder restarted with a new size.
                    let _ = control.try_send(Control::ResetVideo);
                    continue;
                };
                match decoder.decode(&data) {
                    Ok(Some(picture)) => {
                        errors = 0;
                        let (w, h) = (picture.width, picture.height);
                        if (w, h) != shown {
                            shown = (w, h);
                            size.store(pack(w, h), Ordering::Relaxed);
                            frames.send_replace(None);
                            if events
                                .blocking_send(Update::Resolution(Screen {
                                    width: w,
                                    height: h,
                                }))
                                .is_err()
                            {
                                return;
                            }
                        }
                        // Every packet is decoded (the next one needs it), but a
                        // picture is only handed on at a sane rate. The newest
                        // replaces any the viewer has not taken.
                        if last.elapsed() >= FRAME_GAP {
                            last = Instant::now();
                            frames.send_replace(Some(Arc::new(Frame {
                                width: w,
                                height: h,
                                bgra: picture.bgra,
                            })));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        errors += 1;
                        if errors == ERRORS_BEFORE_RESET {
                            errors = 0;
                            let _ = control.try_send(Control::ResetVideo);
                        }
                    }
                }
            }
        })
        .context("cannot start the decoder thread")?;
    Ok(())
}

/// Turn the viewer's input into control messages.
async fn input_task(
    mut input: mpsc::Receiver<Input>,
    control: mpsc::Sender<Control>,
    size: Arc<AtomicU32>,
) {
    let mut pointer = PointerMapper::default();
    let mut keys = KeyMapper::default();
    while let Some(input) = input.recv().await {
        let messages = match input {
            Input::Pointer(p) => pointer.map(p, unpack(size.load(Ordering::Relaxed))),
            Input::Key(k) => keys.map(k.keysym, k.down),
            Input::Clipboard(text) => vec![Control::Clipboard { text, paste: true }],
            // Pictures are pushed, and the screen's size is the device's.
            _ => Vec::new(),
        };
        for message in messages.into_iter().flat_map(Control::split) {
            if control.send(message).await.is_err() {
                return;
            }
        }
    }
}

async fn control_writer(
    mut socket: tokio::net::tcp::OwnedWriteHalf,
    mut messages: mpsc::Receiver<Control>,
    events: mpsc::Sender<Update>,
) {
    while let Some(message) = messages.recv().await {
        if let Err(e) = socket.write_all(&message.encode()).await {
            let _ = events
                .send(Update::Error(format!(
                    "the control connection was lost: {e}"
                )))
                .await;
            return;
        }
    }
}

/// Messages from the device: its clipboard.
async fn device_task(
    mut socket: tokio::net::tcp::OwnedReadHalf,
    events: mpsc::Sender<Update>,
    clipboard: bool,
) {
    loop {
        match control::read_device_message(&mut socket).await {
            Ok(DeviceMessage::Clipboard(text)) if clipboard => {
                if events.send(Update::Clipboard(text)).await.is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(e) => {
                let _ = events
                    .send(Update::Error(format!(
                        "the control connection ended: {e:#}"
                    )))
                    .await;
                return;
            }
        }
    }
}

/// The server's shell stream: while it is open the server runs, and when it
/// ends the server did.
async fn server_task(mut shell: TcpStream, events: mpsc::Sender<Update>) {
    let mut tail = String::new();
    let mut buf = [0u8; 1024];
    loop {
        match shell.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.push_str(&String::from_utf8_lossy(&buf[..n]));
                if tail.len() > 2048 {
                    let cut = tail.len() - 1024;
                    let cut = (cut..tail.len())
                        .find(|&i| tail.is_char_boundary(i))
                        .unwrap_or(tail.len());
                    tail.drain(..cut);
                }
            }
        }
    }
    let last = tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    let message = if last.is_empty() {
        "the scrcpy server stopped".to_string()
    } else {
        format!("the scrcpy server stopped: {last}")
    };
    let _ = events.send(Update::Error(message)).await;
}

impl Backend for Scrcpy {
    async fn recv(&self) -> Result<Update> {
        if let Some(update) = self.pending.lock().unwrap().pop_front() {
            return Ok(update);
        }
        let mut rx = self.receivers.lock().await;
        let Receivers { events, frames } = &mut *rx;
        // Both are cancel-safe, and nothing is awaited once one of them
        // produced something.
        tokio::select! {
            biased;
            event = events.recv() => Ok(event.unwrap_or_else(|| Update::Error("the scrcpy session ended".into()))),
            changed = frames.changed() => {
                if changed.is_err() {
                    return Ok(Update::Error("the video stream ended".into()));
                }
                let frame = frames.borrow_and_update().clone();
                let Some(frame) = frame else {
                    // A size change took the old picture away; the next one is
                    // already on its way.
                    return Ok(Update::FrameEnd);
                };
                let rect = Rect { x: 0, y: 0, width: frame.width, height: frame.height };
                self.pending.lock().unwrap().push_back(Update::FrameEnd);
                Ok(Update::Bgra(rect, frame.bgra.clone()))
            }
        }
    }

    async fn send(&self, input: Input) -> Result<()> {
        if matches!(
            input,
            Input::Key(_) | Input::Pointer(_) | Input::Clipboard(_)
        ) {
            self.input
                .send(input)
                .await
                .context("the scrcpy session ended")?;
        }
        Ok(())
    }

    async fn resolution(&self) -> (u16, u16) {
        unpack(self.size.load(Ordering::Relaxed))
    }

    async fn name(&self) -> String {
        self.name.clone()
    }

    async fn close(&self) {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

impl Drop for Scrcpy {
    fn drop(&mut self) {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

/// [`Connect`] for a device, so that a session can reconnect.
pub struct ScrcpyConnect {
    options: Options,
    address: String,
}

impl ScrcpyConnect {
    pub fn new(options: Options) -> Self {
        let address = options.label();
        Self { options, address }
    }
}

impl Connect for ScrcpyConnect {
    type Backend = Scrcpy;

    fn address(&self) -> &str {
        &self.address
    }

    async fn connect(&self) -> Result<Scrcpy, ConnectError> {
        connect(&self.options, |_| {})
            .await
            .map_err(ConnectError::Failed)
    }

    /// A device has no password.
    fn use_password(&mut self, _password: String) {}
}

/// The devices the adb server at SERVER knows, as `(serial, state, model)`.
pub async fn devices(server: &str) -> Result<Vec<adb::Device>> {
    valid_adb_server(server)?;
    Adb::new(server).devices().await
}

/// [`devices`] for a caller without a runtime (the command line, shell
/// completion), giving up after TIMEOUT.
pub fn devices_blocking(server: &str, timeout: Duration) -> Result<Vec<adb::Device>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start a runtime")?;
    runtime
        .block_on(async { tokio::time::timeout(timeout, devices(server)).await })
        .context("the adb server did not answer in time")?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        let mut o = Options::new(Some("R58M123".into()));
        o.server_version = Some("3.3.4".into());
        o
    }

    #[test]
    fn the_server_command_asks_for_video_and_control_only() {
        let command = server_command(&options(), "/data/local/tmp/x.jar", "3.3.4", "0a1b2c3d");
        assert!(command.starts_with("CLASSPATH=/data/local/tmp/x.jar app_process / com.genymobile.scrcpy.Server 3.3.4 scid=0a1b2c3d"));
        for want in [
            "tunnel_forward=true",
            "video=true",
            "audio=false",
            "control=true",
            "video_codec=h264",
            "send_dummy_byte=true",
            "max_size=1024",
            "clipboard_autosync=false",
        ] {
            assert!(command.contains(want), "{want} missing in {command}");
        }
        let mut o = options();
        o.max_size = Some(800);
        o.bit_rate = Some(4_000_000);
        o.max_fps = Some(30);
        o.clipboard = true;
        let command = server_command(&o, "/j", "3.3.4", "00000001");
        assert!(command.contains("max_size=800"));
        assert!(command.contains("video_bit_rate=4000000"));
        assert!(command.contains("max_fps=30"));
        assert!(!command.contains("clipboard_autosync"));
    }

    #[test]
    fn settings_that_would_reach_a_shell_are_refused() {
        assert!(options().validate().is_ok());
        let mut o = options();
        o.server_version = Some("3.3; reboot".into());
        assert!(o.validate().is_err());
        let mut o = options();
        o.serial = Some("a b".into());
        assert!(o.validate().is_err());
        let mut o = options();
        o.adb_server = "nonsense".into();
        assert!(o.validate().is_err());
        o.adb_server = "[::1]:5037".into();
        assert!(o.validate().is_ok());
        let mut o = options();
        o.max_size = Some(0);
        assert!(o.validate().is_err());
    }

    #[test]
    fn the_server_needs_a_jar_and_a_version() {
        let mut o = Options::new(None);
        o.server_jar = Some("/nonexistent/scrcpy-server".into());
        // The jar need not exist yet; the version has to be known.
        if std::env::var_os(VERSION_ENV).is_none() {
            assert!(format!("{:#}", o.server().unwrap_err()).contains("version"));
        }
        o.server_version = Some("3.3.4".into());
        let (jar, version) = o.server().unwrap();
        assert_eq!(jar, PathBuf::from("/nonexistent/scrcpy-server"));
        assert_eq!(version, "3.3.4");
    }

    #[test]
    fn scids_are_eight_hex_digits_below_two_to_the_thirty_one() {
        let scid = new_scid();
        assert_eq!(scid.len(), 8);
        assert!(u32::from_str_radix(&scid, 16).unwrap() < 1 << 31);
    }

    #[test]
    fn sizes_round_trip_through_the_shared_atomic() {
        assert_eq!(unpack(pack(1080, 2400)), (1080, 2400));
    }
}
