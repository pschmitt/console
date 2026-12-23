use super::*;
use crate::rdp::clipboard::Event as ClipboardEvent;
use ironrdp::acceptor::{self, Acceptor, BeginResult};
use ironrdp::cliprdr::CliprdrServer;
use ironrdp::cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, OwnedFormatDataResponse};
use ironrdp::core::{decode, encode_vec};
use ironrdp::displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp::displaycontrol::server::{DisplayControlHandler, DisplayControlServer};
use ironrdp::dvc::DrdynvcServer;
use ironrdp::pdu::bitmap::{BitmapData, BitmapUpdateData, Compression};
use ironrdp::pdu::fast_path::{
    EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode,
};
use ironrdp::pdu::input::fast_path::FastPathInput;
use ironrdp::pdu::nego::SecurityProtocol;
use ironrdp::pdu::rdp::capability_sets::{Bitmap, BitmapDrawingFlags, CapabilitySet};
use ironrdp::pdu::rdp::client_info::Credentials as ServerCredentials;
use ironrdp::pdu::rdp::headers::{ServerDeactivateAll, ShareControlHeader, ShareControlPdu};
use ironrdp::pdu::{
    Action,
    mcs::{McsMessage, SendDataIndication},
    x224::X224,
};
use ironrdp::svc::server_encode_svc_messages;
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
        #[allow(deprecated)]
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
            clipboard: protocol == SecurityProtocol::SSL,
        };
        let server = tokio::spawn(fixture(
            listener,
            TlsAcceptor::from(Arc::new(tls)),
            protocol,
            public_key,
        ));
        let client = async {
            let rdp = connect(&target, Some(USER), Some(PASSWORD), Some(Layout::De), true).await?;
            assert_eq!(rdp.resolution().await, (640, 480));
            assert!(matches!(rdp.recv().await?, Update::Pushing(true)));
            assert!(matches!(rdp.recv().await?, Update::Scancodes));
            let Update::Resolution(screen) = rdp.recv().await? else {
                bail!("RDP must announce its desktop size before sending pixels");
            };
            assert_eq!(screen, (640, 480).into());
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
            if target.clipboard {
                let (mut layout, mut text) = (false, false);
                while !(layout && text) {
                    match rdp.recv().await? {
                        Update::Layout(value) => {
                            assert_eq!(value.screen, (640, 480).into());
                            layout = true;
                        }
                        Update::Clipboard(value) => {
                            assert_eq!(value, "remote é\nsecond line");
                            text = true;
                        }
                        _ => {}
                    }
                }
                rdp.send(Input::Resize {
                    width: 801,
                    height: 600,
                    screens: Vec::new(),
                })
                .await?;
                rdp.send(Input::Clipboard("local 日本語\nsecond line".into()))
                    .await?;
                loop {
                    if let Update::Resolution(screen) = rdp.recv().await? {
                        assert_eq!(screen, (800, 600).into());
                        break;
                    }
                }
            }
            Ok::<_, anyhow::Error>(rdp)
        };
        tokio::try_join!(client, async { server.await? })?;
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
    let clipboard = Clipboard::default();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    if protocol == SecurityProtocol::SSL {
        server.attach_static_channel(clipboard.server_channel());
        server.attach_static_channel(DrdynvcServer::new().with_dynamic_channel(
            DisplayControlServer::new(Box::new(ResizeCapture(resize_tx))),
        ));
    }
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
    if protocol == SecurityProtocol::SSL {
        let (mut wire, client) = test_channels(wire, client, clipboard, resize_rx).await?;
        let deactivate = encode_vec(&ShareControlHeader {
            share_id: 0,
            pdu_source: client.io_channel_id,
            share_control_pdu: ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll),
        })?;
        wire.write_all(&encode_vec(&X224(SendDataIndication {
            initiator_id: client.user_channel_id,
            channel_id: client.io_channel_id,
            user_data: deactivate.into(),
        }))?)
        .await?;
        let mut server = Acceptor::new_deactivation_reactivation(
            server,
            client.static_channels,
            connector::DesktopSize {
                width: 800,
                height: 600,
            },
        )?;
        let (_, reactivated) = acceptor::accept_finalize(wire, &mut server).await?;
        assert!(reactivated.reactivation);
    }
    Ok(())
}

struct ResizeCapture(mpsc::UnboundedSender<DisplayControlMonitorLayout>);

impl DisplayControlHandler for ResizeCapture {
    fn monitor_layout(&self, layout: DisplayControlMonitorLayout) {
        self.0.send(layout).unwrap();
    }
}

async fn test_channels(
    mut wire: TokioFramed<tokio_rustls::server::TlsStream<TcpStream>>,
    mut client: acceptor::AcceptorResult,
    clipboard: Clipboard,
    mut resize: mpsc::UnboundedReceiver<DisplayControlMonitorLayout>,
) -> Result<(
    TokioFramed<tokio_rustls::server::TlsStream<TcpStream>>,
    acceptor::AcceptorResult,
)> {
    let text = ClipboardFormatId::CF_UNICODETEXT;
    for (_, channel, id) in client.static_channels.iter_mut() {
        if let Some(id) = id {
            let frame = server_encode_svc_messages(channel.start()?, id, client.user_channel_id)?;
            wire.write_all(&frame).await?;
        }
    }
    let clipboard_id = client
        .static_channels
        .get_channel_id_by_type::<CliprdrServer>()
        .unwrap();
    let mut offered = false;
    let (mut pasted, mut resized, mut received) = (false, false, false);
    while !(pasted && resized && received) {
        let (action, frame) = wire.read_pdu().await?;
        if action == Action::FastPath {
            let input = decode::<FastPathInput>(&frame)?;
            assert!(
                input
                    .input_events()
                    .contains(&FastPathInputEvent::KeyboardEvent(
                        KeyboardFlags::empty(),
                        0x2f
                    ))
            );
            pasted = true;
            continue;
        }
        let X224(McsMessage::SendDataRequest(data)) = decode::<X224<McsMessage<'_>>>(&frame)?
        else {
            continue;
        };
        let Some(channel) = client
            .static_channels
            .get_by_channel_id_mut(data.channel_id)
        else {
            continue;
        };
        let responses = channel.process(&data.user_data)?;
        let response =
            server_encode_svc_messages(responses, data.channel_id, client.user_channel_id)?;
        wire.write_all(&response).await?;
        if let Ok(size) = resize.try_recv() {
            assert_eq!(
                size,
                DisplayControlMonitorLayout::new_single_primary_monitor(800, 600, None, None)?
            );
            resized = true;
        }
        let Some(channel) = channel.channel_processor_downcast_mut::<CliprdrServer>() else {
            continue;
        };
        for event in clipboard.take_events() {
            let messages = match event {
                ClipboardEvent::RemoteFormats(false) if !offered => {
                    offered = true;
                    channel.initiate_copy(&[ClipboardFormat::new(text)])?
                }
                ClipboardEvent::RemoteFormats(true) => channel.initiate_paste(text)?,
                ClipboardEvent::Request(id) => {
                    assert_eq!(id, text);
                    let data: Vec<u8> = "remote é\r\nsecond line"
                        .encode_utf16()
                        .chain([0])
                        .flat_map(u16::to_le_bytes)
                        .collect();
                    channel.submit_format_data(OwnedFormatDataResponse::new_data(data))?
                }
                ClipboardEvent::Response(value) => {
                    assert_eq!(value.as_deref(), Some("local 日本語\nsecond line"));
                    received = true;
                    continue;
                }
                _ => continue,
            };
            let frame =
                server_encode_svc_messages(messages.into(), clipboard_id, client.user_channel_id)?;
            wire.write_all(&frame).await?;
        }
    }
    Ok((wire, client))
}
