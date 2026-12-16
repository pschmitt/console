//! The video stream: its header and packets, and the H.264 decoder that
//! turns them into BGRA pictures.

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt};

/// The H.264 codec id in the stream header (`"h264"`).
const CODEC_H264: u32 = 0x6832_3634;
/// Largest packet accepted from the device.
const PACKET_MAX: usize = 16 << 20;

/// What the stream says about itself before the first packet.
#[derive(Debug, PartialEq, Eq)]
pub struct Header {
    pub device: String,
    pub width: u32,
    pub height: u32,
    /// scrcpy 4 and later: the dimensions come in session packets, and the
    /// packet flags moved to other bits.
    pub sessions: bool,
}

/// One packet of the video stream.
#[derive(Debug, PartialEq, Eq)]
pub enum Packet {
    /// The size of the picture changed (sessions only).
    Resize { width: u32, height: u32 },
    Media {
        /// The SPS and PPS, which come before the key frame.
        config: bool,
        key: bool,
        data: Vec<u8>,
    },
}

/// Read the device name, the codec and the first size. Anything but H.264 is
/// refused.
pub async fn read_header<R: AsyncRead + Unpin>(r: &mut R) -> Result<Header> {
    let mut name = [0u8; 64];
    r.read_exact(&mut name)
        .await
        .context("reading the device name")?;
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    let device = String::from_utf8_lossy(&name[..end]).into_owned();
    let codec = r.read_u32().await.context("reading the codec")?;
    if codec != CODEC_H264 {
        bail!("the device sends video that is not H.264 (codec {codec:#010x})");
    }
    let first = r.read_u32().await?;
    let (width, height, sessions) = if first & 0x8000_0000 != 0 {
        // A session packet: flags, width, height.
        (r.read_u32().await?, r.read_u32().await?, true)
    } else {
        (first, r.read_u32().await?, false)
    };
    Ok(Header {
        device,
        width,
        height,
        sessions,
    })
}

/// Read one packet.
pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R, sessions: bool) -> Result<Packet> {
    let mut header = [0u8; 12];
    r.read_exact(&mut header).await?;
    let flags = u64::from_be_bytes(header[..8].try_into().expect("eight bytes"));
    if sessions && flags & (1 << 63) != 0 {
        return Ok(Packet::Resize {
            width: u32::from_be_bytes(header[4..8].try_into().expect("four bytes")),
            height: u32::from_be_bytes(header[8..12].try_into().expect("four bytes")),
        });
    }
    let size = u32::from_be_bytes(header[8..12].try_into().expect("four bytes")) as usize;
    if size > PACKET_MAX {
        bail!("a video packet of {size} bytes");
    }
    let (config, key) = if sessions {
        (flags & (1 << 62) != 0, flags & (1 << 61) != 0)
    } else {
        (flags & (1 << 63) != 0, flags & (1 << 62) != 0)
    };
    let mut data = vec![0u8; size];
    r.read_exact(&mut data).await?;
    Ok(Packet::Media { config, key, data })
}

/// A decoded picture, four bytes per pixel in BGRA order.
pub struct Picture {
    pub width: u16,
    pub height: u16,
    pub bgra: Vec<u8>,
}

/// Convert planar YUV 4:2:0 (BT.601, limited range, which is what Android's
/// encoders produce by default) to BGRA. The strides are those of the planes.
pub fn yuv420_to_bgra(
    planes: (&[u8], &[u8], &[u8]),
    strides: (usize, usize, usize),
    width: usize,
    height: usize,
) -> Vec<u8> {
    let (yp, up, vp) = planes;
    let mut out = vec![255u8; width * height * 4];
    for row in 0..height {
        let y_row = &yp[row * strides.0..][..width];
        let u_row = &up[(row / 2) * strides.1..];
        let v_row = &vp[(row / 2) * strides.2..];
        let dst = &mut out[row * width * 4..][..width * 4];
        for (col, px) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let c = i32::from(y_row[col]) - 16;
            let d = i32::from(u_row[col / 2]) - 128;
            let e = i32::from(v_row[col / 2]) - 128;
            let c = 298 * c + 128;
            px[0] = ((c + 516 * d) >> 8).clamp(0, 255) as u8;
            px[1] = ((c - 100 * d - 208 * e) >> 8).clamp(0, 255) as u8;
            px[2] = ((c + 409 * e) >> 8).clamp(0, 255) as u8;
        }
    }
    out
}

/// The H.264 decoder: Cisco's OpenH264, built from source by the
/// `openh264` crate. Without the `h264` feature there is none.
#[cfg(feature = "h264")]
pub struct Decoder(openh264::decoder::Decoder);

#[cfg(feature = "h264")]
impl Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self(
            openh264::decoder::Decoder::new().context("cannot start the H.264 decoder")?,
        ))
    }

    /// Feed one packet; the newest picture it completes, if any.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Option<Picture>> {
        use openh264::formats::YUVSource;
        let mut picture = None;
        for nal in openh264::nal_units(packet) {
            let Some(yuv) = self.0.decode(nal).context("H.264 decoding failed")? else {
                continue;
            };
            let (width, height) = yuv.dimensions();
            let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) else {
                bail!("the picture is too large ({width}x{height})");
            };
            picture = Some(Picture {
                width: w,
                height: h,
                bgra: yuv420_to_bgra((yuv.y(), yuv.u(), yuv.v()), yuv.strides(), width, height),
            });
        }
        Ok(picture)
    }
}

/// There is no decoder in a build without the `h264` feature.
#[cfg(not(feature = "h264"))]
pub struct Decoder;

#[cfg(not(feature = "h264"))]
impl Decoder {
    pub fn new() -> Result<Self> {
        bail!("this build has no H.264 decoder (the `h264` feature of console-core)")
    }

    pub fn decode(&mut self, _packet: &[u8]) -> Result<Option<Picture>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_bytes(sessions: bool) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..5].copy_from_slice(b"Pixel");
        b.extend_from_slice(&CODEC_H264.to_be_bytes());
        if sessions {
            b.extend_from_slice(&0x8000_0000u32.to_be_bytes());
        }
        b.extend_from_slice(&1080u32.to_be_bytes());
        b.extend_from_slice(&2400u32.to_be_bytes());
        b
    }

    #[tokio::test]
    async fn the_header_names_the_device_and_the_size() {
        for sessions in [false, true] {
            let data = header_bytes(sessions);
            let h = read_header(&mut &data[..]).await.unwrap();
            assert_eq!(
                h,
                Header {
                    device: "Pixel".into(),
                    width: 1080,
                    height: 2400,
                    sessions
                }
            );
        }
    }

    #[tokio::test]
    async fn another_codec_is_refused() {
        let mut data = header_bytes(false);
        data[64..68].copy_from_slice(&0x6832_3635u32.to_be_bytes());
        assert!(read_header(&mut &data[..]).await.is_err());
    }

    #[tokio::test]
    async fn packets_carry_their_flags_in_either_layout() {
        let packet = |flags: u64, body: &[u8]| {
            let mut b = flags.to_be_bytes().to_vec();
            b.extend_from_slice(&(body.len() as u32).to_be_bytes());
            b.extend_from_slice(body);
            b
        };
        let classic = packet((1 << 63) | 5, b"sps");
        assert_eq!(
            read_packet(&mut &classic[..], false).await.unwrap(),
            Packet::Media {
                config: true,
                key: false,
                data: b"sps".to_vec()
            }
        );
        let key = packet((1 << 62) | 5, b"idr");
        assert_eq!(
            read_packet(&mut &key[..], false).await.unwrap(),
            Packet::Media {
                config: false,
                key: true,
                data: b"idr".to_vec()
            }
        );
        let session = packet((1 << 62) | (1 << 61), b"x");
        assert_eq!(
            read_packet(&mut &session[..], true).await.unwrap(),
            Packet::Media {
                config: true,
                key: true,
                data: b"x".to_vec()
            }
        );
        let mut resize = (1u64 << 63).to_be_bytes()[..4].to_vec();
        resize.extend_from_slice(&720u32.to_be_bytes());
        resize.extend_from_slice(&1280u32.to_be_bytes());
        assert_eq!(
            read_packet(&mut &resize[..], true).await.unwrap(),
            Packet::Resize {
                width: 720,
                height: 1280
            }
        );
    }

    #[tokio::test]
    async fn an_absurd_packet_size_is_refused() {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(read_packet(&mut &b[..], false).await.is_err());
    }

    #[test]
    fn yuv_is_converted_with_limited_range_bt601() {
        // Black, white and a mid grey; chroma neutral.
        let y = [16u8, 235, 126, 126];
        let (u, v) = ([128u8], [128u8]);
        let out = yuv420_to_bgra((&y, &u, &v), (2, 1, 1), 2, 2);
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);
        assert!((i32::from(out[8]) - 128).abs() <= 1);
        // Strong red chroma makes the red channel dominate.
        let red = yuv420_to_bgra((&[81u8; 4], &[90u8], &[240u8]), (2, 1, 1), 2, 2);
        assert!(red[2] > 200 && red[0] < 60);
    }

    #[cfg(not(feature = "h264"))]
    #[test]
    fn a_build_without_h264_says_so() {
        let err = Decoder::new().err().unwrap();
        assert!(format!("{err}").contains("h264"));
    }

    /// One 32x32 solid red key frame (SPS, PPS, IDR), made with x264.
    #[cfg(feature = "h264")]
    const RED_KEY_FRAME: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xdc, 0x96, 0xc0, 0x44, 0x00, 0x00, 0x03,
        0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x08, 0x3c, 0x48, 0x9e, 0x00, 0x00, 0x00, 0x01, 0x68,
        0xce, 0x0f, 0xc8, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x3a, 0x11, 0x8a, 0x00, 0x02,
        0x18, 0xf1, 0xc0, 0x00, 0x40, 0xf6, 0x38, 0x00, 0x08, 0x79, 0x49, 0xd7, 0x5e,
    ];

    #[cfg(feature = "h264")]
    #[test]
    fn a_key_frame_decodes_to_bgra() {
        let mut decoder = Decoder::new().unwrap();
        let picture = decoder.decode(RED_KEY_FRAME).unwrap().expect("a picture");
        assert_eq!((picture.width, picture.height), (32, 32));
        assert_eq!(picture.bgra.len(), 32 * 32 * 4);
        let centre = &picture.bgra[(16 * 32 + 16) * 4..][..4];
        assert!(
            centre[2] > 200 && centre[0] < 60 && centre[1] < 60,
            "{centre:?}"
        );
        assert_eq!(centre[3], 255);
    }
}
