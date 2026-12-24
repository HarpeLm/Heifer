//! Decompression.

use crate::{
    DISTANCE_BASE, DISTANCE_EXTRA, Error, LENGTH_BASE, LENGTH_EXTRA, LENGTH_ORDER, adler32,
    fixed_lengths,
};

// Table entries. The low 6 bits are the bits to consume; an entry of 0 is a code nobody has.
/// A literal in bits 8..16.
const LITERAL: u32 = 1 << 31;
/// A second table at the index in bits 16..28, of `bits 8..12` bits.
const NESTED: u32 = 1 << 15;
const END_OF_BLOCK: u32 = 1 << 14;
// Otherwise a length or a distance: its base in bits 16.., and the bits of the code alone in
// bits 8..13 (the other bits to consume are the extra bits).

const LITERAL_BITS: u32 = 11;
const DISTANCE_BITS: u32 = 8;
// The tables of 11- and 8-bit first levels never need more than 2342 and 402 entries. Powers of
// two let the index be masked instead of checked.
type LiteralTable = [u32; 4096];
type DistanceTable = [u32; 512];

/// Fills `table` for the canonical code of `lengths`. `entry` gives the entry of a symbol whose
/// code has a number of bits left to consume.
fn build_table(
    table: &mut [u32],
    first_bits: u32,
    lengths: &[u8],
    entry: impl Fn(usize, u32) -> u32,
) -> Result<(), Error> {
    table.fill(0);
    let mut counts = [0i32; 16];
    for &length in lengths {
        counts[usize::from(length)] += 1;
    }
    counts[0] = 0;
    let longest = (1..16)
        .rev()
        .find(|&length| counts[length] != 0)
        .unwrap_or(0) as u32;
    let mut next = [0usize; 17];
    let mut left = 1;
    for length in 1..16 {
        left = left * 2 - counts[length];
        if left < 0 {
            return Err(Error::Corrupt);
        }
        next[length + 1] = next[length] + counts[length] as usize;
    }
    let mut sorted = [0u16; 288];
    for (symbol, &length) in lengths.iter().enumerate() {
        if length != 0 {
            sorted[next[usize::from(length)]] = symbol as u16;
            next[usize::from(length)] += 1;
        }
    }

    let first_size = 1usize << first_bits;
    let mut free = first_size;
    let mut code = 0u32;
    let mut symbols = sorted.iter().map(|&symbol| usize::from(symbol));
    // First-level slot, start and bits of the nested table being filled.
    let mut nested = (usize::MAX, 0, 0);
    for length in 1..=longest.max(first_bits) {
        if length <= first_bits {
            // The shorter codes, again with this bit set.
            let half = 1 << (length - 1);
            table.copy_within(..half, half);
        }
        while counts[length as usize] > 0 {
            let symbol = symbols.next().ok_or(Error::Corrupt)?;
            let reversed = (code.reverse_bits() >> (32 - length)) as usize;
            if length <= first_bits {
                table[reversed] = entry(symbol, length);
            } else {
                let slot = reversed & (first_size - 1);
                if nested.0 != slot {
                    // As many bits as the codes left under this slot need.
                    let mut bits = length - first_bits;
                    let mut room = 1 << bits;
                    while first_bits + bits < longest {
                        room -= counts[(first_bits + bits) as usize];
                        if room <= 0 {
                            break;
                        }
                        bits += 1;
                        room *= 2;
                    }
                    nested = (slot, free, bits);
                    free += 1 << bits;
                    if free > table.len() {
                        return Err(Error::Corrupt);
                    }
                    table[slot] = NESTED | (nested.1 as u32) << 16 | bits << 8 | first_bits;
                }
                let rest = length - first_bits;
                for slot in (reversed >> first_bits..1 << nested.2).step_by(1 << rest) {
                    table[nested.1 + slot] = entry(symbol, rest);
                }
            }
            counts[length as usize] -= 1;
            code += 1;
        }
        code <<= 1;
    }
    Ok(())
}

fn build_literals(table: &mut LiteralTable, lengths: &[u8]) -> Result<(), Error> {
    build_table(table, LITERAL_BITS, lengths, |symbol, bits| match symbol {
        0..256 => LITERAL | (symbol as u32) << 8 | bits,
        256 => END_OF_BLOCK | bits,
        257..286 => with_extra(LENGTH_BASE[symbol - 257], LENGTH_EXTRA[symbol - 257], bits),
        _ => 0,
    })
}

fn build_distances(table: &mut DistanceTable, lengths: &[u8]) -> Result<(), Error> {
    build_table(table, DISTANCE_BITS, lengths, |symbol, bits| {
        DISTANCE_BASE
            .get(symbol)
            .map_or(0, |&base| with_extra(base, DISTANCE_EXTRA[symbol], bits))
    })
}

fn with_extra(base: u16, extra: u8, bits: u32) -> u32 {
    u32::from(base) << 16 | bits << 8 | (bits + u32::from(extra))
}

/// LSB-first bits. Past the end of the input it gives zeros, and counts them.
struct Bits<'a> {
    input: &'a [u8],
    position: usize,
    buffer: u64,
    count: u32,
    /// Bytes made up after the end of the input.
    missing: usize,
}

impl Bits<'_> {
    /// Makes at least 56 bits available.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(bytes) = self
            .input
            .get(self.position..)
            .and_then(|rest| rest.first_chunk::<8>())
        {
            self.buffer |= u64::from_le_bytes(*bytes) << (self.count & 63);
            self.position += ((63 - self.count) >> 3) as usize;
            self.count |= 56;
        } else {
            self.refill_at_end();
        }
    }

    #[cold]
    fn refill_at_end(&mut self) {
        while self.count < 56 {
            match self.input.get(self.position) {
                Some(&byte) => {
                    self.buffer |= u64::from(byte) << self.count;
                    self.position += 1;
                }
                None => self.missing += 1,
            }
            self.count += 8;
        }
    }

    #[inline(always)]
    fn skip(&mut self, bits: u32) {
        self.buffer >>= bits;
        self.count -= bits;
    }

    /// Skips the bits of a table entry: its low 6 bits, which a shift needs no mask for.
    #[inline(always)]
    fn skip_entry(&mut self, entry: u32) {
        self.buffer >>= entry & 63;
        self.count -= entry & 63;
    }

    /// The next `bits` bits, of those a refill has made available.
    #[inline(always)]
    fn take(&mut self, bits: u32) -> usize {
        let value = self.buffer & ((1 << bits) - 1);
        self.skip(bits);
        value as usize
    }

    /// Whether more bits were consumed than the input has.
    fn overrun(&self) -> bool {
        self.missing * 8 > self.count as usize
    }

    /// Goes back to the first whole byte not consumed, and gives the input from there.
    fn align(&mut self) -> usize {
        self.position = (self.position + self.missing).saturating_sub(self.count as usize / 8);
        (self.buffer, self.count, self.missing) = (0, 0, 0);
        self.position
    }
}

/// The Deflate data of `input`, and whether they are in a zlib stream.
fn body(input: &[u8]) -> (&[u8], bool) {
    match input {
        [method, flags, rest @ ..]
            if method & 15 == 8
                && method >> 4 < 8
                && flags & 32 == 0
                && u16::from_be_bytes([*method, *flags]) % 31 == 0 =>
        {
            (rest, true)
        }
        _ => (input, false),
    }
}

/// Checks the checksum at `end` of a zlib stream.
fn check(input: &[u8], end: usize, out: &[u8]) -> Result<(), Error> {
    let sum = input.get(end..).and_then(|rest| rest.first_chunk::<4>());
    // Some writers leave the checksum out; a wrong one means damaged data.
    if sum.is_some_and(|sum| u32::from_be_bytes(*sum) != adler32(out)) {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Decompresses a zlib stream, or a bare Deflate one, until `out` is full.
pub fn decode(input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let (input, zlib) = body(input);
    let (length, end) = inflate(input, out)?;
    if length < out.len() {
        return Err(Error::Corrupt);
    }
    match end {
        Some(end) if zlib => check(input, end, out),
        _ => Ok(()),
    }
}

/// Decompresses a whole zlib stream, or a bare Deflate one, of at most `most` bytes.
pub fn decode_to_vec(input: &[u8], most: usize) -> Result<Vec<u8>, Error> {
    let (input, zlib) = body(input);
    let mut out = Vec::new();
    // One byte more than allowed tells a stream that is too long from one that just fits.
    let limit = most.saturating_add(1);
    let mut size = input.len().saturating_mul(4).max(1024);
    loop {
        out.resize(size.min(limit), 0);
        let (length, end) = inflate(input, &mut out)?;
        if let Some(end) = end.filter(|_| length <= most) {
            out.truncate(length);
            if zlib {
                check(input, end, &out)?;
            }
            return Ok(out);
        }
        if size >= limit {
            return Err(Error::TooLarge);
        }
        size = size.saturating_mul(4);
    }
}

/// Decompresses into `out`, and gives the number of bytes written, with the length of the Deflate
/// stream if it ends there.
fn inflate(input: &[u8], out: &mut [u8]) -> Result<(usize, Option<usize>), Error> {
    let mut bits = Bits {
        input,
        position: 0,
        buffer: 0,
        count: 0,
        missing: 0,
    };
    let mut literals: LiteralTable = [0; 4096];
    let mut distances: DistanceTable = [0; 512];
    let mut at = 0;
    loop {
        bits.refill();
        let last = bits.take(1) == 1;
        match bits.take(2) {
            0 => {
                let start = bits.align();
                let rest = input.get(start..).ok_or(Error::Corrupt)?;
                let (header, rest) = rest.split_first_chunk::<4>().ok_or(Error::Corrupt)?;
                let length = u16::from_le_bytes([header[0], header[1]]);
                if length != !u16::from_le_bytes([header[2], header[3]]) {
                    return Err(Error::Corrupt);
                }
                let length = usize::from(length);
                let taken = length.min(out.len() - at);
                let bytes = rest.get(..taken).ok_or(Error::Corrupt)?;
                out[at..at + taken].copy_from_slice(bytes);
                at += taken;
                if taken < length {
                    return Ok((out.len(), None));
                }
                bits.position += 4 + length;
            }
            kind @ (1 | 2) => {
                if kind == 1 {
                    build_literals(&mut literals, &fixed_lengths())?;
                    build_distances(&mut distances, &[5; 30])?;
                } else {
                    read_tables(&mut bits, &mut literals, &mut distances)?;
                }
                let full = block(&mut bits, &literals, &distances, out, &mut at)?;
                if bits.overrun() {
                    return Err(Error::Corrupt);
                }
                if full {
                    return Ok((out.len(), None));
                }
            }
            _ => return Err(Error::Corrupt),
        }
        if last {
            break;
        }
    }
    Ok((at, Some(bits.align())))
}

fn read_tables(
    bits: &mut Bits<'_>,
    literals: &mut LiteralTable,
    distances: &mut DistanceTable,
) -> Result<(), Error> {
    let literal_count = bits.take(5) + 257;
    let distance_count = bits.take(5) + 1;
    let length_count = bits.take(4) + 4;
    if literal_count > 286 {
        return Err(Error::Corrupt);
    }
    let mut lengths = [0u8; 19];
    for &symbol in &LENGTH_ORDER[..length_count] {
        bits.refill();
        lengths[symbol] = bits.take(3) as u8;
    }
    let mut table = [0u32; 128];
    build_table(&mut table, 7, &lengths, |symbol, bits| {
        (symbol as u32) << 8 | bits
    })?;
    let total = literal_count + distance_count;
    let mut lengths = [0u8; 286 + 32];
    let mut index = 0;
    while index < total {
        bits.refill();
        let entry = table[(bits.buffer & 127) as usize];
        if entry == 0 {
            return Err(Error::Corrupt);
        }
        bits.skip(entry & 31);
        let (value, repeat) = match entry >> 8 {
            16 if index == 0 => return Err(Error::Corrupt),
            16 => (lengths[index - 1], 3 + bits.take(2)),
            17 => (0, 3 + bits.take(3)),
            18 => (0, 11 + bits.take(7)),
            length => (length as u8, 1),
        };
        if index + repeat > total {
            return Err(Error::Corrupt);
        }
        lengths[index..index + repeat].fill(value);
        index += repeat;
    }
    build_literals(literals, &lengths[..literal_count])?;
    build_distances(distances, &lengths[literal_count..total])
}

/// Decodes the symbols of a block. Gives true if `out` was full before its end.
fn block(
    bits: &mut Bits<'_>,
    literals: &LiteralTable,
    distances: &DistanceTable,
    out: &mut [u8],
    position: &mut usize,
) -> Result<bool, Error> {
    let first = |bits: &Bits<'_>| literals[(bits.buffer & ((1 << LITERAL_BITS) - 1)) as usize];
    let mut at = *position;
    bits.refill();
    let mut entry = first(bits);
    // Each turn starts with at least 56 bits, `entry` included.
    loop {
        if entry & LITERAL != 0 {
            // Four lookups of literals take 44 bits, and leave the 11 of the next one.
            for _ in 0..4 {
                let Some(target) = out.get_mut(at) else {
                    return Ok(true);
                };
                *target = (entry >> 8) as u8;
                at += 1;
                bits.skip_entry(entry);
                entry = first(bits);
                if entry & LITERAL == 0 {
                    break;
                }
            }
            bits.refill();
            if entry & LITERAL != 0 {
                continue;
            }
        }

        if entry & (NESTED | END_OF_BLOCK) != 0 {
            if entry & NESTED != 0 {
                bits.skip(LITERAL_BITS);
                let index = (entry >> 16 & 0xFFF) as usize;
                let mask = (1u64 << (entry >> 8 & 15)) - 1;
                entry = literals[(index + (bits.buffer & mask) as usize) & 4095];
                if entry & LITERAL != 0 {
                    let Some(target) = out.get_mut(at) else {
                        return Ok(true);
                    };
                    *target = (entry >> 8) as u8;
                    at += 1;
                    bits.skip_entry(entry);
                    bits.refill();
                    entry = first(bits);
                    continue;
                }
            }
            if entry & END_OF_BLOCK != 0 {
                bits.skip_entry(entry);
                *position = at;
                return Ok(false);
            }
        }
        if entry == 0 {
            return Err(Error::Corrupt);
        }
        let length = value(bits, entry);

        let mut code = distances[(bits.buffer & ((1 << DISTANCE_BITS) - 1)) as usize];
        if code & NESTED != 0 {
            bits.skip(DISTANCE_BITS);
            let index = (code >> 16 & 0xFFF) as usize;
            let mask = (1u64 << (code >> 8 & 15)) - 1;
            code = distances[(index + (bits.buffer & mask) as usize) & 511];
        }
        if code == 0 {
            return Err(Error::Corrupt);
        }
        let distance = value(bits, code);
        if distance > at {
            return Err(Error::Corrupt);
        }
        // Before the copy, so that the processor does both at once.
        bits.refill();
        entry = first(bits);
        let end = at + length;
        if end + 32 <= out.len() {
            copy(out, at, distance, end);
        } else {
            for to in at..end.min(out.len()) {
                out[to] = out[to - distance];
            }
            if end > out.len() {
                return Ok(true);
            }
        }
        at = end;
    }
}

/// The length or distance of `entry`: its base plus the extra bits that follow its code.
#[inline(always)]
fn value(bits: &mut Bits<'_>, entry: u32) -> usize {
    let code = entry >> 8 & 31;
    let extra = bits.buffer & ((1 << (entry & 31)) - 1);
    bits.skip_entry(entry);
    (entry >> 16) as usize + (extra >> code) as usize
}

/// Repeats from `at` to `end` the bytes found `distance` before. It may write up to 32 bytes past
/// `end`, which the next symbols overwrite.
///
/// It panics if `distance` is 0 or more than `at`, or if fewer than 32 bytes follow `end`.
#[inline(always)]
pub fn copy(out: &mut [u8], at: usize, distance: usize, end: usize) {
    let from = at - distance;
    let mut to = at;
    if distance >= 16 {
        // Few matches are longer than 32 bytes: the loop hardly ever surprises the processor.
        loop {
            out.copy_within(to - distance..to - distance + 16, to);
            out.copy_within(to - distance + 16..to - distance + 32, to + 16);
            to += 32;
            if to >= end {
                return;
            }
        }
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&out[from..from + 16]);
    // Fill 16 bytes with the pattern, then write them in steps of a multiple of its size.
    let mut pattern = u128::from_le_bytes(bytes) & ((1 << (8 * distance)) - 1);
    let mut size = distance;
    while size < 16 {
        pattern |= pattern << (8 * size);
        size *= 2;
    }
    let step = 16 - 16 % distance;
    while to < end {
        out[to..to + 16].copy_from_slice(&pattern.to_le_bytes());
        to += step;
    }
}
