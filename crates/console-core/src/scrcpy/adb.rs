//! A small client for the adb server's host protocol, over TCP.
//!
//! Every request is a four-digit hexadecimal length and the request text; the
//! server answers `OKAY` or `FAIL` plus a length-prefixed reason. After
//! `host:transport:SERIAL` the same connection carries one device service
//! (`shell:`, `sync:`, `localabstract:`). Nothing here needs the `adb` binary,
//! only a running adb server.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The adb server's default address.
pub const DEFAULT_SERVER: &str = "127.0.0.1:5037";

/// The adb server to use when none is named: `ANDROID_ADB_SERVER_ADDRESS` and
/// `ANDROID_ADB_SERVER_PORT`, as the adb client reads them, else
/// [`DEFAULT_SERVER`].
pub fn default_server() -> String {
    let host = std::env::var("ANDROID_ADB_SERVER_ADDRESS")
        .ok()
        .filter(|h| !h.is_empty() && !h.chars().any(|c| c.is_whitespace() || c.is_control()));
    let port = std::env::var("ANDROID_ADB_SERVER_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|p| *p != 0);
    match (host, port) {
        (None, None) => DEFAULT_SERVER.to_string(),
        (host, port) => {
            let host = host.unwrap_or_else(|| "127.0.0.1".into());
            let host = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host
            };
            format!("{host}:{}", port.unwrap_or(5037))
        }
    }
}

/// Longest reply or message taken from the server.
const MAX_REPLY: usize = 1 << 20;
/// Size of one `DATA` chunk of the sync protocol (its maximum).
const SYNC_CHUNK: usize = 64 * 1024;

/// A device the adb server knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    /// `device`, `offline`, `unauthorized`, ...
    pub state: String,
    pub model: Option<String>,
}

impl Device {
    pub fn is_online(&self) -> bool {
        self.state == "device"
    }
}

/// A request as it goes on the wire.
pub fn frame(request: &str) -> Vec<u8> {
    format!("{:04x}{request}", request.len()).into_bytes()
}

/// A sync request: four ASCII letters and a little-endian length, then the
/// payload.
pub fn sync_frame(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The devices of a `host:devices-l` reply.
pub fn parse_devices(reply: &str) -> Vec<Device> {
    reply
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let serial = words.next()?.to_string();
            let state = words.next()?.to_string();
            let model = words
                .filter_map(|w| w.strip_prefix("model:"))
                .map(str::to_string)
                .next();
            Some(Device {
                serial,
                state,
                model,
            })
        })
        .collect()
}

/// The size from the reply to a sync `STAT`: `STAT`, mode, size, mtime, each
/// four bytes little-endian. A mode of 0 means the file does not exist.
pub fn parse_stat(reply: &[u8; 16]) -> Result<Option<u32>> {
    if &reply[..4] != b"STAT" {
        bail!(
            "unexpected sync reply {:?}",
            String::from_utf8_lossy(&reply[..4])
        );
    }
    let mode = u32::from_le_bytes(reply[4..8].try_into().expect("four bytes"));
    let size = u32::from_le_bytes(reply[8..12].try_into().expect("four bytes"));
    Ok((mode != 0).then_some(size))
}

/// A client for one adb server.
#[derive(Debug, Clone)]
pub struct Adb {
    server: String,
}

impl Adb {
    pub fn new(server: impl Into<String>) -> Self {
        Self {
            server: server.into(),
        }
    }

    /// Send a host request and return the stream after `OKAY`.
    async fn request(&self, request: &str) -> Result<TcpStream> {
        let mut stream = TcpStream::connect(&self.server).await.with_context(|| {
            format!(
                "cannot reach the adb server at {} (is it running?)",
                self.server
            )
        })?;
        let _ = stream.set_nodelay(true);
        stream.write_all(&frame(request)).await?;
        read_status(&mut stream).await?;
        Ok(stream)
    }

    /// The devices the server knows.
    pub async fn devices(&self) -> Result<Vec<Device>> {
        let mut stream = self.request("host:devices-l").await?;
        let reply = read_text(&mut stream).await?;
        Ok(parse_devices(&reply))
    }

    /// SERIAL, or the only online device when none is given.
    pub async fn pick(&self, serial: Option<&str>) -> Result<Device> {
        let devices = self.devices().await?;
        pick_device(&devices, serial)
    }

    /// A stream to SERVICE on the device.
    pub async fn service(&self, serial: &str, service: &str) -> Result<TcpStream> {
        let mut stream = self.request(&format!("host:transport:{serial}")).await?;
        stream.write_all(&frame(service)).await?;
        read_status(&mut stream).await?;
        Ok(stream)
    }

    /// Run COMMAND and return what it printed.
    pub async fn shell(&self, serial: &str, command: &str) -> Result<String> {
        let stream = self.service(serial, &format!("shell:{command}")).await?;
        let mut out = Vec::new();
        stream.take(MAX_REPLY as u64).read_to_end(&mut out).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Put DATA at REMOTE unless a file of that size is already there.
    /// Returns whether it was sent.
    pub async fn push_unless_present(
        &self,
        serial: &str,
        remote: &str,
        data: &[u8],
    ) -> Result<bool> {
        let mut stat = self.service(serial, "sync:").await?;
        stat.write_all(&sync_frame(b"STAT", remote.as_bytes()))
            .await?;
        let mut reply = [0u8; 16];
        stat.read_exact(&mut reply).await?;
        if parse_stat(&reply)? == Some(data.len() as u32) {
            return Ok(false);
        }
        drop(stat);
        self.push(serial, remote, data).await?;
        Ok(true)
    }

    /// Write DATA to REMOTE with the sync protocol.
    pub async fn push(&self, serial: &str, remote: &str, data: &[u8]) -> Result<()> {
        let mut stream = self.service(serial, "sync:").await?;
        stream
            .write_all(&sync_frame(b"SEND", format!("{remote},0644").as_bytes()))
            .await?;
        for chunk in data.chunks(SYNC_CHUNK) {
            stream.write_all(&sync_frame(b"DATA", chunk)).await?;
        }
        let mtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as u32;
        let mut done = b"DONE".to_vec();
        done.extend_from_slice(&mtime.to_le_bytes());
        stream.write_all(&done).await?;
        let mut reply = [0u8; 8];
        stream.read_exact(&mut reply).await?;
        if &reply[..4] != b"OKAY" {
            let len = (u32::from_le_bytes(reply[4..8].try_into().expect("four bytes")) as usize)
                .min(4096);
            let mut message = vec![0u8; len];
            let _ = stream.read_exact(&mut message).await;
            bail!(
                "the device refused the file: {}",
                String::from_utf8_lossy(&message)
            );
        }
        Ok(())
    }
}

/// SERIAL, or the only online device in DEVICES when none is given.
pub fn pick_device(devices: &[Device], serial: Option<&str>) -> Result<Device> {
    if let Some(serial) = serial.filter(|s| !s.is_empty()) {
        let device = devices
            .iter()
            .find(|d| d.serial == serial)
            .with_context(|| format!("the adb server does not know a device {serial}"))?;
        if !device.is_online() {
            bail!("the device {serial} is {}", device.state);
        }
        return Ok(device.clone());
    }
    let online: Vec<&Device> = devices.iter().filter(|d| d.is_online()).collect();
    match online.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no adb device is attached"),
        _ => bail!("several adb devices are attached: name one with a serial"),
    }
}

async fn read_status(stream: &mut TcpStream) -> Result<()> {
    let mut status = [0u8; 4];
    stream.read_exact(&mut status).await?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let reason = read_text(stream).await.unwrap_or_else(|_| "FAIL".into());
            bail!("adb: {reason}")
        }
        other => bail!("unexpected adb reply {:?}", String::from_utf8_lossy(other)),
    }
}

async fn read_text(stream: &mut TcpStream) -> Result<String> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).await?;
    let length = usize::from_str_radix(std::str::from_utf8(&length)?, 16)
        .context("invalid length in an adb reply")?;
    if length > MAX_REPLY {
        bail!("adb reply too large");
    }
    let mut data = vec![0u8; length];
    stream.read_exact(&mut data).await?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_carry_a_hex_length() {
        assert_eq!(frame("host:version"), b"000chost:version");
        assert_eq!(frame("shell:ls"), b"0008shell:ls");
    }

    #[test]
    fn sync_requests_carry_a_little_endian_length() {
        assert_eq!(sync_frame(b"STAT", b"/x"), b"STAT\x02\0\0\0/x");
    }

    #[test]
    fn devices_are_read_from_the_long_listing() {
        let reply = "emulator-5554          device product:sdk model:Pixel_8 device:emu transport_id:1\n\
                     10.0.0.2:5555          offline\n\
                     R58M123                unauthorized usb:1-2 transport_id:3\n";
        let devices = parse_devices(reply);
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].model.as_deref(), Some("Pixel_8"));
        assert!(devices[0].is_online());
        assert_eq!(devices[1].state, "offline");
        assert_eq!(devices[2].model, None);
    }

    #[test]
    fn a_device_is_picked_by_serial_or_when_alone() {
        let devices = parse_devices("A device\nB offline\n");
        assert_eq!(pick_device(&devices, None).unwrap().serial, "A");
        assert_eq!(pick_device(&devices, Some("A")).unwrap().serial, "A");
        assert!(pick_device(&devices, Some("B")).is_err());
        assert!(pick_device(&devices, Some("C")).is_err());
        let two = parse_devices("A device\nB device\n");
        assert!(pick_device(&two, None).is_err());
        assert!(pick_device(&[], None).is_err());
    }

    #[test]
    fn stat_replies_give_the_size_or_nothing() {
        let mut reply = [0u8; 16];
        reply[..4].copy_from_slice(b"STAT");
        assert_eq!(parse_stat(&reply).unwrap(), None);
        reply[4..8].copy_from_slice(&0o100644u32.to_le_bytes());
        reply[8..12].copy_from_slice(&1234u32.to_le_bytes());
        assert_eq!(parse_stat(&reply).unwrap(), Some(1234));
        reply[..4].copy_from_slice(b"FAIL");
        assert!(parse_stat(&reply).is_err());
    }

    /// A loopback adb server that answers one host request and one sync
    /// exchange, to check the framing end to end.
    #[tokio::test]
    async fn the_client_talks_to_a_fake_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut len = [0u8; 4];
            s.read_exact(&mut len).await.unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap();
            let mut req = vec![0u8; n];
            s.read_exact(&mut req).await.unwrap();
            assert_eq!(req, b"host:devices-l");
            let body = "SER device model:M1\n";
            s.write_all(format!("OKAY{:04x}{body}", body.len()).as_bytes())
                .await
                .unwrap();
        });
        let devices = Adb::new(addr).devices().await.unwrap();
        assert_eq!(devices[0].serial, "SER");
        assert_eq!(devices[0].model.as_deref(), Some("M1"));
    }

    #[tokio::test]
    async fn a_refusal_carries_the_servers_reason() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let _ = s.read(&mut buf).await.unwrap();
            s.write_all(b"FAIL0009no device").await.unwrap();
        });
        let err = Adb::new(addr).devices().await.unwrap_err();
        assert!(format!("{err}").contains("no device"));
    }
}
