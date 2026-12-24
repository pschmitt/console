//! RDP transport for the terminal viewer.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ironrdp::connector::connection_activation::ConnectionActivationState;
use ironrdp::connector::{self, ClientConnector, Credentials};
use ironrdp::core::WriteBuf;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp::pdu::geometry::{InclusiveRectangle, Rectangle};
use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp::pdu::input::mouse::{MousePdu, PointerFlags};
use ironrdp::pdu::rdp::capability_sets::{
    MajorPlatformType, RailSupportLevel, client_codecs_capabilities,
};
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::{FramedWrite, TokioFramed};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::{TlsConnector, client::TlsStream, rustls::pki_types::ServerName};
use tracing::instrument::WithSubscriber;
use x509_cert::der::Decode;

use crate::config::RdpEndpoint;
use crate::vnc::api::{ResizeStatus, ScreenInfo};
use crate::vnc::keymap::Layout;
use crate::vnc::{Backend, Input, Key, Pointer, Rect, ScreenLayout, Update};

mod clipboard;
mod display;
use clipboard::Clipboard;
use display::{DisplayControl, display_limit, resize_dimensions, resize_frame};

type Wire = TokioFramed<TlsStream<TcpStream>>;

pub(crate) struct Rdp {
    size: (u16, u16),
    input: mpsc::Sender<Input>,
    output: Mutex<mpsc::Receiver<Result<Update>>>,
    task: JoinHandle<()>,
}

impl Drop for Rdp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Backend for Rdp {
    async fn recv(&self) -> Result<Update> {
        self.output
            .lock()
            .await
            .recv()
            .await
            .context("RDP session ended")?
    }

    async fn send(&self, input: Input) -> Result<()> {
        if matches!(
            input,
            Input::Key(_) | Input::Pointer(_) | Input::Clipboard(_) | Input::Resize { .. }
        ) {
            self.input.send(input).await.context("RDP session ended")?;
        }
        Ok(())
    }

    async fn resolution(&self) -> (u16, u16) {
        self.size
    }

    async fn name(&self) -> String {
        "RDP".into()
    }

    async fn close(&self) {
        self.task.abort();
    }
}

pub(crate) async fn connect(
    target: &RdpEndpoint,
    username: Option<&str>,
    password: Option<&str>,
    keymap: Option<Layout>,
    allow_clipboard: bool,
) -> Result<Rdp> {
    let username = username.context("an RDP console needs a username")?;
    let password = password.context("set password_file or password_command for RDP")?;
    let (domain, username) = username
        .split_once('\\')
        .map_or((None, username), |(domain, name)| {
            (Some(domain.to_owned()), name)
        });
    let config = connector_config(username, password, domain, keymap);
    let clipboard = (target.clipboard && allow_clipboard).then(Clipboard::default);
    let (result, wire) = tokio::time::timeout(
        Duration::from_secs(30),
        establish(target, config, clipboard.as_ref())
            .with_subscriber(tracing::subscriber::NoSubscriber::default()),
    )
    .await
    .context("RDP connection timed out")??;
    let size = (result.desktop_size.width, result.desktop_size.height);
    check_size(size)?;

    let (input, commands) = mpsc::channel(64);
    let (output, updates) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        if let Err(error) = run(wire, result, commands, &output, clipboard)
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await
        {
            let _ = output.send(Err(error)).await;
        }
    });
    Ok(Rdp {
        size,
        input,
        output: Mutex::new(updates),
        task,
    })
}

fn connector_config(
    username: &str,
    password: &str,
    domain: Option<String>,
    keymap: Option<Layout>,
) -> connector::Config {
    connector::Config {
        desktop_size: connector::DesktopSize {
            width: 1280,
            height: 800,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        // Never fall back to unencrypted Standard RDP Security.
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: username.into(),
            password: password.into(),
        },
        domain,
        client_build: 0,
        client_name: "console".into(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: match keymap.unwrap_or_else(Layout::detect) {
            Layout::De => 0x407,
            Layout::Us => 0x409,
        },
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        // Without codecs IronRDP only advertises plain bitmap updates.
        bitmap: Some(connector::BitmapConfig {
            lossy_compression: false,
            color_depth: 32,
            codecs: client_codecs_capabilities(&[]).expect("the default codecs are valid"),
            drawing_orders: false,
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".into(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: true,
        #[expect(deprecated, reason = "the field has to be set")]
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: Some(connector::AudioPlaybackMode::Disabled),
        performance_flags: Default::default(),
        license_cache: None,
        timezone_info: Default::default(),
        dynamic_time_zone: None,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: RdpVersion::V5_PLUS,
    }
}

struct NoKdc;

impl ironrdp_tokio::NetworkClient for NoKdc {
    async fn send(
        &mut self,
        _: &connector::sspi::generator::NetworkRequest,
    ) -> connector::ConnectorResult<Vec<u8>> {
        Err(connector::general_err!("RDP Kerberos is unavailable"))
    }
}

async fn establish(
    target: &RdpEndpoint,
    config: connector::Config,
    clipboard: Option<&Clipboard>,
) -> Result<(connector::ConnectionResult, Wire)> {
    let tls = crate::pikvm::desktop_tls_config(target.fingerprint, target.ca_file.as_deref())?;
    let socket = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .context("cannot connect to RDP server")?;
    socket.set_nodelay(true)?;
    let mut connector = ClientConnector::new(config, socket.local_addr()?);
    connector.attach_static_channel(
        DrdynvcClient::new().with_dynamic_channel(DisplayControl::default()),
    );
    if let Some(clipboard) = clipboard {
        connector.attach_static_channel(clipboard.channel());
    }
    let mut framed = TokioFramed::new(socket);
    let upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|_| anyhow::anyhow!("RDP security negotiation failed"))?;
    let (socket, leftover) = framed.into_inner();
    if !leftover.is_empty() {
        bail!("unexpected data before RDP TLS handshake");
    }
    let server_name =
        ServerName::try_from(target.host.clone()).context("invalid RDP certificate name")?;
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(server_name, socket)
        .await
        .context("RDP TLS handshake failed")?;
    let leaf = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .context("RDP server did not present a certificate")?;
    let cert =
        x509_cert::Certificate::from_der(leaf.as_ref()).context("invalid RDP certificate")?;
    let key = cert
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .context("invalid RDP certificate public key")?
        .to_vec();
    let upgraded = ironrdp_tokio::mark_as_upgraded(upgrade, &mut connector);
    let mut wire = TokioFramed::new(stream);
    let result = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut wire,
        &mut NoKdc,
        target.host.clone().into(),
        key,
        None,
    )
    .await
    .and_then(connector::ConnectionOutcome::into_connected)
    .map_err(|_| anyhow::anyhow!("RDP authentication or session setup failed"))?;
    Ok((result, wire))
}

fn check_size((width, height): (u16, u16)) -> Result<()> {
    if width == 0
        || height == 0
        || usize::from(width) * usize::from(height) > crate::viewer::session::PIXEL_LIMIT / 4
    {
        bail!("RDP framebuffer size exceeds the viewer limit");
    }
    Ok(())
}

async fn run(
    wire: Wire,
    result: connector::ConnectionResult,
    mut commands: mpsc::Receiver<Input>,
    updates: &mpsc::Sender<Result<Update>>,
    mut clipboard: Option<Clipboard>,
) -> Result<()> {
    let (mut reader, mut writer) = ironrdp_tokio::split_tokio_framed(wire);
    let mut image = DecodedImage::new(
        PixelFormat::BgrA32,
        result.desktop_size.width,
        result.desktop_size.height,
    );
    let activation_factory = result.activation_factory;
    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    updates.send(Ok(Update::Pushing(true))).await?;
    updates.send(Ok(Update::Scancodes)).await?;
    // The viewer allocates its framebuffer from this event, before any damage.
    updates
        .send(Ok(Update::Resolution(
            (image.width(), image.height()).into(),
        )))
        .await?;

    let mut buttons = 0;
    let mut layout_announced = false;
    let mut requested = None;
    loop {
        let outputs = tokio::select! {
            frame = reader.read_pdu() => {
                let (action, payload) = frame.context("RDP connection closed")?;
                // Server bandwidth measurements need the arrival time.
                stage.process(&mut image, action, &payload, reader.last_read_at())
            }
            input = commands.recv() => {
                let Some(input) = input else { return Ok(()) };
                let events = match input {
                    Input::Key(key) => key_events(key),
                    Input::Pointer(pointer) => pointer_events(pointer, &mut buttons),
                    Input::Clipboard(text) => {
                        if let Some(clipboard) = &mut clipboard {
                            clipboard.queue(text);
                        }
                        Vec::new()
                    }
                    Input::Resize { width, height, .. } => {
                        if let Some((channel, limit)) = display_limit(&mut stage)
                            && let Some(size) = resize_dimensions(width, height, limit)
                            && size != (image.width(), image.height()) && requested != Some(size)
                        {
                            let frame = resize_frame(&mut stage, channel, size)?;
                            writer.write_all(&frame).await?;
                            requested = Some(size);
                        }
                        Vec::new()
                    }
                    _ => continue,
                };
                if events.is_empty() {
                    Ok(Vec::new())
                } else {
                    stage.process_fastpath_input(&mut image, &events)
                }
            }
        }
        .map_err(|_| anyhow::anyhow!("invalid RDP session message"))?;
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => writer.write_all(&frame).await?,
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    updates.send(Ok(pixels(&image, rect)?)).await?;
                }
                ActiveStageOutput::Terminate(_) => return Ok(()),
                ActiveStageOutput::DeactivateAll => {
                    let mut activation = activation_factory.create();
                    let mut buffer = WriteBuf::new();
                    let (desktop_size, share_id, chunk_size, server_pointer, software_pointer) =
                        tokio::time::timeout(Duration::from_secs(30), async {
                            loop {
                                let written = ironrdp_tokio::single_sequence_step_read(
                                    &mut reader,
                                    &mut activation,
                                    &mut buffer,
                                )
                                .await
                                .map_err(|_| anyhow::anyhow!("RDP session reactivation failed"))?;
                                if written.size().is_some() {
                                    writer.write_all(buffer.filled()).await?;
                                }
                                if let ConnectionActivationState::Finalized {
                                    desktop_size,
                                    share_id,
                                    static_channel_chunk_size,
                                    enable_server_pointer,
                                    pointer_software_rendering,
                                    ..
                                } = activation.connection_activation_state()
                                {
                                    break Ok::<_, anyhow::Error>((
                                        desktop_size,
                                        share_id,
                                        static_channel_chunk_size,
                                        enable_server_pointer,
                                        pointer_software_rendering,
                                    ));
                                }
                            }
                        })
                        .await
                        .context("RDP session reactivation timed out")??;
                    let size = (desktop_size.width, desktop_size.height);
                    check_size(size)?;
                    image = DecodedImage::new(PixelFormat::BgrA32, size.0, size.1);
                    if !stage.reactivate(
                        activation.io_channel_id(),
                        activation.user_channel_id(),
                        share_id,
                        server_pointer,
                        software_pointer,
                        chunk_size,
                    ) {
                        bail!("RDP session reactivation failed");
                    }
                    updates.send(Ok(Update::Resolution(size.into()))).await?;
                    if layout_announced {
                        let matched = requested.take() == Some(size);
                        updates.send(Ok(screen_layout(size, matched))).await?;
                    }
                }
                _ => {}
            }
        }
        if !layout_announced && display_limit(&mut stage).is_some() {
            layout_announced = true;
            updates
                .send(Ok(screen_layout((image.width(), image.height()), false)))
                .await?;
        }
        if let Some(clipboard) = &mut clipboard {
            let changes = clipboard
                .flush(&mut stage)
                .map_err(|_| anyhow::anyhow!("RDP clipboard exchange failed"))?;
            for frame in changes.frames {
                writer.write_all(&frame).await?;
            }
            if let Some(text) = changes.text {
                updates.send(Ok(Update::Clipboard(text))).await?;
            }
            if changes.paste {
                let events = [
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1d),
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x2f),
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x2f),
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1d),
                ];
                for output in stage
                    .process_fastpath_input(&mut image, &events)
                    .map_err(|_| anyhow::anyhow!("cannot paste into RDP desktop"))?
                {
                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                        writer.write_all(&frame).await?;
                    }
                }
            }
        }
    }
}

fn screen_layout(size: (u16, u16), requested: bool) -> Update {
    Update::Layout(ScreenLayout {
        screen: size.into(),
        screens: vec![ScreenInfo {
            id: 0,
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
            flags: 0,
        }],
        reason: u16::from(requested),
        status: ResizeStatus::Success,
    })
}

fn pixels(image: &DecodedImage, rect: InclusiveRectangle) -> Result<Update> {
    if rect.right >= image.width()
        || rect.bottom >= image.height()
        || rect.left > rect.right
        || rect.top > rect.bottom
    {
        bail!("invalid RDP framebuffer rectangle");
    }
    let width = rect.width();
    let height = rect.height();
    let row_bytes = usize::from(width) * 4;
    let mut data = Vec::with_capacity(row_bytes * usize::from(height));
    let start_x = usize::from(rect.left) * 4;
    for y in rect.top..=rect.bottom {
        let start = usize::from(y) * image.stride() + start_x;
        data.extend_from_slice(&image.data()[start..start + row_bytes]);
    }
    Ok(Update::Bgra(
        Rect {
            x: rect.left,
            y: rect.top,
            width,
            height,
        },
        data,
    ))
}

fn key_events(key: Key) -> Vec<FastPathInputEvent> {
    let flags = if key.down {
        KeyboardFlags::empty()
    } else {
        KeyboardFlags::RELEASE
    };
    if let Some(code) = key.scancode {
        let extended = if code & 0x80 != 0 {
            KeyboardFlags::EXTENDED
        } else {
            KeyboardFlags::empty()
        };
        return vec![FastPathInputEvent::KeyboardEvent(
            flags | extended,
            (code & 0x7f) as u8,
        )];
    }
    let symbol = match key.keysym {
        0x20..=0x7e | 0xa0..=0xff => key.keysym,
        0x0100_0100..=0x0110_ffff => key.keysym & 0x00ff_ffff,
        _ => return Vec::new(),
    };
    char::from_u32(symbol).map_or_else(Vec::new, |c| {
        c.encode_utf16(&mut [0; 2])
            .iter()
            .map(|unit| FastPathInputEvent::UnicodeKeyboardEvent(flags, *unit))
            .collect()
    })
}

fn pointer_events(pointer: Pointer, previous: &mut u8) -> Vec<FastPathInputEvent> {
    let event = |flags, wheel| {
        FastPathInputEvent::MouseEvent(MousePdu {
            flags,
            number_of_wheel_rotation_units: wheel,
            x_position: pointer.x,
            y_position: pointer.y,
        })
    };
    let mut events = vec![event(PointerFlags::MOVE, 0)];
    let changed = *previous ^ pointer.buttons;
    for (bit, flag) in [
        (1, PointerFlags::LEFT_BUTTON),
        (2, PointerFlags::MIDDLE_BUTTON_OR_WHEEL),
        (4, PointerFlags::RIGHT_BUTTON),
    ] {
        if changed & bit != 0 {
            let down = if pointer.buttons & bit != 0 {
                PointerFlags::DOWN
            } else {
                PointerFlags::empty()
            };
            events.push(event(flag | down, 0));
        }
    }
    for (bit, flag, delta) in [
        (8, PointerFlags::VERTICAL_WHEEL, 120),
        (16, PointerFlags::VERTICAL_WHEEL, -120),
        (32, PointerFlags::HORIZONTAL_WHEEL, -120),
        (64, PointerFlags::HORIZONTAL_WHEEL, 120),
    ] {
        if changed & pointer.buttons & bit != 0 {
            events.push(event(flag, delta));
        }
    }
    *previous = pointer.buttons;
    events
}

#[cfg(test)]
mod tests;
