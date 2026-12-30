//! Baseline JPEG encoder: gray, or YCbCr with one chroma sample for 2x2 pixels. The tables are
//! apart, as in the `JPEGTables` tag of TIFF. Its parts write whole files too.

use crate::decode::{Square, ZIGZAG, transpose, transpose_bytes};

/// The tables of the JPEG standard for quality 50, row by row (T.81 annex K.1).
#[rustfmt::skip]
const QUANTIZATION: [[u8; 64]; 2] = [
    [
        16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55,
        14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62,
        18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92,
        49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
    ],
    [
        17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99,
        24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    ],
];

/// How many codes have each length, and their symbols: DC then AC, for luma then chroma
/// (T.81 annex K.3).
#[rustfmt::skip]
pub(crate) const HUFFMAN: [([u8; 16], &[u8]); 4] = [
    ([0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
    ([0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D], &[
        0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
        0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52,
        0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25,
        0x26, 0x27, 0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45,
        0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64,
        0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83,
        0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
        0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6,
        0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3,
        0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8,
        0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA,
    ]),
    ([0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
    ([0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77], &[
        0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
        0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33,
        0x52, 0xF0, 0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18,
        0x19, 0x1A, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44,
        0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63,
        0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A,
        0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
        0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4,
        0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA,
        0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7,
        0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA,
    ]),
];

/// The code of each symbol, and its length.
pub(crate) type Codes = [(u16, u8); 256];

/// The codes of a table (T.81 annex C).
pub(crate) fn codes(counts: &[u8; 16], symbols: &[u8]) -> Codes {
    let mut codes = [(0, 0); 256];
    let mut symbols = symbols.iter();
    // 16 bits are only full after the last code.
    let mut code = 0u32;
    for (length, &count) in (1..).zip(counts) {
        for &symbol in symbols.by_ref().take(count.into()) {
            codes[usize::from(symbol)] = (code as u16, length);
            code += 1;
        }
        code <<= 1;
    }
    codes
}

/// The steps for luma and chroma, `quality` being the scale of libjpeg.
pub(crate) fn quantization(quality: u8) -> [[u8; 64]; 2] {
    let quality = i32::from(quality.clamp(1, 100));
    let scale = if quality < 50 {
        5000 / quality
    } else {
        200 - 2 * quality
    };
    QUANTIZATION
        .map(|table| table.map(|step| ((i32::from(step) * scale + 50) / 100).clamp(1, 255) as u8))
}

/// Appends a quantization table (T.81 annex B.2.4.1).
pub(crate) fn write_quantization(out: &mut Vec<u8>, index: u8, table: &[u8; 64]) {
    out.extend([0xFF, 0xDB, 0, 67, index]);
    out.extend(ZIGZAG.iter().map(|&at| table[usize::from(at)]));
}

/// Appends a Huffman table (T.81 annex B.2.4.2). `index` is 0 to 3: DC then AC, for luma then
/// chroma.
pub(crate) fn write_huffman(out: &mut Vec<u8>, index: u8, counts: &[u8; 16], symbols: &[u8]) {
    out.extend([0xFF, 0xC4]);
    // At most 256 symbols.
    out.extend((19 + symbols.len() as u16).to_be_bytes());
    out.push(((index % 2) << 4) | (index / 2));
    out.extend(counts);
    out.extend(symbols);
}

/// Appends the header of a frame (T.81 annex B.2.2), with the sampling of its components.
pub(crate) fn write_frame(
    out: &mut Vec<u8>,
    marker: u8,
    [width, height]: [u16; 2],
    sampling: &[u8],
) {
    let count = sampling.len() as u8;
    out.extend([0xFF, marker, 0, 8 + 3 * count, 8]);
    out.extend(height.to_be_bytes());
    out.extend(width.to_be_bytes());
    out.push(count);
    for (index, &sampling) in (0u8..).zip(sampling) {
        out.extend([index + 1, sampling, index.min(1)]);
    }
}

/// Appends the header of a scan (T.81 annex B.2.3) of `components`. `last` is its last three
/// bytes: which coefficients it has, and which of their bits.
pub(crate) fn write_scan(out: &mut Vec<u8>, components: std::ops::Range<u8>, last: [u8; 3]) {
    let count = components.len() as u8;
    out.extend([0xFF, 0xDA, 0, 6 + 2 * count, count]);
    // The tables that the scan does not use are 0.
    let dc = u8::from(last[0] == 0 && last[2] < 0x10);
    let ac = u8::from(last[1] > 0);
    for index in components {
        out.extend([index + 1, index.min(1) * (dc << 4 | ac)]);
    }
    out.extend(last);
}

/// Divisions of 16-bit numbers, rounded to the nearest: `(n + half) * inverse >> 16 >> shift`.
pub(crate) struct Divisors {
    half: [u16; 64],
    inverse: [u16; 64],
    shift: [u16; 64],
}

impl Divisors {
    /// Exact for all numbers that `transform` gives, like the same method in libjpeg-turbo.
    pub(crate) fn new(quantization: &[u8; 64]) -> Self {
        let mut divisors = Self {
            half: [0; 64],
            inverse: [0; 64],
            shift: [0; 64],
        };
        for (at, &step) in quantization.iter().enumerate() {
            // The transform gives 8 times the coefficients.
            let divisor = u32::from(step) * 8;
            let mut shift = divisor.ilog2();
            let (mut inverse, rest) = ((65536 << shift) / divisor, (65536 << shift) % divisor);
            let mut half = divisor / 2;
            if rest == 0 {
                inverse /= 2;
                shift -= 1;
            } else if rest <= divisor / 2 {
                half += 1;
            } else {
                inverse += 1;
            }
            divisors.half[at] = half as u16;
            divisors.inverse[at] = inverse as u16;
            divisors.shift[at] = shift as u16;
        }
        divisors
    }
}

/// Writes images without their tables, which are the same for all of them.
pub struct Encoder {
    /// 1 for gray, or 3.
    channels: usize,
    quantization: [[u8; 64]; 2],
    divisors: [Divisors; 2],
    codes: [Codes; 4],
}

/// Buffers of a thread.
#[derive(Default)]
pub struct Scratch {
    /// A row of blocks of luma, and the chroma for it.
    luma: Vec<u8>,
    chroma: [Vec<u8>; 2],
    blocks: Vec<Waiting>,
}

/// A block to code, its difference with the one before it, and 0 for luma or 1 for chroma.
type Waiting = (Block, i32, usize);

/// Blocks computed before they are coded. The branches of the coding are hard to predict: this way
/// they do not wait for the computation, nor does the one of the next blocks wait for them.
const BATCH: usize = 64;

/// The quantized coefficients of a block.
pub(crate) struct Block {
    /// Row by row.
    pub(crate) values: [i16; 64],
    /// Those that are not 0, except the first one, in zigzag order.
    pub(crate) present: u64,
}

impl Block {
    /// A flat block.
    pub(crate) const EMPTY: Self = Self {
        values: [0; 64],
        present: 0,
    };

    /// Computes the block of 8x8 samples at `start`.
    #[inline(always)]
    pub(crate) fn new(plane: &[u8], stride: usize, start: usize, divisors: &Divisors) -> Self {
        let mut samples = [0; 8];
        for (row, source) in samples.iter_mut().zip(plane[start..].chunks(stride)) {
            *row = u64::from_le_bytes(*source.first_chunk().expect("a whole block"));
        }
        let values = quantize(&transform(samples), divisors);

        // A bit for each coefficient that is not 0, then the same in zigzag order.
        let mut flags = [0u8; 64];
        for (flag, &value) in flags.iter_mut().zip(&values) {
            *flag = u8::from(value != 0);
        }
        let mut natural = 0u64;
        for (index, &flags) in flags.as_chunks::<8>().0.iter().enumerate() {
            let packed = u64::from_le_bytes(flags).wrapping_mul(0x0102_0408_1020_4080) >> 56;
            natural |= packed << (8 * index);
        }
        natural &= !1;
        let mut present = 0u64;
        for half in 0..16 {
            present |= ZIGZAG_BITS[half][(natural >> (4 * half)) as usize & 15];
        }
        Self { values, present }
    }

    /// Gives the symbols of the block in a baseline file (T.81 annex F.1.2). `difference` is its
    /// first coefficient less that of the block before it, and `kind` 0 for luma, 1 for chroma.
    #[inline(always)]
    pub(crate) fn code(&self, difference: i32, kind: usize, out: &mut impl Output) {
        out.number(2 * kind, 0, difference);
        let ac = 2 * kind + 1;
        let mut present = self.present;
        let mut done = 0;
        while present != 0 {
            let at = present.trailing_zeros() as usize;
            let mut zeros = at - done - 1;
            while zeros >= 16 {
                out.symbol(ac, 0xF0, 0, 0);
                zeros -= 16;
            }
            let value = self.values[usize::from(ZIGZAG[at & 63] & 63)];
            out.number(ac, zeros << 4, value.into());
            done = at;
            present &= present - 1;
        }
        if done < 63 {
            out.symbol(ac, 0, 0, 0);
        }
    }
}

/// What receives the symbols: a file, or their count.
pub(crate) trait Output {
    /// A symbol of a table, then `size` bits, at most 16.
    fn symbol(&mut self, table: usize, symbol: usize, bits: u32, size: u32);

    /// Bits without a symbol, at most 32.
    fn bits(&mut self, bits: u32, size: u32);

    /// The symbol for a number of `run` and its size, then the number.
    #[inline(always)]
    fn number(&mut self, table: usize, run: usize, number: i32) {
        let size = 32 - number.unsigned_abs().leading_zeros();
        // Negative numbers are stored minus 1, without their highest bits.
        let bits = (number + (number >> 31)) as u32 & ((1 << size) - 1);
        self.symbol(table, run | size as usize, bits, size);
    }
}

/// Writes symbols with their codes.
pub(crate) struct Coder<'a, const STREAM: bool = true> {
    pub(crate) codes: &'a [Codes; 4],
    pub(crate) bits: Bits<'a, STREAM>,
}

impl<const STREAM: bool> Output for Coder<'_, STREAM> {
    #[inline(always)]
    fn symbol(&mut self, table: usize, symbol: usize, bits: u32, size: u32) {
        let (code, length) = self.codes[table & 3][symbol & 255];
        self.bits
            .put(u32::from(code) << size | bits, u32::from(length) + size);
    }

    #[inline(always)]
    fn bits(&mut self, bits: u32, size: u32) {
        self.bits.put(bits, size);
    }
}

impl Encoder {
    /// `channels` is 1 for gray, or 3 for RGB; `quality` is the scale of libjpeg, 1 to 100.
    pub fn new(channels: usize, quality: u8) -> Self {
        let quantization = quantization(quality);
        Self {
            channels,
            divisors: quantization.each_ref().map(Divisors::new),
            quantization,
            codes: HUFFMAN.map(|(counts, symbols)| codes(&counts, symbols)),
        }
    }

    /// The tables of every image, as a stream of their own: the content of a `JPEGTables` tag.
    pub fn tables(&self) -> Vec<u8> {
        let kinds = if self.channels == 1 { 1 } else { 2 };
        let mut out = vec![0xFF, 0xD8];
        for (index, table) in (0..).zip(&self.quantization[..kinds]) {
            write_quantization(&mut out, index, table);
        }
        for (index, (counts, symbols)) in (0..).zip(&HUFFMAN[..2 * kinds]) {
            write_huffman(&mut out, index, counts, symbols);
        }
        out.extend([0xFF, 0xD9]);
        out
    }

    /// Appends an image to `out`. Its width and height fit in 16 bits, and `pixels` has whole rows.
    pub fn encode(&self, pixels: &[u8], width: usize, scratch: &mut Scratch, out: &mut Vec<u8>) {
        let height = pixels.len() / (width * self.channels);
        let colour = self.channels == 3;
        out.extend([0xFF, 0xD8]);
        let sampling = [0x22, 0x11, 0x11];
        let sampling = if colour { &sampling } else { &sampling[2..] };
        write_frame(out, 0xC0, [width as u16, height as u16], sampling);
        write_scan(out, 0..self.channels as u8, [0, 63, 0]);

        // Pixels of a unit in each direction.
        let unit = if colour { 16 } else { 8 };
        let stride = width.next_multiple_of(unit);
        let mut coder: Coder<'_> = Coder {
            codes: &self.codes,
            bits: Bits::new(out),
        };
        let mut last = [0; 3];
        scratch.luma.resize(stride * unit, 0);
        for plane in &mut scratch.chroma {
            plane.resize(if colour { stride / 2 * 8 } else { 0 }, 0);
        }
        for band in pixels.chunks(width * self.channels * unit) {
            let rows = band.len() / (width * self.channels);
            if colour {
                let [blue, red] = &mut scratch.chroma;
                let lines = scratch.luma.chunks_exact_mut(2 * stride);
                let lines = lines.zip(blue.chunks_exact_mut(stride / 2));
                let lines = lines.zip(red.chunks_exact_mut(stride / 2));
                for (pair, ((luma, blue), red)) in band.chunks(2 * width * 3).zip(lines) {
                    let (above, below) = pair.split_at(width * 3);
                    let below = if below.is_empty() { above } else { below };
                    let (luma, luma_below) = luma.split_at_mut(stride);
                    to_ycbcr([above, below], [luma, luma_below], [blue, red]);
                }
            } else {
                for (line, row) in scratch
                    .luma
                    .chunks_exact_mut(stride)
                    .zip(band.chunks(width))
                {
                    line[..width].copy_from_slice(row);
                    line[width..].fill(row[width - 1]);
                }
            }
            // The last row again and again, below the image.
            repeat_last(&mut scratch.luma, stride, rows);
            for plane in &mut scratch.chroma {
                repeat_last(plane, stride / 2, rows.div_ceil(2));
            }

            if !colour {
                for x in (0..stride).step_by(8) {
                    let block = self.block(&scratch.luma, stride, x, 0, &mut last[0]);
                    scratch.blocks.push(block);
                    if scratch.blocks.len() >= BATCH {
                        write_blocks(&mut scratch.blocks, &mut coder);
                    }
                }
                continue;
            }
            for x in (0..stride).step_by(16) {
                for (x, y) in [(x, 0), (x + 8, 0), (x, 8), (x + 8, 8)] {
                    if x >= width || y >= rows {
                        // Outside the image: a flat block, which costs a few bits.
                        scratch.blocks.push((Block::EMPTY, 0, 0));
                        continue;
                    }
                    let start = y * stride + x;
                    let block = self.block(&scratch.luma, stride, start, 0, &mut last[0]);
                    scratch.blocks.push(block);
                }
                for (plane, last) in scratch.chroma.iter().zip(&mut last[1..]) {
                    let block = self.block(plane, stride / 2, x / 2, 1, last);
                    scratch.blocks.push(block);
                }
                if scratch.blocks.len() >= BATCH {
                    write_blocks(&mut scratch.blocks, &mut coder);
                }
            }
        }
        write_blocks(&mut scratch.blocks, &mut coder);
        coder.bits.finish();
        out.extend([0xFF, 0xD9]);
    }

    /// Computes the block at `start`. `last` is the first coefficient of the block before it.
    #[inline(always)]
    fn block(
        &self,
        plane: &[u8],
        stride: usize,
        start: usize,
        kind: usize,
        last: &mut i32,
    ) -> Waiting {
        let block = Block::new(plane, stride, start, &self.divisors[kind]);
        let first = i32::from(block.values[0]);
        (block, first - std::mem::replace(last, first), kind)
    }
}

/// Codes blocks, and removes them.
fn write_blocks(blocks: &mut Vec<Waiting>, coder: &mut Coder<'_>) {
    for (block, difference, kind) in &*blocks {
        block.code(*difference, *kind, coder);
    }
    blocks.clear();
}

/// Writes bits, with a 0 after each byte 0xFF if it is for a stream.
pub(crate) struct Bits<'a, const STREAM: bool = true> {
    out: &'a mut Vec<u8>,
    buffer: u64,
    count: u32,
}

impl<'a, const STREAM: bool> Bits<'a, STREAM> {
    pub(crate) fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            buffer: 0,
            count: 0,
        }
    }

    /// Writes at most 32 bits.
    #[inline(always)]
    pub(crate) fn put(&mut self, value: u32, length: u32) {
        self.buffer = self.buffer << length | u64::from(value);
        self.count += length;
        if self.count >= 32 {
            self.count -= 32;
            let word = (self.buffer >> self.count) as u32;
            // Whether a byte of the word may be 0xFF, which a 0 must follow.
            if STREAM && word & !word.wrapping_add(0x0101_0101) & 0x8080_8080 != 0 {
                for byte in word.to_be_bytes() {
                    self.byte(byte);
                }
            } else {
                self.out.extend_from_slice(&word.to_be_bytes());
            }
        }
    }

    /// The bits that are not written yet: at most 31, and their number.
    pub(crate) fn rest(self) -> (u32, u32) {
        (self.buffer as u32 & ((1 << self.count) - 1), self.count)
    }

    fn byte(&mut self, byte: u8) {
        self.out.push(byte);
        if byte == 0xFF {
            self.out.push(0);
        }
    }

    /// Fills the last byte with ones.
    pub(crate) fn finish(mut self) {
        let free = self.count.wrapping_neg() % 8;
        self.buffer = self.buffer << free | ((1 << free) - 1);
        self.count += free;
        while self.count > 0 {
            self.count -= 8;
            self.byte((self.buffer >> self.count) as u8);
        }
    }
}

/// Copies row `rows - 1` to the ones after it.
pub(crate) fn repeat_last(plane: &mut [u8], stride: usize, rows: usize) {
    for start in (rows * stride..plane.len()).step_by(stride) {
        plane.copy_within((rows - 1) * stride..rows * stride, start);
    }
}

/// Converts two rows of RGB pixels to two of luma and one of each chroma, which is that of the
/// average of 2x2 pixels. The right edge repeats up to the end of the rows.
fn to_ycbcr(rows: [&[u8]; 2], luma: [&mut [u8]; 2], chroma: [&mut [u8]; 2]) {
    let (above, rest) = rows[0].as_chunks::<96>();
    let below = rows[1].as_chunks::<96>().0;
    let whole = 32 * above.len();
    let [first, second] = luma;
    let [blue, red] = chroma;
    {
        let out = first.as_chunks_mut::<32>().0.iter_mut();
        let out = out.zip(second.as_chunks_mut::<32>().0);
        let out = out.zip(blue.as_chunks_mut::<16>().0);
        let out = out.zip(red.as_chunks_mut::<16>().0);
        for ((((first, second), blue), red), (above, below)) in out.zip(above.iter().zip(below)) {
            convert(above, below, [first, second], [blue, red]);
        }
    }
    if first.len() > whole {
        let mut pixels = [[0; 96]; 2];
        for (pixels, row) in pixels.iter_mut().zip(rows) {
            let edge = &row[row.len() - 3..];
            pixels[..rest.len()].copy_from_slice(&row[3 * whole..]);
            for pixel in pixels[rest.len()..].chunks_exact_mut(3) {
                pixel.copy_from_slice(edge);
            }
        }
        let (mut luma, mut chroma) = ([[0; 32]; 2], [[0; 16]; 2]);
        let ([a, b], [c, d]) = (&mut luma, &mut chroma);
        convert(&pixels[0], &pixels[1], [a, b], [c, d]);
        let left = first.len() - whole;
        first[whole..].copy_from_slice(&luma[0][..left]);
        second[whole..].copy_from_slice(&luma[1][..left]);
        blue[whole / 2..].copy_from_slice(&chroma[0][..left / 2]);
        red[whole / 2..].copy_from_slice(&chroma[1][..left / 2]);
    }
}

/// The parts of red, green and blue in luma and in both chroma, in 65536ths. Those of chroma have no
/// sign: the largest value less the channel takes the place of a negative one.
pub(crate) const LUMA: [u16; 3] = [19595, 38470, 7471];
pub(crate) const BLUE: [u16; 3] = [11059, 21709, 32768];
pub(crate) const RED: [u16; 3] = [32768, 27439, 5329];

/// The sum of the channels times `factors`, and `rest`.
#[inline(always)]
pub(crate) fn weigh(pixel: [u16; 3], factors: [u16; 3], rest: u32) -> u32 {
    let product = |i: usize| u32::from(pixel[i]) * u32::from(factors[i]);
    product(0) + product(1) + product(2) + rest
}

/// Converts two rows of 32 pixels, in fractions of 65536 like libjpeg.
#[inline(always)]
fn convert(
    above: &[u8; 96],
    below: &[u8; 96],
    [first, second]: [&mut [u8; 32]; 2],
    [blue, red]: [&mut [u8; 16]; 2],
) {
    let luma = |pixels: &[u8; 96], i: usize| {
        let pixel = [0, 1, 2].map(|channel| u16::from(pixels[3 * i + channel]));
        (weigh(pixel, LUMA, 32768) >> 16) as u8
    };
    let mut pairs = [[0; 32]; 3];
    for i in 0..32 {
        first[i] = luma(above, i);
        second[i] = luma(below, i);
        for (channel, pairs) in pairs.iter_mut().enumerate() {
            pairs[i] = u16::from(above[3 * i + channel]) + u16::from(below[3 * i + channel]);
        }
    }
    for i in 0..16 {
        let [r, g, b] = [0, 1, 2].map(|channel| pairs[channel][2 * i] + pairs[channel][2 * i + 1]);
        // `-c * x` is `c * (1020 - x) - 1020 * c`: without a sign, 16 bits of each factor are
        // enough.
        blue[i] = (weigh([1020 - r, 1020 - g, b], BLUE, 0x3FFFF) >> 18) as u8;
        red[i] = (weigh([r, 1020 - g, 1020 - b], RED, 0x3FFFF) >> 18) as u8;
    }
}

/// For each half row of coefficients and set of them, their bits in zigzag order.
const ZIGZAG_BITS: [[u64; 16]; 16] = {
    let mut bits = [[0; 16]; 16];
    let mut at = 0;
    while at < 64 {
        let place = ZIGZAG[at] as usize;
        let mut set = 0;
        while set < 16 {
            if set >> (place % 4) & 1 != 0 {
                bits[place / 4][set] |= 1 << at;
            }
            set += 1;
        }
        at += 1;
    }
    bits
};

/// Divides the coefficients, rounded to the nearest.
#[inline(always)]
fn quantize(coefficients: &Square, divisors: &Divisors) -> [i16; 64] {
    let mut out = [0; 64];
    let values = coefficients.as_flattened();
    for at in 0..64 {
        let value = i16::from_le_bytes(values[at]);
        let sum = value.unsigned_abs() + divisors.half[at];
        let product = u32::from(sum) * u32::from(divisors.inverse[at]);
        let quotient = ((product >> 16) as u16 >> (divisors.shift[at] & 15)) as i16;
        out[at] = if value < 0 { -quotient } else { quotient };
    }
    out
}

/// The discrete cosine transform times 8, with the exact values of libjpeg's accurate one.
#[inline(always)]
fn transform(rows: [u64; 8]) -> Square {
    // Along the rows, then the columns.
    let mut samples = [[[0; 2]; 8]; 8];
    for (samples, column) in samples.iter_mut().zip(transpose_bytes(rows)) {
        for (sample, value) in samples.iter_mut().zip(column.to_le_bytes()) {
            *sample = (i16::from(value) - 128).to_le_bytes();
        }
    }
    let mut turned = samples;
    transpose::<8>(&butterfly::<false>(&samples), &mut turned);
    butterfly::<true>(&turned)
}

/// One pass over 8 columns at once. The first one keeps two more bits.
#[inline(always)]
fn butterfly<const LAST: bool>(input: &Square) -> Square {
    let shift = if LAST { 15 } else { 11 };
    let mut out = [[[0; 2]; 8]; 8];
    for i in 0..8 {
        let value = |row: usize| i32::from(i16::from_le_bytes(input[row][i]));
        let descale = |value: i32| (((value + (1 << (shift - 1))) >> shift) as i16).to_le_bytes();
        let whole = |value: i32| {
            let whole = if LAST { (value + 2) >> 2 } else { value << 2 };
            (whole as i16).to_le_bytes()
        };
        let (s07, d07) = (value(0) + value(7), value(0) - value(7));
        let (s16, d16) = (value(1) + value(6), value(1) - value(6));
        let (s25, d25) = (value(2) + value(5), value(2) - value(5));
        let (s34, d34) = (value(3) + value(4), value(3) - value(4));

        let (outer, outer_difference) = (s07 + s34, s07 - s34);
        let (inner, inner_difference) = (s16 + s25, s16 - s25);
        out[0][i] = whole(outer + inner);
        out[4][i] = whole(outer - inner);
        let shared = (inner_difference + outer_difference) * 4433;
        out[2][i] = descale(shared + outer_difference * 6270);
        out[6][i] = descale(shared - inner_difference * 15137);

        let (z1, z2) = ((d34 + d07) * -7373, (d25 + d16) * -20995);
        let (z3, z4) = (d34 + d16, d25 + d07);
        let z5 = (z3 + z4) * 9633;
        let (z3, z4) = (z3 * -16069 + z5, z4 * -3196 + z5);
        out[7][i] = descale(d34 * 2446 + z1 + z3);
        out[5][i] = descale(d25 * 16819 + z2 + z4);
        out[3][i] = descale(d16 * 25172 + z2 + z3);
        out[1][i] = descale(d07 * 12299 + z1 + z4);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coefficients_are_divided_exactly() {
        for step in 1..=255 {
            let divisors = Divisors::new(&[step; 64]);
            let divisor = i32::from(step) * 8;
            // More than what 8-bit samples can give.
            for value in -16384..=16384i16 {
                let half = divisor / 2 * i32::from(value).signum();
                let expected = (i32::from(value) + half) / divisor;
                let sum = value.unsigned_abs() + divisors.half[0];
                let product = u32::from(sum) * u32::from(divisors.inverse[0]);
                let quotient = (product >> 16 >> divisors.shift[0]) as i32;
                assert_eq!(
                    quotient * i32::from(value).signum(),
                    expected,
                    "{value} / {divisor}"
                );
            }
        }
    }
}
