use super::*;
use ironrdp::acceptor::{self, Acceptor, BeginResult};
use ironrdp::core::{decode, encode_vec};
use ironrdp::pdu::bitmap::{BitmapData, BitmapUpdateData, Compression};
use ironrdp::pdu::fast_path::{
    EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode,
};
use ironrdp::pdu::input::fast_path::FastPathInput;
use ironrdp::pdu::nego::SecurityProtocol;
use ironrdp::pdu::rdp::capability_sets::{Bitmap, BitmapDrawingFlags, CapabilitySet};
use ironrdp::pdu::rdp::client_info::Credentials as ServerCredentials;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};

const USER: &str = "operator";
const PASSWORD: &str = "fixture-only";

#[tokio::test]
async fn tls_desktop_paints_and_accepts_input() -> Result<()> {
    roundtrip(SecurityProtocol::SSL).await
}

#[tokio::test]
async fn nla_desktop_paints_and_accepts_input() -> Result<()> {
    roundtrip(SecurityProtocol::HYBRID).await
}

async fn roundtrip(protocol: SecurityProtocol) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        let public_key = key.signing_key.public_key_raw().to_owned();
        let fingerprint = Sha256::digest(key.cert.der().as_ref()).into();
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let tls = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(
                vec![key.cert.der().clone()],
                PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()).into(),
            )?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = RdpEndpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr()?.port(),
            fingerprint: Some(fingerprint),
            ca_file: None,
        };
        let server = tokio::spawn(fixture(
            listener,
            TlsAcceptor::from(Arc::new(tls)),
            protocol,
            public_key,
        ));
        let rdp = connect(&target, Some(USER), Some(PASSWORD), Some(Layout::De)).await?;
        assert_eq!(rdp.resolution().await, (640, 480));
        assert!(matches!(rdp.recv().await?, Update::Pushing(true)));
        assert!(matches!(rdp.recv().await?, Update::Scancodes));
        let Update::Bgra(rect, data) = rdp.recv().await? else {
            bail!("expected RDP graphics");
        };
        assert_eq!(
            rect,
            Rect {
                x: 2,
                y: 3,
                width: 4,
                height: 1
            }
        );
        assert_eq!(data.len(), 16);
        assert_eq!(&data[..3], &[17, 34, 51]);

        rdp.send(Input::Key(Key {
            keysym: 0xff51,
            down: true,
            scancode: Some(0xcb),
        }))
        .await?;
        rdp.send(Input::Pointer(Pointer {
            x: 32,
            y: 41,
            buttons: 1,
        }))
        .await?;
        server.await??;
        Ok(())
    })
    .await?
}

async fn fixture(
    listener: TcpListener,
    tls: TlsAcceptor,
    protocol: SecurityProtocol,
    public_key: Vec<u8>,
) -> Result<()> {
    let (socket, _) = listener.accept().await?;
    let size = connector::DesktopSize {
        width: 640,
        height: 480,
    };
    let bitmap = CapabilitySet::Bitmap(Bitmap {
        pref_bits_per_pix: 32,
        desktop_width: size.width,
        desktop_height: size.height,
        desktop_resize_flag: false,
        drawing_flags: BitmapDrawingFlags::empty(),
    });
    let credentials = ServerCredentials {
        username: USER.into(),
        password: PASSWORD.into(),
        domain: None,
    };
    let mut server = Acceptor::new(protocol, size, vec![bitmap], Some(credentials));
    let BeginResult::ShouldUpgrade(socket) =
        acceptor::accept_begin(TokioFramed::new(socket), &mut server).await?
    else {
        bail!("fixture client failed to negotiate TLS");
    };
    let mut wire = TokioFramed::new(tls.accept(socket).await?);
    server.mark_security_upgrade_as_done();
    acceptor::accept_credssp(
        &mut wire,
        &mut server,
        &mut NoKdc,
        "console".into(),
        public_key,
        None,
    )
    .await?;
    let (mut wire, client) = acceptor::accept_finalize(wire, &mut server).await?;
    assert_eq!(client.keyboard_layout, 0x407);
    assert_eq!(
        client.credentials.is_some(),
        protocol == SecurityProtocol::SSL
    );

    let bitmap = encode_vec(&BitmapUpdateData {
        rectangles: vec![BitmapData {
            rectangle: InclusiveRectangle {
                left: 2,
                top: 3,
                right: 5,
                bottom: 3,
            },
            width: 4,
            height: 1,
            bits_per_pixel: 32,
            compression_flags: Compression::empty(),
            compressed_data_header: None,
            bitmap_data: &[17, 34, 51, 255].repeat(4),
        }],
    })?;
    let update = encode_vec(&FastPathUpdatePdu {
        fragmentation: Fragmentation::Single,
        update_code: UpdateCode::Bitmap,
        compression_flags: None,
        compression_type: None,
        data: &bitmap,
    })?;
    let mut frame = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), update.len()))?;
    frame.extend(update);
    wire.write_all(&frame).await?;
    let (_, payload) = wire.read_pdu().await?;
    let input = decode::<FastPathInput>(&payload)?;
    assert_eq!(
        input.input_events(),
        [FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::EXTENDED,
            0x4b
        )],
    );
    let (_, payload) = wire.read_pdu().await?;
    let input = decode::<FastPathInput>(&payload)?;
    assert!(matches!(
        input.input_events(),
        [FastPathInputEvent::MouseEvent(_), FastPathInputEvent::MouseEvent(MousePdu {
            flags,
            x_position: 32,
            y_position: 41,
            ..
        })] if *flags == PointerFlags::LEFT_BUTTON | PointerFlags::DOWN
    ));
    Ok(())
}
