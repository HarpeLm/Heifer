//! Baseline JPEG encoder for strips and tiles (compression 7): gray, or YCbCr with one chroma
//! sample for 2x2 pixels. The tables are apart, in the `JPEGTables` tag.

use crate::jpeg::ZIGZAG;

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
const HUFFMAN: [([u8; 16], &[u8]); 4] = [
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
type Codes = [(u16, u8); 256];

/// Divisions of 16-bit numbers, rounded to the nearest: `(n + half) * inverse >> 16 >> shift`.
struct Divisors {
    half: [u16; 64],
    inverse: [u16; 64],
    shift: [u16; 64],
}

impl Divisors {
    /// Exact for all numbers that `transform` gives, like the same method in libjpeg-turbo.
    fn new(quantization: &[u8; 64]) -> Self {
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

pub(crate) struct Encoder {
    /// 1 for gray, or 3.
    channels: usize,
    quantization: [[u8; 64]; 2],
    divisors: [Divisors; 2],
    codes: [Codes; 4],
}

/// Buffers of a thread.
#[derive(Default)]
pub(crate) struct Scratch {
    /// A row of blocks of luma and chroma, before and after the chroma is made smaller.
    planes: [Vec<u8>; 3],
    small: [Vec<u8>; 2],
}

impl Encoder {
    /// `quality` is the scale of libjpeg, 1 to 100.
    pub(crate) fn new(channels: usize, quality: u8) -> Self {
        let quality = i32::from(quality.clamp(1, 100));
        let scale = if quality < 50 {
            5000 / quality
        } else {
            200 - 2 * quality
        };
        let quantization = QUANTIZATION.map(|table| {
            table.map(|step| ((i32::from(step) * scale + 50) / 100).clamp(1, 255) as u8)
        });
        Self {
            channels,
            divisors: quantization.each_ref().map(Divisors::new),
            quantization,
            codes: HUFFMAN.map(|(counts, symbols)| {
                let mut codes = [(0, 0); 256];
                let mut symbols = symbols.iter();
                let mut code = 0;
                for (length, &count) in (1..).zip(&counts) {
                    for &symbol in symbols.by_ref().take(count.into()) {
                        codes[usize::from(symbol)] = (code, length);
                        code += 1;
                    }
                    code <<= 1;
                }
                codes
            }),
        }
    }

    /// The tables of every strip or tile, as the `JPEGTables` tag has them.
    pub(crate) fn tables(&self) -> Vec<u8> {
        let kinds = if self.channels == 1 { 1 } else { 2 };
        let mut out = vec![0xFF, 0xD8];
        for (index, table) in (0..).zip(&self.quantization[..kinds]) {
            out.extend([0xFF, 0xDB, 0, 67, index]);
            out.extend(ZIGZAG.iter().map(|&at| table[usize::from(at)]));
        }
        for (index, (counts, symbols)) in (0u8..).zip(&HUFFMAN[..2 * kinds]) {
            let length = 19 + symbols.len() as u8;
            out.extend([0xFF, 0xC4, 0, length, ((index % 2) << 4) | (index / 2)]);
            out.extend(counts);
            out.extend(*symbols);
        }
        out.extend([0xFF, 0xD9]);
        out
    }

    /// Appends an image to `out`. Its width and height fit in 16 bits.
    pub(crate) fn encode(
        &self,
        pixels: &[u8],
        width: usize,
        scratch: &mut Scratch,
        out: &mut Vec<u8>,
    ) {
        let height = pixels.len() / (width * self.channels);
        let colour = self.channels == 3;
        out.extend([0xFF, 0xD8, 0xFF, 0xC0, 0, 8 + 3 * self.channels as u8, 8]);
        out.extend((height as u16).to_be_bytes());
        out.extend((width as u16).to_be_bytes());
        out.push(self.channels as u8);
        for index in 0..self.channels as u8 {
            let sampling = if colour && index == 0 { 0x22 } else { 0x11 };
            out.extend([index + 1, sampling, index.min(1)]);
        }
        out.extend([
            0xFF,
            0xDA,
            0,
            6 + 2 * self.channels as u8,
            self.channels as u8,
        ]);
        for index in 0..self.channels as u8 {
            out.extend([index + 1, index.min(1) * 0x11]);
        }
        out.extend([0, 63, 0]);

        // Pixels of a unit in each direction.
        let unit = if colour { 16 } else { 8 };
        let stride = width.next_multiple_of(unit);
        let mut bits = Bits {
            out,
            buffer: 0,
            count: 0,
        };
        let mut last = [0; 3];
        for plane in &mut scratch.planes[..self.channels] {
            plane.resize(stride * unit, 0);
        }
        for band in pixels.chunks(width * self.channels * unit) {
            let rows = band.len() / (width * self.channels);
            for (y, row) in band.chunks_exact(width * self.channels).enumerate() {
                let line = y * stride..(y + 1) * stride;
                if colour {
                    let [luma, blue, red] = &mut scratch.planes;
                    let mut lines = [luma, blue, red].map(|plane| &mut plane[line.clone()]);
                    to_ycbcr(row, &mut lines);
                    for line in lines {
                        let edge = line[width - 1];
                        line[width..].fill(edge);
                    }
                } else {
                    let line = &mut scratch.planes[0][line];
                    line[..width].copy_from_slice(row);
                    line[width..].fill(row[width - 1]);
                }
            }
            // The last row again and again, below the image.
            for plane in &mut scratch.planes[..self.channels] {
                for y in rows..unit {
                    plane.copy_within((rows - 1) * stride..rows * stride, y * stride);
                }
            }

            if !colour {
                for x in (0..stride).step_by(8) {
                    self.block(&scratch.planes[0], stride, x, 0, &mut last[0], &mut bits);
                }
                continue;
            }
            let half = stride / 2;
            for (small, plane) in scratch.small.iter_mut().zip(&scratch.planes[1..]) {
                small.resize(half * 8, 0);
                let pairs = plane.chunks_exact(2 * stride).take(rows.div_ceil(2));
                for (out, rows) in small.chunks_exact_mut(half).zip(pairs) {
                    halve(rows.split_at(stride), out);
                }
                for y in rows.div_ceil(2)..8 {
                    small.copy_within((y - 1) * half..y * half, y * half);
                }
            }
            for x in (0..stride).step_by(16) {
                for (x, y) in [(x, 0), (x + 8, 0), (x, 8), (x + 8, 8)] {
                    if x >= width || y >= rows {
                        // Outside the image: a flat block, which costs a few bits.
                        bits.number(&self.codes[0], 0, 0);
                        bits.symbol(self.codes[1][0]);
                        continue;
                    }
                    let start = y * stride + x;
                    self.block(
                        &scratch.planes[0],
                        stride,
                        start,
                        0,
                        &mut last[0],
                        &mut bits,
                    );
                }
                for (small, last) in scratch.small.iter().zip(&mut last[1..]) {
                    self.block(small, half, x / 2, 1, last, &mut bits);
                }
            }
        }
        bits.finish();
        out.extend([0xFF, 0xD9]);
    }

    /// Codes the block of 8x8 samples at `start`. `kind` is 0 for luma and 1 for chroma.
    #[inline(always)]
    fn block(
        &self,
        plane: &[u8],
        stride: usize,
        start: usize,
        kind: usize,
        last: &mut i32,
        bits: &mut Bits<'_>,
    ) {
        let mut samples = [[0i16; 8]; 8];
        for (samples, source) in samples.iter_mut().zip(plane[start..].chunks(stride)) {
            for (sample, &value) in samples.iter_mut().zip(&source[..8]) {
                *sample = i16::from(value) - 128;
            }
        }
        let coefficients = transform(&samples);
        let values = quantize(&coefficients, &self.divisors[kind]);

        let (dc, ac) = (&self.codes[2 * kind], &self.codes[2 * kind + 1]);
        let first = i32::from(values[0]);
        bits.number(dc, 0, first - *last);
        *last = first;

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
        while natural != 0 {
            present |= 1 << ZIGZAG_PLACE[natural.trailing_zeros() as usize & 63];
            natural &= natural - 1;
        }
        let mut done = 0;
        while present != 0 {
            let at = present.trailing_zeros() as usize;
            let mut zeros = at - done - 1;
            while zeros >= 16 {
                bits.symbol(ac[0xF0]);
                zeros -= 16;
            }
            bits.number(
                ac,
                zeros << 4,
                values[usize::from(ZIGZAG[at & 63] & 63)].into(),
            );
            done = at;
            present &= present - 1;
        }
        if done < 63 {
            bits.symbol(ac[0]);
        }
    }
}

struct Bits<'a> {
    out: &'a mut Vec<u8>,
    buffer: u64,
    count: u32,
}

impl Bits<'_> {
    /// Writes at most 32 bits.
    #[inline(always)]
    fn put(&mut self, value: u32, length: u32) {
        self.buffer = self.buffer << length | u64::from(value);
        self.count += length;
        if self.count >= 32 {
            self.count -= 32;
            let word = (self.buffer >> self.count) as u32;
            // Whether a byte of the word may be 0xFF, which a 0 must follow.
            if word & !word.wrapping_add(0x0101_0101) & 0x8080_8080 != 0 {
                for byte in word.to_be_bytes() {
                    self.byte(byte);
                }
            } else {
                self.out.extend_from_slice(&word.to_be_bytes());
            }
        }
    }

    #[inline(always)]
    fn symbol(&mut self, (code, length): (u16, u8)) {
        self.put(code.into(), length.into());
    }

    fn byte(&mut self, byte: u8) {
        self.out.push(byte);
        if byte == 0xFF {
            self.out.push(0);
        }
    }

    /// Writes the code for a number of `run` and its size, then the number.
    #[inline(always)]
    fn number(&mut self, codes: &Codes, run: usize, number: i32) {
        let size = 32 - number.unsigned_abs().leading_zeros();
        // Negative numbers are stored minus 1, without their highest bits.
        let value = (number + (number >> 31)) as u32 & ((1 << size) - 1);
        let (code, length) = codes[(run | size as usize) & 255];
        self.put(u32::from(code) << size | value, u32::from(length) + size);
    }

    /// Fills the last byte with ones.
    fn finish(mut self) {
        let free = self.count.wrapping_neg() % 8;
        self.buffer = self.buffer << free | ((1 << free) - 1);
        self.count += free;
        while self.count > 0 {
            self.count -= 8;
            self.byte((self.buffer >> self.count) as u8);
        }
    }
}

/// Converts a row of RGB pixels, in fractions of 65536 like libjpeg.
fn to_ycbcr(row: &[u8], [luma, blue, red]: &mut [&mut [u8]; 3]) {
    const HALF: i32 = 32768;
    const MIDDLE: i32 = (128 << 16) + HALF - 1;
    let (pixels, rest) = row.as_chunks::<48>();
    let whole = pixels.len() * 16;
    let out = luma.as_chunks_mut::<16>().0.iter_mut();
    let out = out.zip(blue.as_chunks_mut::<16>().0);
    let out = out.zip(red.as_chunks_mut::<16>().0);
    let convert = |r: u8, g: u8, b: u8| {
        let [r, g, b] = [i32::from(r), i32::from(g), i32::from(b)];
        [
            ((19595 * r + 38470 * g + 7471 * b + HALF) >> 16) as u8,
            ((-11059 * r - 21709 * g + 32768 * b + MIDDLE) >> 16) as u8,
            ((32768 * r - 27439 * g - 5329 * b + MIDDLE) >> 16) as u8,
        ]
    };
    for (((y, cb), cr), pixels) in out.zip(pixels) {
        for i in 0..16 {
            [y[i], cb[i], cr[i]] = convert(pixels[3 * i], pixels[3 * i + 1], pixels[3 * i + 2]);
        }
    }
    for (i, &[r, g, b]) in (whole..).zip(rest.as_chunks::<3>().0) {
        [luma[i], blue[i], red[i]] = convert(r, g, b);
    }
}

/// Averages 2x2 samples. Like libjpeg, halves are rounded down then up in turns.
fn halve((above, below): (&[u8], &[u8]), out: &mut [u8]) {
    let above = above.as_chunks::<4>().0.iter();
    let below = below.as_chunks::<4>().0;
    let out = out.as_chunks_mut::<2>().0;
    for (out, (above, below)) in out.iter_mut().zip(above.zip(below)) {
        let sum = |at: usize| {
            u16::from(above[at])
                + u16::from(above[at + 1])
                + u16::from(below[at])
                + u16::from(below[at + 1])
        };
        *out = [((sum(0) + 1) >> 2) as u8, ((sum(2) + 2) >> 2) as u8];
    }
}

/// The place in zigzag order of each coefficient.
const ZIGZAG_PLACE: [u8; 64] = {
    let mut places = [0; 64];
    let mut at = 0;
    while at < 64 {
        places[ZIGZAG[at] as usize] = at as u8;
        at += 1;
    }
    places
};

/// Divides the coefficients, rounded to the nearest.
#[inline(always)]
fn quantize(coefficients: &[[i16; 8]; 8], divisors: &Divisors) -> [i16; 64] {
    let mut out = [0; 64];
    let values = coefficients.as_flattened();
    for at in 0..64 {
        let value = values[at];
        let sum = value.unsigned_abs() + divisors.half[at];
        let product = u32::from(sum) * u32::from(divisors.inverse[at]);
        let quotient = ((product >> 16) as u16 >> (divisors.shift[at] & 15)) as i16;
        out[at] = if value < 0 { -quotient } else { quotient };
    }
    out
}

/// The discrete cosine transform times 8, with the exact values of libjpeg's accurate one.
#[inline(always)]
fn transform(samples: &[[i16; 8]; 8]) -> [[i16; 8]; 8] {
    // Along the rows, then the columns.
    let rows = butterfly::<false>(&transpose(samples));
    butterfly::<true>(&transpose(&rows))
}

#[inline(always)]
fn transpose(block: &[[i16; 8]; 8]) -> [[i16; 8]; 8] {
    let mut out = [[0; 8]; 8];
    for (row, values) in block.iter().enumerate() {
        for (column, &value) in values.iter().enumerate() {
            out[column][row] = value;
        }
    }
    out
}

/// One pass over 8 columns at once. The first one keeps two more bits.
#[inline(always)]
fn butterfly<const LAST: bool>(input: &[[i16; 8]; 8]) -> [[i16; 8]; 8] {
    let shift = if LAST { 15 } else { 11 };
    let mut out = [[0; 8]; 8];
    for i in 0..8 {
        let value = |row: usize| i32::from(input[row][i]);
        let descale = |value: i32| ((value + (1 << (shift - 1))) >> shift) as i16;
        let whole = |value: i32| {
            if LAST {
                ((value + 2) >> 2) as i16
            } else {
                (value << 2) as i16
            }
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
