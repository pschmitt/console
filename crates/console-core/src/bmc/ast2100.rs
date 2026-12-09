//! The ASPEED AST2100 video codec (RFB encoding `0x57`) that Supermicro's
//! ATEN iKVM sends: JPEG-like DCT blocks with the JPEG Annex K Huffman tables,
//! plus a small vector-quantisation mode for flat areas.
//!
//! Ported from smkvm's `AST2100Decoder.swift`, Copyright (c) 2026 Glenn West,
//! MIT licence (see `LICENSE-smkvm-MIT` next to this file).
//!
//! The decoder keeps state between frames (the VQ codebook, the loaded
//! quantisation tables and the picture itself, which a frame only partly
//! repaints), so a session keeps one.

use std::sync::LazyLock;

use super::ast2100_tables as tables;

/// Why a frame could not be decoded.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("the AST2100 frame is truncated")]
    Truncated,
    #[error("unsupported AST2100 data: {0}")]
    Unsupported(String),
}

/// The decoder and the picture it paints.
pub struct Decoder {
    luma_sel: Option<u8>,
    chroma_sel: Option<u8>,
    qt_luma: [i64; 64],
    qt_chroma: [i64; 64],
    codebook: [[u8; 3]; 4],
    lookup: [usize; 4],
    width: usize,
    height: usize,
    /// `0xAARRGGBB`, row by row.
    pixels: Vec<u32>,
}

const INITIAL_CODEBOOK: [[u8; 3]; 4] = [
    [0x00, 0x80, 0x80],
    [0xFF, 0x80, 0x80],
    [0x80, 0x80, 0x80],
    [0xC0, 0x80, 0x80],
];

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            luma_sel: None,
            chroma_sel: None,
            qt_luma: [0; 64],
            qt_chroma: [0; 64],
            codebook: INITIAL_CODEBOOK,
            lookup: [0, 1, 2, 3],
            width: 0,
            height: 0,
            pixels: Vec::new(),
        }
    }

    /// The picture, four bytes per pixel in BGRA order.
    pub fn bgra(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len() * 4);
        for p in &self.pixels {
            out.extend_from_slice(&p.to_le_bytes());
        }
        out
    }

    /// Paint one frame of `width` x `height` into the picture. A new size
    /// starts from a black picture.
    pub fn decode(&mut self, data: &[u8], width: usize, height: usize) -> Result<(), DecodeError> {
        if data.len() < 4 {
            return Err(DecodeError::Truncated);
        }
        let (ls, cs) = (data[0], data[1]);
        if usize::from(ls) >= tables::LUMA.len() || usize::from(cs) >= tables::CHROMA.len() {
            return Err(DecodeError::Unsupported(format!(
                "quantisation selector {ls}/{cs}"
            )));
        }
        if self.luma_sel != Some(ls) {
            self.qt_luma = scaled(&tables::LUMA[usize::from(ls)]);
            self.luma_sel = Some(ls);
        }
        if self.chroma_sel != Some(cs) {
            self.qt_chroma = scaled(&tables::CHROMA[usize::from(cs)]);
            self.chroma_sel = Some(cs);
        }
        let mode = u16::from_be_bytes([data[2], data[3]]);
        if mode != 444 && mode != 422 {
            return Err(DecodeError::Unsupported(format!("subsampling {mode}")));
        }
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.pixels = vec![0xFF00_0000; width * height];
        }

        let mcu = if mode == 444 { 8 } else { 16 };
        let w_mcu = width.div_ceil(mcu);
        let h_mcu = height.div_ceil(mcu);
        let mut bits = BitReader::new(data, 4);
        let (mut mx, mut my) = (0usize, 0usize);
        let mut prev_dc = [0i64; 3];
        let limit = (width * height / 64).max(4096);
        for _ in 0..limit {
            let code = bits.read(4);
            match code {
                0x0 | 0x4 | 0x8 | 0xC => {
                    if code & 8 != 0 {
                        mx = bits.read(8) as usize;
                        my = bits.read(8) as usize;
                    }
                    // 0x4 and 0xC ("low JPEG") are meant to use a second
                    // pair of tables that has not been seen yet; these are
                    // the closest there are.
                    self.mcu(&mut bits, mode, &mut prev_dc, mx * mcu, my * mcu)?;
                }
                0x5..=0x7 | 0xD..=0xF => {
                    if code & 8 != 0 {
                        mx = bits.read(8) as usize;
                        my = bits.read(8) as usize;
                    }
                    if mcu != 8 {
                        return Err(DecodeError::Unsupported("a VQ block in 4:2:0 mode".into()));
                    }
                    self.vq(&mut bits, (code & 7) as usize - 5, mx * 8, my * 8);
                }
                0x9 => return Ok(()),
                _ => {
                    return Err(DecodeError::Unsupported(format!("block code {code:#x}")));
                }
            }
            mx += 1;
            if mx >= w_mcu {
                mx = 0;
                my += 1;
            }
            if my >= h_mcu {
                my = 0;
            }
            if bits.overrun {
                return Err(DecodeError::Truncated);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ DCT

    fn mcu(
        &mut self,
        bits: &mut BitReader<'_>,
        mode: u16,
        prev_dc: &mut [i64; 3],
        x: usize,
        y: usize,
    ) -> Result<(), DecodeError> {
        let mut coef = [0i64; 64];
        let mut luma = [[0u8; 64]; 4];
        let mut cb = [0u8; 64];
        let mut cr = [0u8; 64];
        let blocks = if mode == 444 { 1 } else { 4 };
        for block in luma.iter_mut().take(blocks) {
            data_unit(bits, true, &mut prev_dc[0], &mut coef)?;
            idct(&self.qt_luma, &coef, block);
        }
        data_unit(bits, false, &mut prev_dc[1], &mut coef)?;
        idct(&self.qt_chroma, &coef, &mut cb);
        data_unit(bits, false, &mut prev_dc[2], &mut coef)?;
        idct(&self.qt_chroma, &coef, &mut cr);
        if mode == 444 {
            for i in 0..64 {
                self.put(x + (i & 7), y + (i >> 3), luma[0][i], cb[i], cr[i]);
            }
        } else {
            // Y0 top left, Y1 top right, Y2 bottom left, Y3 bottom right;
            // the chroma covers all four at half resolution.
            for (k, block) in luma.iter().enumerate() {
                let (bx, by) = ((k & 1) * 8, (k >> 1) * 8);
                for (i, &l) in block.iter().enumerate() {
                    let (px, py) = (bx + (i & 7), by + (i >> 3));
                    let c = (py >> 1) * 8 + (px >> 1);
                    self.put(x + px, y + py, l, cb[c], cr[c]);
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------- VQ

    fn vq(&mut self, bits: &mut BitReader<'_>, size: usize, x: usize, y: usize) {
        for i in 0..(1 << size) {
            let update = bits.read(1);
            let slot = bits.read(2) as usize;
            if update != 0 {
                self.codebook[slot] = [bits.read(8) as u8, bits.read(8) as u8, bits.read(8) as u8];
            }
            self.lookup[i] = slot;
        }
        for p in 0..64 {
            let idx = if size == 0 {
                0
            } else {
                bits.read(size as u32) as usize
            };
            let [l, cb, cr] = self.codebook[self.lookup[idx]];
            self.put(x + (p & 7), y + (p >> 3), l, cb, cr);
        }
    }

    /// One pixel, from YCbCr, with ASPEED's integer coefficients.
    fn put(&mut self, x: usize, y: usize, l: u8, cb: u8, cr: u8) {
        if x >= self.width || y >= self.height {
            return;
        }
        let (l, cb, cr) = (i32::from(l), i32::from(cb), i32::from(cr));
        let base = (0x129FC * l - 0x12_1FC0) >> 16;
        let r = base + ((0x19900 * cr - 0xCC_0000) >> 16);
        let g = base + ((0x68_8000 - 0xD000 * cr) >> 16) + ((0x32_8000 - 0x6400 * cb) >> 16);
        let b = base + ((0x20400 * cb - 0x101_8000) >> 16);
        let clamp = |v: i32| v.clamp(0, 255) as u32;
        self.pixels[y * self.width + x] = 0xFF00_0000 | clamp(r) << 16 | clamp(g) << 8 | clamp(b);
    }
}

/// Read one 8x8 block's coefficients (natural order, quantised).
fn data_unit(
    bits: &mut BitReader<'_>,
    luma: bool,
    dc: &mut i64,
    coef: &mut [i64; 64],
) -> Result<(), DecodeError> {
    *coef = [0; 64];
    let (dc_table, ac_table) = if luma {
        (&*DC_LUMA, &*AC_LUMA)
    } else {
        (&*DC_CHROMA, &*AC_CHROMA)
    };
    let cat = u32::from(dc_table.decode(bits)?);
    // Bounded, so a corrupt stream cannot overflow the transform below;
    // real DC values stay far inside this.
    *dc = (*dc + extend(bits.read(cat), cat)).clamp(-(1 << 16), 1 << 16);
    coef[0] = *dc;
    let mut k = 1;
    while k < 64 {
        let rs = ac_table.decode(bits)?;
        let (r, s) = (usize::from(rs >> 4), u32::from(rs & 15));
        if s == 0 {
            if r == 15 {
                k += 16;
                continue;
            }
            break; // end of block
        }
        k += r;
        if k >= 64 {
            return Err(DecodeError::Unsupported(
                "an AC run past the end of a block".into(),
            ));
        }
        coef[ZIGZAG[k]] = extend(bits.read(s), s);
        k += 1;
    }
    Ok(())
}

fn extend(v: u32, s: u32) -> i64 {
    if s == 0 {
        return 0;
    }
    let v = i64::from(v);
    if v < (1 << (s - 1)) {
        v - (1 << s) + 1
    } else {
        v
    }
}

const AAN: [f64; 8] = [
    1.0,
    1.387_039_845,
    1.306_562_965,
    1.175_875_602,
    1.0,
    0.785_694_958,
    0.541_196_100,
    0.275_899_379,
];

fn scaled(qt: &[u16; 64]) -> [i64; 64] {
    let mut out = [0; 64];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (f64::from(qt[i]) * AAN[i & 7] * AAN[i >> 3] * 65536.0) as i64;
    }
    out
}

/// libjpeg's fast integer IDCT (AAN), CONST_BITS 8 and no extra precision
/// bits, as the ASPEED reference has it.
fn idct(q: &[i64; 64], c: &[i64; 64], out: &mut [u8; 64]) {
    let mul = |a: i64, b: i64| (a * b) >> 8;
    let dq = |i: usize| (q[i] * c[i]) >> 8;
    let mut ws = [0i64; 64];
    for x in 0..8 {
        if (1..8).all(|y| c[8 * y + x] == 0) {
            let dc = dq(x) >> 8;
            for y in 0..8 {
                ws[8 * y + x] = dc;
            }
            continue;
        }
        let (t0, t1, t2, t3) = (dq(x), dq(16 + x), dq(32 + x), dq(48 + x));
        let (t10, t11) = (t0 + t2, t0 - t2);
        let t13 = t1 + t3;
        let t12 = mul(t1 - t3, 362) - t13;
        let o = odd(
            [t10 + t13, t11 + t12, t11 - t12, t10 - t13],
            [dq(8 + x), dq(24 + x), dq(40 + x), dq(56 + x)],
        );
        for (row, v) in o.iter().enumerate() {
            ws[8 * row + x] = v >> 8;
        }
    }
    for y in 0..8 {
        let w = &ws[8 * y..8 * y + 8];
        let (t10, t11) = (w[0] + w[4], w[0] - w[4]);
        let t13 = w[2] + w[6];
        let t12 = mul(w[2] - w[6], 362) - t13;
        let o = odd(
            [t10 + t13, t11 + t12, t11 - t12, t10 - t13],
            [w[1], w[3], w[5], w[7]],
        );
        for (col, v) in o.iter().enumerate() {
            out[8 * y + col] = ((v >> 3) + 128).clamp(0, 255) as u8;
        }
    }
}

/// The odd part and the final butterfly, shared by both passes: the even
/// results and the odd inputs (1, 3, 5, 7) give outputs 0 to 7.
fn odd(even: [i64; 4], inputs: [i64; 4]) -> [i64; 8] {
    let mul = |a: i64, b: i64| (a * b) >> 8;
    let [t0, t1, t2, t3] = even;
    let [in1, in3, in5, in7] = inputs;
    let (z13, z10) = (in5 + in3, in5 - in3);
    let (z11, z12) = (in1 + in7, in1 - in7);
    let t7 = z11 + z13;
    let t11 = mul(z11 - z13, 362);
    let z5 = mul(z10 + z12, 473);
    let t10 = mul(277, z12) - z5;
    let t12 = mul(-669, z10) + z5;
    let t6 = t12 - t7;
    let t5 = t11 - t6;
    let t4 = t10 + t5;
    [
        t0 + t7,
        t1 + t6,
        t2 + t5,
        t3 - t4,
        t3 + t4,
        t2 - t5,
        t1 - t6,
        t0 - t7,
    ]
}

// ------------------------------------------------------------------- bits

/// Bits from 32-bit little-endian words, most significant bit first; zeros
/// past the end.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    window: u64,
    avail: u32,
    overrun: bool,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], start: usize) -> Self {
        Self {
            data,
            pos: start,
            window: 0,
            avail: 0,
            overrun: false,
        }
    }

    fn refill(&mut self) {
        while self.avail <= 32 {
            let mut word = [0u8; 4];
            if self.pos < self.data.len() {
                let end = (self.pos + 4).min(self.data.len());
                word[..end - self.pos].copy_from_slice(&self.data[self.pos..end]);
            } else if self.pos >= self.data.len() + 8 {
                self.overrun = true;
            }
            self.pos += 4;
            self.window |= u64::from(u32::from_le_bytes(word)) << (32 - self.avail);
            self.avail += 32;
        }
    }

    fn peek(&mut self, n: u32) -> u32 {
        if self.avail < n {
            self.refill();
        }
        if n == 0 {
            0
        } else {
            (self.window >> (64 - n)) as u32
        }
    }

    fn read(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek(n);
        self.window <<= n;
        self.avail -= n;
        v
    }
}

// ---------------------------------------------------------------- Huffman

/// A canonical JPEG Huffman table, decoded by code length.
struct Huffman {
    max_code: [i32; 17],
    val_ptr: [i32; 17],
    min_code: [i32; 17],
    values: &'static [u8],
}

impl Huffman {
    fn new(bits: &[u8; 17], values: &'static [u8]) -> Self {
        let mut t = Self {
            max_code: [-1; 17],
            val_ptr: [0; 17],
            min_code: [0; 17],
            values,
        };
        let (mut code, mut k) = (0i32, 0i32);
        for (len, &n) in bits.iter().enumerate().skip(1) {
            let n = i32::from(n);
            t.val_ptr[len] = k;
            t.min_code[len] = code;
            code += n;
            k += n;
            t.max_code[len] = if n > 0 { code - 1 } else { -1 };
            code <<= 1;
        }
        t
    }

    fn decode(&self, bits: &mut BitReader<'_>) -> Result<u8, DecodeError> {
        let window = bits.peek(16);
        for len in 1..=16usize {
            let c = (window >> (16 - len)) as i32;
            if self.max_code[len] >= 0 && c <= self.max_code[len] {
                bits.read(len as u32);
                let i = self.val_ptr[len] + c - self.min_code[len];
                return usize::try_from(i)
                    .ok()
                    .and_then(|i| self.values.get(i))
                    .copied()
                    .ok_or_else(|| DecodeError::Unsupported("an invalid Huffman code".into()));
            }
        }
        Err(DecodeError::Unsupported("an invalid Huffman code".into()))
    }
}

const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
static DC_LUMA: LazyLock<Huffman> = LazyLock::new(|| {
    Huffman::new(
        &[0, 0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        &DC_VALUES,
    )
});
static DC_CHROMA: LazyLock<Huffman> = LazyLock::new(|| {
    Huffman::new(
        &[0, 0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
        &DC_VALUES,
    )
});
static AC_LUMA: LazyLock<Huffman> =
    LazyLock::new(|| Huffman::new(&tables::AC_LUMA_BITS, &tables::AC_LUMA_VALUES));
static AC_CHROMA: LazyLock<Huffman> =
    LazyLock::new(|| Huffman::new(&tables::AC_CHROMA_BITS, &tables::AC_CHROMA_VALUES));

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits the way the reader reads them: MSB first into 32-bit
    /// little-endian words.
    #[derive(Default)]
    pub(crate) struct BitWriter {
        words: Vec<u32>,
        used: u32,
    }

    impl BitWriter {
        pub(crate) fn put(&mut self, value: u32, n: u32) {
            for i in (0..n).rev() {
                if self.used.is_multiple_of(32) {
                    self.words.push(0);
                }
                let bit = (value >> i) & 1;
                let last = self.words.last_mut().unwrap();
                *last |= bit << (31 - self.used % 32);
                self.used += 1;
            }
        }

        pub(crate) fn frame(self, luma: u8, chroma: u8, mode: u16) -> Vec<u8> {
            let mut out = vec![luma, chroma];
            out.extend_from_slice(&mode.to_be_bytes());
            for w in self.words {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        }
    }

    fn pixel(d: &Decoder, x: usize, y: usize) -> [u8; 3] {
        let p = d.pixels[y * d.width + x];
        [(p >> 16) as u8, (p >> 8) as u8, p as u8]
    }

    #[test]
    fn bits_are_read_msb_first_from_little_endian_words() {
        let data = [0x00, 0x00, 0x00, 0xA0, 0x01, 0, 0, 0];
        let mut r = BitReader::new(&data, 0);
        assert_eq!(r.read(3), 0b101);
        assert_eq!(r.read(29), 0);
        assert_eq!(r.read(32), 1);
        assert!(!r.overrun);
    }

    #[test]
    fn vq_blocks_paint_codebook_colours() {
        let mut w = BitWriter::default();
        // A one-colour VQ block (code 5) using slot 1, white.
        w.put(0x5, 4);
        w.put(0, 1);
        w.put(1, 2);
        // A two-colour block (code 6): slot 3 becomes pure red, slot 0 stays
        // black; then a checker of the two.
        w.put(0x6, 4);
        w.put(1, 1);
        w.put(3, 2);
        w.put(0x51, 8);
        w.put(0x5A, 8);
        w.put(0xF0, 8);
        w.put(0, 1);
        w.put(0, 2);
        for p in 0..64 {
            w.put(u32::from(p % 2 == 1), 1);
        }
        w.put(0x9, 4);
        let frame = w.frame(0, 0, 444);
        let mut d = Decoder::new();
        d.decode(&frame, 16, 8).unwrap();
        assert_eq!(pixel(&d, 0, 0), [255, 255, 255]);
        assert_eq!(pixel(&d, 7, 7), [255, 255, 255]);
        let red = pixel(&d, 8, 0);
        assert!(red[0] > 240 && red[1] < 16 && red[2] < 16, "{red:?}");
        assert_eq!(pixel(&d, 9, 0), [0, 0, 0]);
        // The VQ codebook persists: the next frame can use the red slot.
        let mut w = BitWriter::default();
        w.put(0x5, 4);
        w.put(0, 1);
        w.put(3, 2);
        w.put(0x9, 4);
        d.decode(&w.frame(0, 0, 444), 16, 8).unwrap();
        assert_eq!(pixel(&d, 0, 0), red);
        // and leaves the block it did not touch alone.
        assert_eq!(pixel(&d, 9, 0), [0, 0, 0]);
    }

    #[test]
    fn a_dc_only_block_is_flat_grey() {
        let mut w = BitWriter::default();
        // A DCT block (code 0): luma DC of category 0 ("00"), end of block
        // ("1010"), then the same for both chroma blocks (DC "00", EOB "00").
        w.put(0x0, 4);
        w.put(0b00, 2);
        w.put(0b1010, 4);
        w.put(0b00, 2);
        w.put(0b00, 2);
        w.put(0b00, 2);
        w.put(0b00, 2);
        w.put(0x9, 4);
        let mut d = Decoder::new();
        d.decode(&w.frame(4, 4, 444), 8, 8).unwrap();
        // Y = Cb = Cr = 128 is a mid grey.
        let p = pixel(&d, 3, 5);
        assert!(p.iter().all(|v| (120..=140).contains(v)), "{p:?}");
        assert_eq!(p[0], p[1]);
        assert_eq!(p[1], p[2]);
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        let mut d = Decoder::new();
        assert_eq!(d.decode(&[0, 0], 8, 8), Err(DecodeError::Truncated));
        assert!(d.decode(&[12, 0, 1, 0xBC], 8, 8).is_err());
        assert!(d.decode(&[0, 0, 0, 1], 8, 8).is_err());
        // Random data must end in an error or a frame, never a panic.
        let mut seed = 0x1234_5678u32;
        for _ in 0..200 {
            let mut data = vec![0u8, 0, 0x01, 0xBC];
            for _ in 0..256 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                data.push((seed >> 16) as u8);
            }
            let _ = d.decode(&data, 64, 48);
            data[3] = 0xA6;
            let _ = d.decode(&data, 64, 48);
        }
    }
}
