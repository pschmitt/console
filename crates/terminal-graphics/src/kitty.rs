//! Kitty virtual placements, with dimensions specified in terminal cells.

use std::io::{self, Write};

use base64::Engine as _;

const CHUNK: usize = 4096;

/// Maximum supported row or column count for a virtual placement.
pub const MAX_CELLS: u16 = DIACRITICS.len() as u16;

/// A placeholder for one cell of a virtual placement.
pub fn placeholder(row: u16, column: u16) -> Option<String> {
    Some(
        [
            '\u{10eeee}',
            *DIACRITICS.get(usize::from(row))?,
            *DIACRITICS.get(usize::from(column))?,
        ]
        .into_iter()
        .collect(),
    )
}

/// The foreground colour that associates a placeholder with its image.
pub fn foreground(id: u32) -> (u8, u8, u8) {
    let [_, red, green, blue] = id.to_be_bytes();
    (red, green, blue)
}

/// Fit an image to a cell rectangle while accounting for cell aspect ratio.
pub fn fit(image: (u32, u32), area: (u16, u16), cell: (u16, u16)) -> Option<(u16, u16)> {
    let (width, height) = (area.0.min(MAX_CELLS), area.1.min(MAX_CELLS));
    if image.0 == 0 || image.1 == 0 || width == 0 || height == 0 {
        return None;
    }
    let cols = f64::from(image.0) / f64::from(cell.0.max(1));
    let rows = f64::from(image.1) / f64::from(cell.1.max(1));
    let scale = (f64::from(width) / cols).min(f64::from(height) / rows);
    Some((
        ((cols * scale).ceil() as u16).clamp(1, width),
        ((rows * scale).ceil() as u16).clamp(1, height),
    ))
}

/// A reusable PNG placement. The caller owns fitting, painting and output.
pub struct PngPlacement {
    png: Vec<u8>,
    id: u32,
    placement: Option<(u16, u16)>,
}

impl PngPlacement {
    /// Create a placement using an ID unique among the terminal's live images.
    pub fn new(id: u32, png: Vec<u8>) -> Self {
        Self {
            png,
            id,
            placement: None,
        }
    }

    /// Append the upload when dimensions change or new viewers need the data.
    /// The caller must draw exactly this cell rectangle before flushing output.
    pub fn render(&mut self, out: &mut Vec<u8>, cols: u16, rows: u16, replay: bool, tmux: bool) {
        if self.placement != Some((cols, rows)) || replay {
            upload_png(out, self.id, cols, rows, &self.png, tmux);
            self.placement = Some((cols, rows));
        }
    }

    /// Free terminal resources after the last use.
    pub fn remove(&mut self, out: &mut Vec<u8>, tmux: bool) {
        if self.placement.take().is_some() {
            delete(out, self.id, tmux);
        }
    }

    /// Foreground colour for all cells of this placement.
    pub fn foreground(&self) -> (u8, u8, u8) {
        foreground(self.id)
    }
}

/// Append a PNG upload with an explicit virtual placement. Use a nonzero,
/// 24-bit image ID matching the placeholder foreground colour.
pub fn upload_png(out: &mut Vec<u8>, id: u32, cols: u16, rows: u16, png: &[u8], tmux: bool) {
    let payload = base64::engine::general_purpose::STANDARD.encode(png);
    let mut chunks = payload.as_bytes().chunks(CHUNK).peekable();
    if let Some(first) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        let header = format!("a=T,U=1,q=2,f=100,i={id},p=1,c={cols},r={rows},m={more}");
        command(out, &header, first, tmux);
        while let Some(chunk) = chunks.next() {
            let more = u8::from(chunks.peek().is_some());
            command(out, if more == 1 { "m=1" } else { "m=0" }, chunk, tmux);
        }
    }
}

/// Free an uploaded image and its placements.
pub fn delete(out: &mut Vec<u8>, id: u32, tmux: bool) {
    command(out, &format!("a=d,d=I,q=2,i={id}"), b"", tmux);
}

fn command(out: &mut Vec<u8>, header: &str, data: &[u8], tmux: bool) {
    let mut bytes = format!("\x1b_G{header};").into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\x1b\\");
    if tmux {
        write_passthrough(out, &bytes).expect("writing to a Vec cannot fail");
    } else {
        out.extend_from_slice(&bytes);
    }
}

/// Write one complete control sequence through tmux, escaping embedded ESC bytes.
pub fn write_passthrough(out: &mut impl Write, mut bytes: &[u8]) -> io::Result<()> {
    out.write_all(b"\x1bPtmux;")?;
    while let Some(escape) = bytes.iter().position(|&byte| byte == 0x1b) {
        out.write_all(&bytes[..escape])?;
        out.write_all(b"\x1b\x1b")?;
        bytes = &bytes[escape + 1..];
    }
    out.write_all(bytes)?;
    out.write_all(b"\x1b\\")
}

/// The combining characters for the row and column numbers 0, 1, ...
/// From https://sw.kovidgoyal.net/kitty/_downloads/1792bad15b12979994cd6ecc54c967a6/rowcolumn-diacritics.txt
#[rustfmt::skip]
const DIACRITICS: [char; 297] = [
    '\u{0305}', '\u{030d}', '\u{030e}', '\u{0310}', '\u{0312}', '\u{033d}', '\u{033e}', '\u{033f}',
    '\u{0346}', '\u{034a}', '\u{034b}', '\u{034c}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035b}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036a}', '\u{036b}', '\u{036c}', '\u{036d}', '\u{036e}', '\u{036f}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059c}', '\u{059d}', '\u{059e}', '\u{059f}', '\u{05a0}', '\u{05a1}',
    '\u{05a8}', '\u{05a9}', '\u{05ab}', '\u{05ac}', '\u{05af}', '\u{05c4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
    '\u{0659}', '\u{065a}', '\u{065b}', '\u{065d}', '\u{065e}', '\u{06d6}', '\u{06d7}', '\u{06d8}',
    '\u{06d9}', '\u{06da}', '\u{06db}', '\u{06dc}', '\u{06df}', '\u{06e0}', '\u{06e1}', '\u{06e2}',
    '\u{06e4}', '\u{06e7}', '\u{06e8}', '\u{06eb}', '\u{06ec}', '\u{0730}', '\u{0732}', '\u{0733}',
    '\u{0735}', '\u{0736}', '\u{073a}', '\u{073d}', '\u{073f}', '\u{0740}', '\u{0741}', '\u{0743}',
    '\u{0745}', '\u{0747}', '\u{0749}', '\u{074a}', '\u{07eb}', '\u{07ec}', '\u{07ed}', '\u{07ee}',
    '\u{07ef}', '\u{07f0}', '\u{07f1}', '\u{07f3}', '\u{0816}', '\u{0817}', '\u{0818}', '\u{0819}',
    '\u{081b}', '\u{081c}', '\u{081d}', '\u{081e}', '\u{081f}', '\u{0820}', '\u{0821}', '\u{0822}',
    '\u{0823}', '\u{0825}', '\u{0826}', '\u{0827}', '\u{0829}', '\u{082a}', '\u{082b}', '\u{082c}',
    '\u{082d}', '\u{0951}', '\u{0953}', '\u{0954}', '\u{0f82}', '\u{0f83}', '\u{0f86}', '\u{0f87}',
    '\u{135d}', '\u{135e}', '\u{135f}', '\u{17dd}', '\u{193a}', '\u{1a17}', '\u{1a75}', '\u{1a76}',
    '\u{1a77}', '\u{1a78}', '\u{1a79}', '\u{1a7a}', '\u{1a7b}', '\u{1a7c}', '\u{1b6b}', '\u{1b6d}',
    '\u{1b6e}', '\u{1b6f}', '\u{1b70}', '\u{1b71}', '\u{1b72}', '\u{1b73}', '\u{1cd0}', '\u{1cd1}',
    '\u{1cd2}', '\u{1cda}', '\u{1cdb}', '\u{1ce0}', '\u{1dc0}', '\u{1dc1}', '\u{1dc3}', '\u{1dc4}',
    '\u{1dc5}', '\u{1dc6}', '\u{1dc7}', '\u{1dc8}', '\u{1dc9}', '\u{1dcb}', '\u{1dcc}', '\u{1dd1}',
    '\u{1dd2}', '\u{1dd3}', '\u{1dd4}', '\u{1dd5}', '\u{1dd6}', '\u{1dd7}', '\u{1dd8}', '\u{1dd9}',
    '\u{1dda}', '\u{1ddb}', '\u{1ddc}', '\u{1ddd}', '\u{1dde}', '\u{1ddf}', '\u{1de0}', '\u{1de1}',
    '\u{1de2}', '\u{1de3}', '\u{1de4}', '\u{1de5}', '\u{1de6}', '\u{1dfe}', '\u{20d0}', '\u{20d1}',
    '\u{20d4}', '\u{20d5}', '\u{20d6}', '\u{20d7}', '\u{20db}', '\u{20dc}', '\u{20e1}', '\u{20e7}',
    '\u{20e9}', '\u{20f0}', '\u{2cef}', '\u{2cf0}', '\u{2cf1}', '\u{2de0}', '\u{2de1}', '\u{2de2}',
    '\u{2de3}', '\u{2de4}', '\u{2de5}', '\u{2de6}', '\u{2de7}', '\u{2de8}', '\u{2de9}', '\u{2dea}',
    '\u{2deb}', '\u{2dec}', '\u{2ded}', '\u{2dee}', '\u{2def}', '\u{2df0}', '\u{2df1}', '\u{2df2}',
    '\u{2df3}', '\u{2df4}', '\u{2df5}', '\u{2df6}', '\u{2df7}', '\u{2df8}', '\u{2df9}', '\u{2dfa}',
    '\u{2dfb}', '\u{2dfc}', '\u{2dfd}', '\u{2dfe}', '\u{2dff}', '\u{a66f}', '\u{a67c}', '\u{a67d}',
    '\u{a6f0}', '\u{a6f1}', '\u{a8e0}', '\u{a8e1}', '\u{a8e2}', '\u{a8e3}', '\u{a8e4}', '\u{a8e5}',
    '\u{a8e6}', '\u{a8e7}', '\u{a8e8}', '\u{a8e9}', '\u{a8ea}', '\u{a8eb}', '\u{a8ec}', '\u{a8ed}',
    '\u{a8ee}', '\u{a8ef}', '\u{a8f0}', '\u{a8f1}', '\u{aab0}', '\u{aab2}', '\u{aab3}', '\u{aab7}',
    '\u{aab8}', '\u{aabe}', '\u{aabf}', '\u{aac1}', '\u{fe20}', '\u{fe21}', '\u{fe22}', '\u{fe23}',
    '\u{fe24}', '\u{fe25}', '\u{fe26}', '\u{10a0f}', '\u{10a38}', '\u{1d185}', '\u{1d186}', '\u{1d187}',
    '\u{1d188}', '\u{1d189}', '\u{1d1aa}', '\u{1d1ab}', '\u{1d1ac}', '\u{1d1ad}', '\u{1d242}', '\u{1d243}',
    '\u{1d244}',
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_wraps_each_chunk() {
        let mut out = Vec::new();
        upload_png(&mut out, 37, 12, 8, &[0; 4096], true);
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("\x1bPtmux;\x1b\x1b_Ga=T,U=1,q=2,f=100,i=37,p=1,c=12,r=8,m=1;"));
        assert!(out.contains("\x1b\x1b\\\x1b\\\x1bPtmux;\x1b\x1b_Gm=0;"));
        assert!(out.ends_with("\x1b\x1b\\\x1b\\"));
    }
}
