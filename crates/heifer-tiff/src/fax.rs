//! CCITT bilevel compression: modified Huffman (TIFF compression 2), T.4 (3) and T.6 (4).

use std::sync::OnceLock;

use crate::error::Error;

/// Codes of the run lengths 0 to 63, then of the multiples of 64 up to 2560: number of bits and
/// value.
type Codes = [(u8, u16); 104];

#[rustfmt::skip]
const WHITE: Codes = [
    (8, 0x35), (6, 0x7), (4, 0x7), (4, 0x8), (4, 0xb), (4, 0xc), (4, 0xe), (4, 0xf), (5, 0x13),
    (5, 0x14), (5, 0x7), (5, 0x8), (6, 0x8), (6, 0x3), (6, 0x34), (6, 0x35), (6, 0x2a), (6, 0x2b),
    (7, 0x27), (7, 0xc), (7, 0x8), (7, 0x17), (7, 0x3), (7, 0x4), (7, 0x28), (7, 0x2b), (7, 0x13),
    (7, 0x24), (7, 0x18), (8, 0x2), (8, 0x3), (8, 0x1a), (8, 0x1b), (8, 0x12), (8, 0x13),
    (8, 0x14), (8, 0x15), (8, 0x16), (8, 0x17), (8, 0x28), (8, 0x29), (8, 0x2a), (8, 0x2b),
    (8, 0x2c), (8, 0x2d), (8, 0x4), (8, 0x5), (8, 0xa), (8, 0xb), (8, 0x52), (8, 0x53), (8, 0x54),
    (8, 0x55), (8, 0x24), (8, 0x25), (8, 0x58), (8, 0x59), (8, 0x5a), (8, 0x5b), (8, 0x4a),
    (8, 0x4b), (8, 0x32), (8, 0x33), (8, 0x34), (5, 0x1b), (5, 0x12), (6, 0x17), (7, 0x37),
    (8, 0x36), (8, 0x37), (8, 0x64), (8, 0x65), (8, 0x68), (8, 0x67), (9, 0xcc), (9, 0xcd),
    (9, 0xd2), (9, 0xd3), (9, 0xd4), (9, 0xd5), (9, 0xd6), (9, 0xd7), (9, 0xd8), (9, 0xd9),
    (9, 0xda), (9, 0xdb), (9, 0x98), (9, 0x99), (9, 0x9a), (6, 0x18), (9, 0x9b), (11, 0x8),
    (11, 0xc), (11, 0xd), (12, 0x12), (12, 0x13), (12, 0x14), (12, 0x15), (12, 0x16), (12, 0x17),
    (12, 0x1c), (12, 0x1d), (12, 0x1e), (12, 0x1f),
];

#[rustfmt::skip]
const BLACK: Codes = [
    (10, 0x37), (3, 0x2), (2, 0x3), (2, 0x2), (3, 0x3), (4, 0x3), (4, 0x2), (5, 0x3), (6, 0x5),
    (6, 0x4), (7, 0x4), (7, 0x5), (7, 0x7), (8, 0x4), (8, 0x7), (9, 0x18), (10, 0x17), (10, 0x18),
    (10, 0x8), (11, 0x67), (11, 0x68), (11, 0x6c), (11, 0x37), (11, 0x28), (11, 0x17), (11, 0x18),
    (12, 0xca), (12, 0xcb), (12, 0xcc), (12, 0xcd), (12, 0x68), (12, 0x69), (12, 0x6a),
    (12, 0x6b), (12, 0xd2), (12, 0xd3), (12, 0xd4), (12, 0xd5), (12, 0xd6), (12, 0xd7),
    (12, 0x6c), (12, 0x6d), (12, 0xda), (12, 0xdb), (12, 0x54), (12, 0x55), (12, 0x56),
    (12, 0x57), (12, 0x64), (12, 0x65), (12, 0x52), (12, 0x53), (12, 0x24), (12, 0x37),
    (12, 0x38), (12, 0x27), (12, 0x28), (12, 0x58), (12, 0x59), (12, 0x2b), (12, 0x2c),
    (12, 0x5a), (12, 0x66), (12, 0x67), (10, 0xf), (12, 0xc8), (12, 0xc9), (12, 0x5b), (12, 0x33),
    (12, 0x34), (12, 0x35), (13, 0x6c), (13, 0x6d), (13, 0x4a), (13, 0x4b), (13, 0x4c),
    (13, 0x4d), (13, 0x72), (13, 0x73), (13, 0x74), (13, 0x75), (13, 0x76), (13, 0x77),
    (13, 0x52), (13, 0x53), (13, 0x54), (13, 0x55), (13, 0x5a), (13, 0x5b), (13, 0x64),
    (13, 0x65), (11, 0x8), (11, 0xc), (11, 0xd), (12, 0x12), (12, 0x13), (12, 0x14), (12, 0x15),
    (12, 0x16), (12, 0x17), (12, 0x1c), (12, 0x1d), (12, 0x1e), (12, 0x1f),
];

/// Longest run length code.
const RUN_BITS: u32 = 13;

/// For the next 13 bits, the run length and the number of bits of its code; 0 bits for none.
type RunTable = Vec<(u16, u8)>;

fn run_tables() -> &'static [RunTable; 2] {
    static TABLES: OnceLock<[RunTable; 2]> = OnceLock::new();
    TABLES.get_or_init(|| {
        [&WHITE, &BLACK].map(|codes| {
            let mut table = vec![(0, 0); 1 << RUN_BITS];
            for (index, &(bits, code)) in (0u16..).zip(codes) {
                let run = if index < 64 { index } else { (index - 63) * 64 };
                let free = RUN_BITS - u32::from(bits);
                let start = usize::from(code) << free;
                table[start..start + (1 << free)].fill((run, bits));
            }
            table
        })
    })
}

/// Which of the CCITT codings a strip uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coding {
    /// Compression 2: rows of run lengths, each starting on a byte.
    Rows,
    /// Compression 3: rows separated by end-of-line codes, some of them coded against the row
    /// above if `two_dimensional`.
    Group3 { two_dimensional: bool },
    /// Compression 4: every row is coded against the row above.
    Group4,
}

/// Decodes rows of `width` bits into `out`, each padded to a whole byte. Black is 1. A strip that
/// ends early with an end-of-data code leaves the other rows white.
pub(crate) fn decode(
    input: &[u8],
    coding: Coding,
    width: usize,
    out: &mut [u8],
) -> Result<(), Error> {
    let tables = run_tables();
    let mut bits = Bits {
        input,
        position: 0,
        buffer: 0,
        count: 0,
        missing: 0,
    };
    out.fill(0);
    // Where the colour changes in the row above and in this one: to black at even indices.
    let mut above: Vec<usize> = Vec::new();
    let mut changes: Vec<usize> = Vec::new();
    for row in out.chunks_exact_mut(width.div_ceil(8)) {
        let against_above = match coding {
            Coding::Rows => {
                bits.align();
                false
            }
            Coding::Group3 { two_dimensional } => {
                let line = bits.end_of_line();
                let one_dimensional = !(line && two_dimensional) || bits.take(1) == 1;
                // Two end-of-line codes in a row end the data.
                if line && bits.peek(12) == 1 {
                    break;
                }
                !one_dimensional
            }
            Coding::Group4 => {
                if bits.peek(12) == 1 {
                    break;
                }
                true
            }
        };
        changes.clear();
        if against_above {
            read_against(&mut bits, tables, width, &above, &mut changes)?;
        } else {
            let mut at = 0;
            while at < width {
                at += read_run(&mut bits, &tables[changes.len() % 2])?;
                changes.push(at);
            }
        }
        if bits.missing * 8 > bits.count as usize {
            return Err(Error::Decompression);
        }
        for black in changes.chunks(2) {
            let end = black.get(1).map_or(width, |&end| end.min(width));
            fill(row, black[0].min(width), end);
        }
        std::mem::swap(&mut above, &mut changes);
    }
    Ok(())
}

/// Reads a row coded against the row above (T.4 section 4.2, T.6).
fn read_against(
    bits: &mut Bits<'_>,
    tables: &[RunTable; 2],
    width: usize,
    above: &[usize],
    changes: &mut Vec<usize>,
) -> Result<(), Error> {
    let change = |index: usize| above.get(index).map_or(width, |&at| at.min(width));
    let mut at = 0;
    // The change of the row above that the next code refers to: the first one after `at` towards
    // the other colour. Its parity is the current colour.
    let mut index = 0;
    while at < width {
        // At the start of the row, a change on the first pixel counts as after it.
        while change(index) <= at && change(index) < width && (at > 0 || !changes.is_empty()) {
            index += 2;
        }
        let reference = change(index);
        let code = bits.peek(7);
        let (length, offset) = match code {
            0b100_0000.. => (1, 0),
            0b011_0000.. => (3, 1),
            0b010_0000.. => (3, -1),
            0b001_0000.. => {
                bits.skip(3);
                for colour in [index % 2, 1 - index % 2] {
                    at += read_run(bits, &tables[colour])?;
                    changes.push(at);
                }
                continue;
            }
            0b000_1000.. => {
                bits.skip(4);
                at = change(index + 1);
                index += 2;
                // Nothing changed, but the start of the row is behind.
                if at == 0 {
                    return Err(Error::Decompression);
                }
                continue;
            }
            0b000_0110.. => (6, 2),
            0b000_0100.. => (6, -2),
            0b000_0011 => (7, 3),
            0b000_0010 => (7, -3),
            _ => return Err(Error::Decompression),
        };
        bits.skip(length);
        let end = reference
            .checked_add_signed(offset)
            .filter(|&end| end >= at && end <= width)
            .ok_or(Error::Decompression)?;
        // A row may start with a run of no white pixel, but every later run has a pixel.
        at = end;
        changes.push(at);
        // The other colour refers to the changes in between, from the one just before.
        index = if index > 0 { index - 1 } else { 1 };
    }
    Ok(())
}

/// Reads a run: any number of multiples of 64, then a length below 64.
fn read_run(bits: &mut Bits<'_>, table: &RunTable) -> Result<usize, Error> {
    let mut run = 0;
    loop {
        let (length, count) = table[bits.peek(RUN_BITS) as usize];
        if count == 0 || run > 1 << 24 {
            return Err(Error::Decompression);
        }
        bits.skip(u32::from(count));
        run += usize::from(length);
        if length < 64 {
            return Ok(run);
        }
    }
}

/// Sets the bits `start..end` of `row`.
fn fill(row: &mut [u8], start: usize, end: usize) {
    if start >= end {
        return;
    }
    let (first, last) = (start / 8, (end - 1) / 8);
    let head = 0xFF >> (start % 8);
    let tail = 0xFF << (7 - (end - 1) % 8);
    if first == last {
        row[first] |= head & tail;
    } else {
        row[first] |= head;
        row[first + 1..last].fill(0xFF);
        row[last] |= tail;
    }
}

/// Appends rows of `width` samples, 0 for black and 255 for white, to `out`. Fails on any other
/// value.
pub(crate) fn encode(
    pixels: &[u8],
    coding: Coding,
    width: usize,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut bits = Writer {
        out,
        buffer: 0,
        count: 0,
    };
    let mut above = vec![width];
    let mut changes = Vec::new();
    for row in pixels.chunks_exact(width) {
        find_changes(row, &mut changes)?;
        match coding {
            Coding::Rows => bits.align(),
            Coding::Group3 { .. } => bits.put(END_OF_LINE, 12),
            Coding::Group4 => {
                write_against(&mut bits, &above, &changes, width);
                std::mem::swap(&mut above, &mut changes);
                continue;
            }
        }
        let mut start = 0;
        for (index, &end) in changes.iter().enumerate() {
            bits.run([&WHITE, &BLACK][index % 2], end - start);
            start = end;
        }
    }
    if coding == Coding::Group4 {
        // The end of the data.
        bits.put(END_OF_LINE, 12);
        bits.put(END_OF_LINE, 12);
    }
    bits.align();
    Ok(())
}

const END_OF_LINE: u32 = 1;

/// Finds where the colour changes in a row, to black at even indices. The width ends the list.
fn find_changes(row: &[u8], changes: &mut Vec<usize>) -> Result<(), Error> {
    changes.clear();
    // All ones after a black sample.
    let mut black = 0u64;
    let (blocks, rest) = row.as_chunks::<64>();
    for (index, samples) in blocks.iter().enumerate() {
        let colour = !(black as u8);
        if samples
            .iter()
            .fold(0, |all, sample| all | (sample ^ colour))
            != 0
        {
            black = block_changes(samples, black, 64 * index, changes)?;
        }
    }
    if !rest.is_empty() {
        // The samples after the end go on in the last colour.
        let mut samples = [rest[rest.len() - 1]; 64];
        samples[..rest.len()].copy_from_slice(rest);
        block_changes(&samples, black, 64 * blocks.len(), changes)?;
    }
    changes.push(row.len());
    Ok(())
}

/// Adds the changes of colour in the samples at `start`, and gives the colour of the last one.
fn block_changes(
    samples: &[u8; 64],
    black: u64,
    start: usize,
    changes: &mut Vec<usize>,
) -> Result<u64, Error> {
    let mut bits = 0u64;
    let mut other = 0;
    for (index, samples) in samples.as_chunks::<8>().0.iter().enumerate() {
        let samples = u64::from_le_bytes(*samples);
        let white = samples & 0x0101_0101_0101_0101;
        other |= white.wrapping_mul(255) ^ samples;
        bits |= (white.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (8 * index);
    }
    if other != 0 {
        return Err(Error::InvalidImage(
            "fax needs samples that are black or white",
        ));
    }
    let bits = !bits;
    let mut different = bits ^ (bits << 1 | black & 1);
    while different != 0 {
        changes.push(start + different.trailing_zeros() as usize);
        different &= different - 1;
    }
    Ok(((bits as i64) >> 63) as u64)
}

/// Codes a row against the row above (T.4 section 4.2, T.6).
fn write_against(bits: &mut Writer<'_>, above: &[usize], changes: &[usize], width: usize) {
    let change = |list: &[usize], index: usize| list.get(index).copied().unwrap_or(width);
    let mut at = 0;
    // The next change of this row, whose parity is the current colour, and the first one of the
    // row above that is after `at` and towards the other colour.
    let mut next = 0;
    let mut index = 0;
    // The first pixel counts as after the start of the row.
    let mut first = true;
    while at < width {
        while change(above, index) <= at && change(above, index) < width && !first {
            index += 2;
        }
        let (reference, end) = (change(above, index), change(changes, next));
        let below = change(above, index + 1);
        if below < end {
            // Both changes of the row above come first: they have no part here.
            bits.put(0b0001, 4);
            at = below;
        } else {
            let vertical = match end as i64 - reference as i64 {
                0 => Some((0b1, 1)),
                1 => Some((0b011, 3)),
                -1 => Some((0b010, 3)),
                2 => Some((0b00_0011, 6)),
                -2 => Some((0b00_0010, 6)),
                3 => Some((0b000_0011, 7)),
                -3 => Some((0b000_0010, 7)),
                _ => None,
            };
            if let Some((code, length)) = vertical {
                bits.put(code, length);
                at = end;
                next += 1;
                index = if index > 0 { index - 1 } else { 1 };
            } else {
                bits.put(0b001, 3);
                let last = change(changes, next + 1);
                let codes = [&WHITE, &BLACK];
                bits.run(codes[next % 2], end - at);
                bits.run(codes[1 - next % 2], last - end);
                at = last;
                next += 2;
            }
        }
        first = false;
    }
}

/// Bits written from the most significant one down.
struct Writer<'a> {
    out: &'a mut Vec<u8>,
    buffer: u64,
    count: u32,
}

impl Writer<'_> {
    /// Writes at most 32 bits.
    fn put(&mut self, value: u32, length: u32) {
        self.buffer = self.buffer << length | u64::from(value);
        self.count += length;
        if self.count >= 32 {
            self.count -= 32;
            let word = (self.buffer >> self.count) as u32;
            self.out.extend_from_slice(&word.to_be_bytes());
        }
    }

    /// Writes a run: as many multiples of 64 as it takes, then a length below 64.
    fn run(&mut self, codes: &Codes, mut length: usize) {
        while length >= 64 {
            let part = (length / 64).min(40);
            let (bits, code) = codes[63 + part];
            self.put(code.into(), bits.into());
            length -= 64 * part;
        }
        let (bits, code) = codes[length];
        self.put(code.into(), bits.into());
    }

    /// Fills the last byte with zeros.
    fn align(&mut self) {
        self.put(0, self.count.wrapping_neg() % 8);
        while self.count > 0 {
            self.count -= 8;
            self.out.push((self.buffer >> self.count) as u8);
        }
    }
}

/// MSB-first bits. Past the end of the input it gives zeros, and counts them.
struct Bits<'a> {
    input: &'a [u8],
    position: usize,
    /// The next bits, from the most significant one down.
    buffer: u64,
    count: u32,
    /// Bytes made up after the end of the input.
    missing: usize,
}

impl Bits<'_> {
    /// The next `count` bits, at most 13.
    #[inline]
    fn peek(&mut self, count: u32) -> u32 {
        if self.count < count {
            if let Some(bytes) = self
                .input
                .get(self.position..)
                .and_then(|rest| rest.first_chunk::<4>())
            {
                self.buffer |= u64::from(u32::from_be_bytes(*bytes)) << (32 - self.count);
                self.position += 4;
                self.count += 32;
            } else {
                while self.count <= 56 {
                    match self.input.get(self.position) {
                        Some(&byte) => {
                            self.buffer |= u64::from(byte) << (56 - self.count);
                            self.position += 1;
                        }
                        None => self.missing += 1,
                    }
                    self.count += 8;
                }
            }
        }
        (self.buffer >> (64 - count)) as u32
    }

    /// Skips bits that were peeked at.
    #[inline]
    fn skip(&mut self, count: u32) {
        self.buffer <<= count;
        self.count -= count;
    }

    fn take(&mut self, count: u32) -> u32 {
        let value = self.peek(count);
        self.skip(count);
        value
    }

    /// Skips to a whole byte.
    fn align(&mut self) {
        self.skip(self.count % 8);
    }

    /// Skips an end-of-line code and the zeros that fill the space before it, if there is one.
    fn end_of_line(&mut self) -> bool {
        if self.peek(11) != 0 {
            return false;
        }
        while self.peek(1) == 0 {
            if self.missing * 8 >= self.count as usize {
                return false;
            }
            self.skip(1);
        }
        self.skip(1);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_found_across_blocks() {
        let mut state = 1u32;
        for width in 1..200 {
            // Runs of 1 to 90 samples, the first one white or black.
            let mut row = Vec::new();
            let mut colour = if width % 2 == 0 { 255 } else { 0 };
            while row.len() < width {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let run = if state >> 31 == 0 { 3 } else { 90 };
                row.resize(row.len() + 1 + (state >> 8) as usize % run, colour);
                colour = !colour;
            }
            row.truncate(width);
            let mut last = 255;
            let mut expected: Vec<usize> = Vec::new();
            for (at, &sample) in row.iter().enumerate() {
                if sample != last {
                    expected.push(at);
                }
                last = sample;
            }
            expected.push(width);
            let mut changes = Vec::new();
            find_changes(&row, &mut changes).unwrap();
            assert_eq!(changes, expected, "width {width}");
            // Neither black nor white.
            row[width - 1] ^= 4;
            assert!(find_changes(&row, &mut changes).is_err(), "width {width}");
        }
    }
}
