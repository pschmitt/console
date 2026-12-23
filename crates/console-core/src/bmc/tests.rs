//! A fake Supermicro BMC on loopback: Redfish, the web login, the HTML5 KVM
//! page, the ATEN KVM on a WebSocket, and the logout.

use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

const USER: &str = "ADMIN";
const PASSWORD: &str = "pa ss+w/rd=";
const SID: &str = "sid-0123456789";
const TOKEN: &str = "tok3n-abcdefghijklmnopqrstuvwxyz";

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

struct Fixture {
    fingerprint: [u8; 32],
    acceptor: TlsAcceptor,
}

fn fixture() -> Fixture {
    let key = rcgen::generate_simple_self_signed(vec!["bmc.example.com".to_string()]).unwrap();
    let der = PrivatePkcs8KeyDer::from(key.signing_key.serialize_der());
    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    // TLS 1.2 only, as Supermicro's X11 firmware.
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&tokio_rustls::rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![key.cert.der().clone()], PrivateKeyDer::Pkcs8(der))
        .unwrap();
    let mut fingerprint = [0u8; 32];
    fingerprint.copy_from_slice(Sha256::digest(key.cert.der().as_ref()).as_slice());
    Fixture {
        fingerprint,
        acceptor: TlsAcceptor::from(Arc::new(config)),
    }
}

/// What the fake BMC saw.
#[derive(Default)]
struct Seen {
    logins: usize,
    logouts: usize,
    keys: Vec<Vec<u8>>,
    credentials: Vec<u8>,
}

#[derive(Clone)]
struct FakeBmc {
    vendor: &'static str,
    seen: Arc<Mutex<Seen>>,
    sessions: Arc<AtomicUsize>,
}

async fn start(fx: &Fixture, vendor: &'static str) -> (u16, FakeBmc) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bmc = FakeBmc {
        vendor,
        seen: Arc::default(),
        sessions: Arc::default(),
    };
    let acceptor = fx.acceptor.clone();
    let server = bmc.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, server) = (acceptor.clone(), server.clone());
            tokio::spawn(async move {
                if let Ok(tls) = acceptor.accept(tcp).await {
                    serve(tls, server).await;
                }
            });
        }
    });
    (port, bmc)
}

fn respond(status: &str, headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

async fn serve(tls: tokio_rustls::server::TlsStream<TcpStream>, bmc: FakeBmc) {
    let mut io = tokio::io::BufReader::new(tls);
    let mut head = Vec::new();
    loop {
        let start = head.len();
        if io.read_until(b'\n', &mut head).await.unwrap_or(0) == 0 {
            return;
        }
        if &head[start..] == b"\r\n" {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let mut words = text.split(' ');
    let (method, path) = (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    );
    let header = |name: &str| {
        text.lines().find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.trim().eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_string())
        })
    };
    let length: usize = header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    io.read_exact(&mut body).await.unwrap();
    let body = String::from_utf8_lossy(&body).to_string();
    let basic = format!(
        "Basic {}",
        base64(format!("{USER}:{PASSWORD}").as_bytes()).as_str()
    );
    let cookie_ok = header("cookie").is_some_and(|c| c.contains(&format!("SID={SID}")));

    let reply = match (method, path) {
        ("GET", "/redfish/v1/") => {
            let root = match bmc.vendor {
                "Supermicro" => r#"{"RedfishVersion":"1.8.0","Oem":{"Supermicro":{}}}"#,
                "Dell" => {
                    r#"{"Vendor":"Dell","Product":"Integrated Dell Remote Access Controller"}"#
                }
                _ => "not json",
            };
            respond("200 OK", "Content-Type: application/json\r\n", root)
        }
        ("GET", p) if p.starts_with("/redfish/v1/Managers") => {
            if header("authorization").as_deref() != Some(basic.as_str()) {
                respond("401 Unauthorized", "", "")
            } else if p == "/redfish/v1/Managers" {
                respond(
                    "200 OK",
                    "",
                    r#"{"Members":[{"@odata.id":"/redfish/v1/Managers/1"}]}"#,
                )
            } else {
                respond(
                    "200 OK",
                    "",
                    r#"{"Model":"ASPEED","FirmwareVersion":"01.73.14"}"#,
                )
            }
        }
        ("POST", "/cgi/login.cgi") => {
            bmc.seen.lock().unwrap().logins += 1;
            let expected = format!(
                "name={}&pwd={}&check=00",
                supermicro_form(USER),
                supermicro_form(PASSWORD)
            );
            if body == expected {
                respond(
                    "200 OK",
                    &format!("Set-Cookie: SID={SID}; path=/\r\n"),
                    "<html>ok</html>",
                )
            } else {
                respond(
                    "200 OK",
                    "Set-Cookie: SID=; path=/\r\n",
                    "<html>login_alert</html>",
                )
            }
        }
        ("GET", "/cgi/url_redirect.cgi?url_name=man_ikvm_html5_bootstrap") if cookie_ok => {
            let page = format!(r#"<input type="hidden" id="entry_value" value={TOKEN}>"#);
            respond("200 OK", "", &page)
        }
        ("GET", "/cgi/logout.cgi") if cookie_ok => {
            bmc.seen.lock().unwrap().logouts += 1;
            respond("200 OK", "", "")
        }
        ("GET", "/") if cookie_ok => {
            let key = header("sec-websocket-key").unwrap();
            let upgrade = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                derive_accept_key(key.as_bytes())
            );
            let mut tls = io.into_inner();
            tls.write_all(upgrade.as_bytes()).await.unwrap();
            let ws = WebSocketStream::from_raw_socket(tls, Role::Server, None).await;
            aten_server(ws, bmc).await;
            return;
        }
        _ => respond("404 Not Found", "", ""),
    };
    let _ = io.get_mut().write_all(&reply).await;
    let _ = io.get_mut().shutdown().await;
}

fn supermicro_form(text: &str) -> String {
    url::form_urlencoded::byte_serialize(base64(text.as_bytes()).as_bytes()).collect()
}

/// The KVM end: an ATEN handshake, one white 8x8 frame, then key events.
async fn aten_server<S: AsyncRead + AsyncWrite + Unpin>(mut ws: WebSocketStream<S>, bmc: FakeBmc) {
    bmc.sessions.fetch_add(1, Ordering::SeqCst);
    let mut buf = Vec::new();
    macro_rules! take {
        ($n:expr) => {{
            while buf.len() < $n {
                match ws.next().await {
                    Some(Ok(Message::Binary(b))) => buf.extend_from_slice(&b),
                    _ => return,
                }
            }
            buf.drain(..$n).collect::<Vec<u8>>()
        }};
    }
    let send = |b: &[u8]| Message::Binary(b.to_vec().into());
    ws.send(send(b"RFB 055.008\n")).await.unwrap();
    assert_eq!(take!(12), b"RFB 055.008\n");
    ws.send(send(&[1, 16])).await.unwrap();
    assert_eq!(take!(1), [16]);
    ws.send(send(&[0x5a; 24])).await.unwrap();
    let hello = take!(49);
    bmc.seen.lock().unwrap().credentials = hello[..48].to_vec();
    assert_eq!(hello[48], 1, "ClientInit follows the credentials");
    ws.send(send(&[0, 0, 0, 0])).await.unwrap();
    let mut init = vec![0, 0, 0, 0];
    init.extend_from_slice(&[0; 16]);
    init.extend_from_slice(&4u32.to_be_bytes());
    init.extend_from_slice(b"smci");
    init.extend_from_slice(&[0; 12]);
    ws.send(send(&init)).await.unwrap();
    assert_eq!(take!(10)[..2], [3, 0], "a full update is asked for first");
    // One white VQ block.
    let frame = [0, 0, 0x01, 0xBC, 0x00, 0x00, 0x20, 0x53];
    ws.send(send(&aten::tests::update(8, 8, 0x57, &frame)))
        .await
        .unwrap();
    loop {
        let message = take!(1)[0];
        match message {
            3 => drop(take!(9)),
            4 => {
                let rest = take!(17);
                let mut event = vec![4];
                event.extend_from_slice(&rest);
                bmc.seen.lock().unwrap().keys.push(event);
            }
            5 => drop(take!(17)),
            0x15 => drop(take!(8)),
            other => panic!("unexpected client message {other}"),
        }
    }
}

fn options(port: u16, dir: &std::path::Path, trust: Trust) -> Options {
    Options {
        host: "127.0.0.1".into(),
        port,
        user: USER.into(),
        trust,
        known_bmcs: Some(dir.join("state/console/known_bmcs")),
    }
}

fn password() -> Zeroizing<String> {
    Zeroizing::new(PASSWORD.to_string())
}

async fn next_frame(bmc: &super::Bmc) -> Vec<Update> {
    let mut seen = Vec::new();
    loop {
        let update = tokio::time::timeout(Duration::from_secs(5), bmc.recv())
            .await
            .expect("an update in time")
            .unwrap();
        let end = matches!(update, Update::FrameEnd);
        seen.push(update);
        if end {
            return seen;
        }
    }
}

#[test]
fn a_supermicro_kvm_shows_its_screen_takes_keys_and_logs_out() {
    rt().block_on(async {
        let fx = fixture();
        let (port, fake) = start(&fx, "Supermicro").await;
        let dir = tempfile::tempdir().unwrap();
        let steps = Mutex::new(Vec::new());
        let bmc = connect(
            &options(port, dir.path(), Trust::FirstUse),
            password(),
            |s| steps.lock().unwrap().push(s.to_string()),
        )
        .await
        .unwrap();
        assert!(!steps.lock().unwrap().is_empty());
        let name = bmc.name().await;
        assert!(
            name.contains("Supermicro ASPEED, firmware 01.73.14"),
            "{name}"
        );
        assert!(!name.contains(TOKEN) && !name.contains(SID));

        let updates = next_frame(&bmc).await;
        assert!(matches!(updates[0], Update::Pushing(true)));
        assert!(matches!(updates[1], Update::Scancodes));
        assert!(updates.iter().any(|u| matches!(
            u,
            Update::Resolution(Screen {
                width: 8,
                height: 8
            })
        )));
        let bgra = updates
            .iter()
            .find_map(|u| match u {
                Update::Bgra(r, b) if r.width == 8 => Some(b.clone()),
                _ => None,
            })
            .expect("a picture");
        assert_eq!(&bgra[..4], &[255, 255, 255, 255]);

        // The token logged the KVM in, truncated to its 24-byte field.
        let credentials = fake.seen.lock().unwrap().credentials.clone();
        assert_eq!(&credentials[..24], &TOKEN.as_bytes()[..24]);
        assert!(credentials[24..].iter().all(|b| *b == 0));

        // Enter, by scancode.
        bmc.send(Input::Key(crate::vnc::Key {
            keysym: 0xff0d,
            down: true,
            scancode: Some(0x1c),
        }))
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while fake.seen.lock().unwrap().keys.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the key never arrived"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            fake.seen.lock().unwrap().keys[0],
            aten::key_event(0x28, true)
        );

        bmc.close().await;
        assert_eq!(fake.seen.lock().unwrap().logouts, 1);

        // The certificate was remembered on first use.
        let known = std::fs::read_to_string(dir.path().join("state/console/known_bmcs")).unwrap();
        assert_eq!(
            known.trim(),
            format!("127.0.0.1:{port} {}", hex_fingerprint(&fx.fingerprint))
        );
    });
}

#[test]
fn a_changed_certificate_is_refused_and_named() {
    rt().block_on(async {
        let fx = fixture();
        let (port, fake) = start(&fx, "Supermicro").await;
        let dir = tempfile::tempdir().unwrap();
        let store = KnownBmcs {
            path: dir.path().join("state/console/known_bmcs"),
        };
        store.add(&format!("127.0.0.1:{port}"), &[7; 32]).unwrap();
        let e = connect(
            &options(port, dir.path(), Trust::FirstUse),
            password(),
            |_| {},
        )
        .await
        .err()
        .expect("refused");
        let text = e.to_string();
        assert!(matches!(e, Error::Changed { .. }), "{text}");
        assert!(text.contains(&hex_fingerprint(&fx.fingerprint)), "{text}");
        assert!(text.contains("known_bmcs"), "{text}");
        assert_eq!(fake.seen.lock().unwrap().logins, 0, "nothing was sent");

        // A pin of another certificate fails too; the right pin and
        // tls_verify = false both work, and neither writes the store.
        let other = tempfile::tempdir().unwrap();
        assert!(
            connect(
                &options(port, other.path(), Trust::Pinned([7; 32])),
                password(),
                |_| {}
            )
            .await
            .is_err()
        );
        for trust in [Trust::Pinned(fx.fingerprint), Trust::Insecure] {
            let bmc = connect(&options(port, other.path(), trust), password(), |_| {})
                .await
                .unwrap();
            bmc.close().await;
        }
        assert!(!other.path().join("state").exists());
    });
}

#[test]
fn a_wrong_password_is_reported_without_secrets() {
    rt().block_on(async {
        let fx = fixture();
        let (port, fake) = start(&fx, "Supermicro").await;
        let dir = tempfile::tempdir().unwrap();
        let wrong = Zeroizing::new("not-the-password".to_string());
        let e = connect(&options(port, dir.path(), Trust::FirstUse), wrong, |_| {})
            .await
            .err()
            .expect("refused");
        assert!(matches!(e, Error::Auth), "{e}");
        let text = format!("{e} {e:?}");
        assert!(!text.contains("not-the-password") && !text.contains(PASSWORD));
        assert_eq!(fake.sessions.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn other_vendors_are_refused_by_name() {
    rt().block_on(async {
        let fx = fixture();
        let dir = tempfile::tempdir().unwrap();
        let (port, fake) = start(&fx, "Dell").await;
        let e = connect(
            &options(port, dir.path(), Trust::Insecure),
            password(),
            |_| {},
        )
        .await
        .err()
        .expect("refused");
        let text = e.to_string();
        assert!(text.contains("unsupported BMC from Dell"), "{text}");
        assert_eq!(fake.seen.lock().unwrap().logins, 0);

        let (port, _) = start(&fx, "none").await;
        let e = connect(
            &options(port, dir.path(), Trust::Insecure),
            password(),
            |_| {},
        )
        .await
        .err()
        .expect("refused");
        assert!(e.to_string().contains("no Redfish"), "{e}");
    });
}

#[test]
fn base64_matches_the_standard() {
    for (plain, encoded) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("ADMIN:pw", "QURNSU46cHc="),
    ] {
        assert_eq!(base64(plain.as_bytes()).as_str(), encoded);
    }
}
