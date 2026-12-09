//! The graphical console of a server, through its BMC's web KVM: the same
//! screen the BMC's own HTML5 viewer shows, with keyboard and mouse.
//!
//! BMCs differ in everything but Redfish, so the BMC is identified first,
//! from its Redfish service root (`/redfish/v1/`), and only vendors console
//! knows are driven at all:
//!
//! * **Supermicro** ([`supermicro`]): a login on the web interface gives a
//!   session; the HTML5 iKVM page gives a token, which opens ATEN's RFB
//!   dialect ([`aten`]) on a WebSocket, carrying AST2100 video
//!   ([`ast2100`]).
//!
//! Anything else (iDRAC, iLO, XClarity, ...) is refused with its name
//! rather than guessed at.
//!
//! BMC certificates are self-signed, so no CA can vouch for them. By default
//! the first certificate a BMC presents is remembered, by its SHA-256, in
//! console's state directory (`known_bmcs`, like SSH's `known_hosts`), and a
//! different one later is refused. `tls_fingerprint` pins one instead, and
//! `tls_verify = false` accepts any.
//!
//! The password and the session's cookie and token go in request bodies and
//! headers only, never in a URL, a message or the log, and the web session
//! is logged out when the console closes.

mod ast2100;
mod ast2100_tables;
mod aten;
mod hid;
mod supermicro;

use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use zeroize::Zeroizing;

use crate::pikvm::{AnyCert, Io, Pinned};
use crate::vnc::api::Screen;
use crate::vnc::{Backend, Input, Rect, Update};

/// How long connecting (TCP and TLS) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a web request may take, once connected.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Upper bound for a web page or a Redfish document.
const MAX_BODY: usize = 2 * 1024 * 1024;
/// Upper bound for a WebSocket message (a video frame).
const MAX_WS_MESSAGE: usize = 32 * 1024 * 1024;

/// Where the BMC is and how to trust it. Holds no secret: the password is
/// read when the session starts and passed to [`connect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// Host name or IP address of the BMC.
    pub host: String,
    /// Its HTTPS port.
    pub port: u16,
    /// The BMC user.
    pub user: String,
    pub trust: Trust,
    /// Where remembered certificates go; console's state directory when not
    /// set.
    pub known_bmcs: Option<PathBuf>,
}

/// How the BMC's certificate is checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trust {
    /// The certificate seen first is remembered and expected from then on.
    FirstUse,
    /// Exactly this certificate (its SHA-256).
    Pinned([u8; 32]),
    /// Any certificate: encrypted, but not authenticated.
    Insecure,
}

/// Why a BMC console could not start or ended. Never carries the password,
/// a cookie, a token or a header.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot reach the BMC: {0}")]
    Connect(&'static str),
    #[error("cannot reach the BMC: TLS: {0}")]
    Tls(String),
    #[error("the BMC refused the login (check username and the password)")]
    Auth,
    #[error("the BMC answered {0} to {1}")]
    Status(u16, &'static str),
    #[error("unexpected answer from the BMC: {0}")]
    Protocol(String),
    #[error("the BMC refused the KVM session: {0}")]
    Refused(String),
    #[error("{0}")]
    Unsupported(String),
    #[error(
        "the BMC's TLS certificate changed: it is now {got}, but {expected} was seen first. \
         If the BMC really got a new certificate, delete the line for {key} in {path}"
    )]
    Changed {
        key: String,
        expected: String,
        got: String,
        path: String,
    },
    #[error("{0}")]
    KnownBmcs(String),
}

// ------------------------------------------------------------ known BMCs

/// Certificates seen first, one `HOST:PORT FINGERPRINT` per line.
#[derive(Clone, Debug)]
struct KnownBmcs {
    path: PathBuf,
}

/// `$XDG_STATE_HOME/console/known_bmcs`, else `~/.local/state/console/known_bmcs`.
fn default_known_bmcs() -> Option<PathBuf> {
    let absolute = |var: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".local/state")))
        .map(|base| base.join("console/known_bmcs"))
}

fn hex_fingerprint(fp: &[u8; 32]) -> String {
    fp.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

impl KnownBmcs {
    fn get(&self, key: &str) -> Result<Option<[u8; 32]>, Error> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(Error::KnownBmcs(format!(
                    "cannot read {}",
                    self.path.display()
                )));
            }
        };
        Ok(text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_once(char::is_whitespace))
            .find(|(k, _)| *k == key)
            .and_then(|(_, fp)| crate::pikvm::parse_fingerprint(fp)))
    }

    fn add(&self, key: &str, fp: &[u8; 32]) -> Result<(), Error> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let failed = || {
            Error::KnownBmcs(format!(
                "cannot remember the BMC's certificate in {}",
                self.path.display()
            ))
        };
        if let Some(dir) = self.path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|_| failed())?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|_| failed())?;
        writeln!(file, "{key} {}", hex_fingerprint(fp)).map_err(|_| failed())
    }
}

/// The certificate a first-use BMC must keep showing.
#[derive(Debug)]
struct FirstUse {
    store: KnownBmcs,
    key: String,
    expected: Option<[u8; 32]>,
}

// ------------------------------------------------------------------ HTTPS

/// HTTPS and WebSockets to the BMC.
#[derive(Clone)]
pub(crate) struct Https {
    host: String,
    port: u16,
    tls: TlsConnector,
    first_use: Option<Arc<Mutex<FirstUse>>>,
}

/// A response, read whole.
pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Zeroizing<Vec<u8>>,
}

impl Reply {
    /// The value of a `Set-Cookie` header for cookie NAME.
    fn cookie(&self, name: &str) -> Option<Zeroizing<String>> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| v.split(';').next())
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(k, v)| *k == name && !v.is_empty())
            .map(|(_, v)| Zeroizing::new(v.to_string()))
    }
}

impl Https {
    fn new(opts: &Options) -> Result<Self, Error> {
        let mut first_use = None;
        let tls = match &opts.trust {
            Trust::Pinned(fingerprint) => {
                let fingerprint = *fingerprint;
                crate::pikvm::tls_config_with(|algorithms| {
                    Arc::new(Pinned {
                        fingerprint,
                        algorithms,
                    })
                })
            }
            Trust::Insecure | Trust::FirstUse => {
                if opts.trust == Trust::FirstUse {
                    let path = opts.known_bmcs.clone().or_else(default_known_bmcs).ok_or_else(|| {
                        Error::KnownBmcs(
                            "cannot remember the BMC's certificate: neither XDG_STATE_HOME nor HOME is set (set tls_fingerprint, or tls_verify = false)"
                                .into(),
                        )
                    })?;
                    let store = KnownBmcs { path };
                    let key = format!("{}:{}", opts.host, opts.port);
                    let expected = store.get(&key)?;
                    first_use = Some(Arc::new(Mutex::new(FirstUse {
                        store,
                        key,
                        expected,
                    })));
                }
                // The check of a first-use certificate is made after the
                // handshake, where the certificate is known (see `open`).
                crate::pikvm::tls_config_with(|algorithms| {
                    Arc::new(AnyCert {
                        seen: Mutex::new(None),
                        same: false,
                        algorithms,
                    })
                })
            }
        }
        .map_err(Error::Connect)?;
        Ok(Self {
            host: opts.host.clone(),
            port: opts.port,
            tls: TlsConnector::from(Arc::new(tls)),
            first_use,
        })
    }

    fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 443 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    async fn open(&self) -> Result<Io, Error> {
        let connect = async {
            let tcp = TcpStream::connect((self.host.as_str(), self.port))
                .await
                .map_err(|_| Error::Connect("TCP connection failed"))?;
            let _ = tcp.set_nodelay(true);
            let name = ServerName::try_from(self.host.clone())
                .map_err(|_| Error::Connect("the host is not a valid TLS name"))?;
            self.tls
                .connect(name, tcp)
                .await
                .map_err(|e| Error::Tls(e.to_string()))
        };
        let io = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| Error::Connect("timed out"))??;
        if let Some(first_use) = &self.first_use {
            let cert = io
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .ok_or(Error::Connect("the BMC presented no certificate"))?;
            let mut got = [0u8; 32];
            got.copy_from_slice(Sha256::digest(cert.as_ref()).as_slice());
            let mut first_use = first_use.lock().unwrap();
            match first_use.expected {
                Some(expected) if expected != got => {
                    return Err(Error::Changed {
                        key: first_use.key.clone(),
                        expected: hex_fingerprint(&expected),
                        got: hex_fingerprint(&got),
                        path: first_use.store.path.display().to_string(),
                    });
                }
                Some(_) => {}
                None => {
                    first_use.store.add(&first_use.key, &got)?;
                    first_use.expected = Some(got);
                }
            }
        }
        Ok(io)
    }

    /// Send a request and read the whole response.
    pub(crate) async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Reply, Error> {
        let run = async {
            let mut io = self.open().await?;
            let mut request = Zeroizing::new(format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nUser-Agent: console\r\n",
                self.authority()
            ));
            for (k, v) in headers {
                request.push_str(k);
                request.push_str(": ");
                request.push_str(v);
                request.push_str("\r\n");
            }
            request.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ));
            let mut bytes = Zeroizing::new(request.as_bytes().to_vec());
            bytes.extend_from_slice(body);
            io.write_all(&bytes)
                .await
                .map_err(|_| Error::Connect("connection lost"))?;
            io.flush()
                .await
                .map_err(|_| Error::Connect("connection lost"))?;
            let mut response = crate::pikvm::read_response(BufReader::new(io))
                .await
                .map_err(http_error)?;
            let body = Zeroizing::new(response.body.bytes(MAX_BODY).await.map_err(http_error)?);
            Ok(Reply {
                status: response.status,
                headers: response.headers,
                body,
            })
        };
        tokio::time::timeout(REQUEST_TIMEOUT, run)
            .await
            .map_err(|_| Error::Connect("the BMC did not answer in time"))?
    }

    /// Open a WebSocket at PATH; header values are kept out of debug output.
    pub(crate) async fn websocket(
        &self,
        path: &str,
        headers: &[(&'static str, &str)],
    ) -> Result<WebSocketStream<Io>, Error> {
        let io = self.open().await?;
        let url = format!("wss://{}{path}", self.authority());
        let mut request = url
            .into_client_request()
            .map_err(|_| Error::Connect("the host is not usable in a URL"))?;
        for (k, v) in headers {
            let mut value = HeaderValue::from_str(v)
                .map_err(|_| Error::Protocol(format!("a {k} header cannot be sent")))?;
            value.set_sensitive(true);
            request.headers_mut().insert(*k, value);
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE))
            .max_frame_size(Some(MAX_WS_MESSAGE));
        let handshake = tokio_tungstenite::client_async_with_config(request, io, Some(config));
        match tokio::time::timeout(REQUEST_TIMEOUT, handshake).await {
            Ok(Ok((ws, _))) => Ok(ws),
            Ok(Err(tokio_tungstenite::tungstenite::Error::Http(r))) => {
                Err(Error::Status(r.status().as_u16(), "the KVM WebSocket"))
            }
            Ok(Err(_)) => Err(Error::Connect("the KVM WebSocket handshake failed")),
            Err(_) => Err(Error::Connect("the KVM WebSocket handshake timed out")),
        }
    }
}

/// An HTTP error of the reader shared with the PiKVM backend, as ours.
fn http_error(e: crate::pikvm::Error) -> Error {
    match e {
        crate::pikvm::Error::Connect(m) => Error::Connect(m),
        crate::pikvm::Error::Protocol(m) => Error::Protocol(m.to_string()),
        _ => Error::Protocol("a malformed response".into()),
    }
}

// ------------------------------------------------------------- encodings

pub(crate) fn base64(data: &[u8]) -> Zeroizing<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Zeroizing::new(String::with_capacity(data.len().div_ceil(3) * 4));
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Text from the BMC, fit for a message: printable and short.
fn tidy(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).take(64).collect();
    text.trim().to_string()
}

// --------------------------------------------------------------- identity

/// What the BMC says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    vendor: Vendor,
    model: Option<String>,
    firmware: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vendor {
    Supermicro,
}

impl Identity {
    fn describe(&self) -> String {
        let mut out = match self.vendor {
            Vendor::Supermicro => "Supermicro".to_string(),
        };
        if let Some(model) = &self.model {
            out.push(' ');
            out.push_str(model);
        }
        if let Some(firmware) = &self.firmware {
            out.push_str(", firmware ");
            out.push_str(firmware);
        }
        out
    }
}

/// The vendor named by a Redfish service root.
fn vendor_of(root: &serde_json::Value) -> Option<String> {
    root.get("Vendor")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            root.get("Oem")
                .and_then(|o| o.as_object())
                .and_then(|o| o.keys().next().cloned())
        })
}

async fn json(https: &Https, path: &str, auth: Option<&str>) -> Option<serde_json::Value> {
    let headers: Vec<(&str, &str)> = auth.map(|a| ("Authorization", a)).into_iter().collect();
    let reply = https.request("GET", path, &headers, &[]).await.ok()?;
    if reply.status != 200 {
        return None;
    }
    serde_json::from_slice(&reply.body).ok()
}

/// Ask Redfish who made the BMC, and refuse what console does not know.
async fn identify(https: &Https, user: &str, password: &str) -> Result<Identity, Error> {
    // The service root needs no login; a connection failure here is a
    // reason to stop, not an unknown vendor.
    let reply = https.request("GET", "/redfish/v1/", &[], &[]).await?;
    let root: Option<serde_json::Value> = (reply.status == 200)
        .then(|| serde_json::from_slice(&reply.body).ok())
        .flatten();
    let Some(root) = root else {
        return Err(Error::Unsupported(
            "unsupported BMC: it has no Redfish service, so its vendor is unknown".into(),
        ));
    };
    let vendor = vendor_of(&root).map(|v| tidy(&v)).unwrap_or_default();
    let vendor = if vendor.to_ascii_lowercase().contains("supermicro") {
        Vendor::Supermicro
    } else {
        let product = root
            .get("Product")
            .and_then(|p| p.as_str())
            .map(tidy)
            .filter(|p| !p.is_empty());
        let what = match (vendor.is_empty(), product) {
            (true, None) => "of an unknown vendor".to_string(),
            (true, Some(p)) => format!("\"{p}\""),
            (false, None) => format!("from {vendor}"),
            (false, Some(p)) => format!("from {vendor} ({p})"),
        };
        return Err(Error::Unsupported(format!(
            "unsupported BMC {what}: console drives Supermicro BMCs only"
        )));
    };
    // Model and firmware, for the name; not having them is no reason to
    // stop.
    let auth = Zeroizing::new(format!(
        "Basic {}",
        base64(format!("{user}:{password}").as_bytes()).as_str()
    ));
    let mut identity = Identity {
        vendor,
        model: None,
        firmware: None,
    };
    if let Some(managers) = json(https, "/redfish/v1/Managers", Some(&auth)).await
        && let Some(first) = managers
            .get("Members")
            .and_then(|m| m.as_array())
            .and_then(|m| m.first())
            .and_then(|m| m.get("@odata.id"))
            .and_then(|m| m.as_str())
            .filter(|p| p.starts_with("/redfish/v1/") && p.bytes().all(|b| b.is_ascii_graphic()))
        && let Some(manager) = json(https, first, Some(&auth)).await
    {
        let field = |k: &str| {
            manager
                .get(k)
                .and_then(|v| v.as_str())
                .map(tidy)
                .filter(|v| !v.is_empty())
        };
        identity.model = field("Model");
        identity.firmware = field("FirmwareVersion");
    }
    Ok(identity)
}

// ---------------------------------------------------------------- backend

/// Connect: identify the BMC, log in and open its KVM. `status` is told
/// about the steps that take a while.
pub async fn connect(
    opts: &Options,
    password: Zeroizing<String>,
    status: impl Fn(&str),
) -> Result<Bmc, Error> {
    let https = Https::new(opts)?;
    status("asking the BMC what it is");
    let identity = identify(&https, &opts.user, &password).await?;
    match identity.vendor {
        Vendor::Supermicro => supermicro::connect(&https, opts, &password, &identity, status).await,
    }
}

struct Receivers {
    frames: watch::Receiver<Option<Arc<aten::Frame>>>,
    errors: mpsc::UnboundedReceiver<String>,
}

/// A live BMC console, for the viewer.
pub struct Bmc {
    name: String,
    input: mpsc::UnboundedSender<Vec<u8>>,
    rx: tokio::sync::Mutex<Receivers>,
    pending: Mutex<VecDeque<Update>>,
    size: Mutex<(u16, u16)>,
    task: Mutex<Option<JoinHandle<()>>>,
    logout: Mutex<Option<supermicro::Logout>>,
}

impl Bmc {
    fn start<S>(name: String, wire: aten::Wire<S>, logout: supermicro::Logout) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (input, input_rx) = mpsc::unbounded_channel();
        let (errors_tx, errors) = mpsc::unbounded_channel();
        let (frames_tx, frames) = watch::channel(None);
        let task = tokio::spawn(aten::run(wire, input_rx, frames_tx, errors_tx));
        Self {
            name,
            input,
            rx: tokio::sync::Mutex::new(Receivers { frames, errors }),
            // Frames come unasked, and keys go by position.
            pending: Mutex::new(VecDeque::from([Update::Pushing(true), Update::Scancodes])),
            size: Mutex::new((0, 0)),
            task: Mutex::new(Some(task)),
            logout: Mutex::new(Some(logout)),
        }
    }
}

impl Backend for Bmc {
    async fn recv(&self) -> Result<Update> {
        if let Some(update) = self.pending.lock().unwrap().pop_front() {
            return Ok(update);
        }
        let mut rx = self.rx.lock().await;
        let Receivers { frames, errors } = &mut *rx;
        loop {
            // Both are cancel-safe, and nothing is awaited once one of them
            // produced something.
            tokio::select! {
                biased;
                error = errors.recv() => {
                    return Ok(Update::Error(
                        error.unwrap_or_else(|| "the BMC session ended".into()),
                    ));
                }
                changed = frames.changed() => {
                    if changed.is_err() {
                        return Ok(Update::Error("the BMC session ended".into()));
                    }
                    let Some(frame) = frames.borrow_and_update().clone() else {
                        continue;
                    };
                    let (width, height) = (frame.width, frame.height);
                    let mut pending = self.pending.lock().unwrap();
                    let mut size = self.size.lock().unwrap();
                    if *size != (width, height) {
                        *size = (width, height);
                        pending.push_back(Update::Resolution(Screen { width, height }));
                    }
                    let rect = Rect { x: 0, y: 0, width, height };
                    pending.push_back(Update::Bgra(rect, frame.bgra.clone()));
                    pending.push_back(Update::FrameEnd);
                    return Ok(pending.pop_front().expect("just pushed"));
                }
            }
        }
    }

    async fn send(&self, input: Input) -> Result<()> {
        let bytes = match input {
            Input::Key(key) => hid::usage(&key).map(|usage| aten::key_event(usage, key.down)),
            Input::Pointer(p) => Some(aten::pointer_event(p.x, p.y, p.buttons)),
            // Frames are pushed; the clipboard and resizing do not apply.
            _ => None,
        };
        if let Some(bytes) = bytes {
            let _ = self.input.send(bytes);
        }
        Ok(())
    }

    async fn resolution(&self) -> (u16, u16) {
        *self.size.lock().unwrap()
    }

    async fn name(&self) -> String {
        self.name.clone()
    }

    async fn close(&self) {
        // The KVM session first: the BMC may keep it after the logout.
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        let logout = self.logout.lock().unwrap().take();
        if let Some(logout) = logout {
            let _ = tokio::time::timeout(Duration::from_secs(5), logout.run()).await;
        }
    }
}

impl Drop for Bmc {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().unwrap().take() {
            task.abort();
        }
        if let Some(logout) = self.logout.get_mut().unwrap().take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), logout.run()).await;
            });
        }
    }
}

#[cfg(test)]
mod tests;
