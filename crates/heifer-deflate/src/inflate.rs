//! Decompression.

use crate::{
    DISTANCE_BASE, DISTANCE_EXTRA, Error, LENGTH_BASE, LENGTH_EXTRA, LENGTH_ORDER, adler32_from,
    fixed_lengths,
};

// Table entries. The low 6 bits are the bits to consume; an entry of 0 is a code nobody has.
/// A literal in bits 8..16.
const LITERAL: u32 = 1 << 31;
/// Another one after it, in bits 16..24; the bits of the first one alone are in bits 24..28.
const PAIR: u32 = 1 << 30;
/// A second table at the index in bits 16..28, of `bits 8..12` bits.
const NESTED: u32 = 1 << 15;
const END_OF_BLOCK: u32 = 1 << 14;
// Otherwise a length or a distance: its base in bits 16.., and the bits of the code alone in
// bits 8..13 (the other bits to consume are the extra bits).

const LITERAL_BITS: u32 = 11;
const DISTANCE_BITS: u32 = 8;
/// Pairs of literals are worth their time if so many of 32768 lookups find one.
const CHANCE: u32 = 16000;
/// And if so many bytes are left to read.
const INPUT: usize = 4096;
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
    if left > 0 {
        // Nothing writes the entries of the codes that nobody has.
        table.fill(0);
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

/// With pairs of literals if `input` bytes are enough for them; it gives whether it made them.
fn build_literals(table: &mut LiteralTable, lengths: &[u8], input: usize) -> Result<bool, Error> {
    build_table(table, LITERAL_BITS, lengths, |symbol, bits| match symbol {
        0..256 => LITERAL | (symbol as u32) << 8 | bits,
        256 => END_OF_BLOCK | bits,
        257..286 => with_extra(LENGTH_BASE[symbol - 257], LENGTH_EXTRA[symbol - 257], bits),
        _ => 0,
    })?;
    // How many of 32768 symbols are literals with codes of each length, if the code suits the data.
    let mut shares = [0u32; 16];
    for &length in &lengths[..256] {
        shares[usize::from(length)] += 1 << 15 >> length;
    }
    // How often a literal follows another one, and both codes fit.
    let first = 1..LITERAL_BITS as usize;
    let chance: u32 = first
        .map(|bits| {
            let second: u32 = shares[1..=LITERAL_BITS as usize - bits].iter().sum();
            (shares[bits] * second) >> 15
        })
        .sum();
    let pairs = chance > CHANCE && input >= INPUT;
    if pairs {
        // From the end on, since the second literal is at a lower index. The bits above it are
        // zeros there, but a code that fits does not depend on them.
        for index in (0..1 << LITERAL_BITS).rev() {
            let entry = table[index];
            let bits = entry & 63;
            let second = table[index >> bits];
            // Without a branch, which would often be mispredicted.
            let fits = bits + (second & 63) <= LITERAL_BITS;
            let pair = entry & second & LITERAL != 0;
            let both = (entry | PAIR | (second & 0xFF00) << 8 | bits << 24) + (second & 63);
            table[index] = if pair & fits { both } else { entry };
        }
    }
    Ok(pairs)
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
#[derive(Clone, Copy)]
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
            *self = self.refilled_at_end();
        }
    }

    // By value: a reference would keep the bits in memory instead of registers.
    #[cold]
    fn refilled_at_end(mut self) -> Self {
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
        self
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

/// Where a stream goes on.
enum State {
    /// At a block header.
    Header,
    /// In a stored block, with this many bytes left.
    Stored(usize),
    /// In a block of codes, in a match of this length and distance; the length may be 0.
    Codes(usize, usize),
    /// After the last block.
    End,
}

/// Decompresses a zlib stream, or a bare Deflate one, piece by piece.
pub struct Inflate<'a> {
    bits: Bits<'a>,
    literals: LiteralTable,
    distances: DistanceTable,
    /// Whether `literals` has pairs.
    pairs: bool,
    /// Whether the tables are those of the fixed codes, which many short blocks may share.
    fixed: bool,
    state: State,
    /// Whether the block is the last one.
    last: bool,
    /// The checksum so far, of a zlib stream.
    sum: Option<u32>,
}

impl<'a> Inflate<'a> {
    /// Starts at the beginning of `input`.
    pub fn new(input: &'a [u8]) -> Self {
        let (input, zlib) = match input {
            [method, flags, rest @ ..]
                if method & 15 == 8
                    && method >> 4 < 8
                    && flags & 32 == 0
                    && u16::from_be_bytes([*method, *flags]) % 31 == 0 =>
            {
                (rest, true)
            }
            _ => (input, false),
        };
        Self {
            bits: Bits {
                input,
                position: 0,
                buffer: 0,
                count: 0,
                missing: 0,
            },
            literals: [0; 4096],
            distances: [0; 512],
            pairs: false,
            fixed: false,
            state: State::Header,
            last: false,
            sum: zlib.then_some(1),
        }
    }

    /// Decompresses to `out` from `at` on, until it is full or the stream ends, and gives the end
    /// of the data. The 32 KB before `at` must be those that came before.
    pub fn fill(&mut self, out: &mut [u8], at: usize) -> Result<usize, Error> {
        let mut end = at;
        while end < out.len() && !matches!(self.state, State::End) {
            self.go_on(out, &mut end)?;
        }
        if let Some(sum) = &mut self.sum {
            *sum = adler32_from(*sum, &out[at..end]);
        }
        Ok(end)
    }

    /// Checks the end of the stream, if it is there, once all the data that are wanted were given.
    pub fn finish(mut self) -> Result<(), Error> {
        // Whatever comes instead of the end has no meaning.
        // shortcut: a wrong checksum after more than 50 empty blocks is not seen, as reading them
        // takes much longer than the data may; raise it if a writer ends its streams so.
        for _ in 0..100 {
            if self.go_on(&mut [], &mut 0) != Ok(true) {
                break;
            }
        }
        let (State::End, Some(sum)) = (self.state, self.sum) else {
            return Ok(());
        };
        let end = self.bits.align();
        let stored = self.bits.input.get(end..);
        // Some writers leave the checksum out; a wrong one means damaged data.
        match stored.and_then(|rest| rest.first_chunk::<4>()) {
            Some(stored) if u32::from_be_bytes(*stored) != sum => Err(Error::Corrupt),
            _ => Ok(()),
        }
    }

    /// Reads a block header, or goes on with a block. It gives false once there is nothing more to
    /// read, or no room for it.
    fn go_on(&mut self, out: &mut [u8], at: &mut usize) -> Result<bool, Error> {
        match self.state {
            State::Header => {
                self.bits.refill();
                self.last = self.bits.take(1) == 1;
                self.state = match self.bits.take(2) {
                    0 => {
                        let start = self.bits.align();
                        let rest = self.bits.input.get(start..).ok_or(Error::Corrupt)?;
                        let header = rest.first_chunk::<4>().ok_or(Error::Corrupt)?;
                        let length = u16::from_le_bytes([header[0], header[1]]);
                        if length != !u16::from_le_bytes([header[2], header[3]]) {
                            return Err(Error::Corrupt);
                        }
                        self.bits.position += 4;
                        State::Stored(length.into())
                    }
                    1 => {
                        if !self.fixed {
                            self.pairs = build_literals(&mut self.literals, &fixed_lengths(), 0)?;
                            build_distances(&mut self.distances, &[5; 30])?;
                            self.fixed = true;
                        }
                        State::Codes(0, 1)
                    }
                    2 => {
                        self.fixed = false;
                        self.pairs =
                            read_tables(&mut self.bits, &mut self.literals, &mut self.distances)?;
                        State::Codes(0, 1)
                    }
                    _ => return Err(Error::Corrupt),
                };
                return Ok(true);
            }
            State::Stored(length) => {
                let taken = length.min(out.len() - *at);
                let start = self.bits.position;
                let bytes = self.bits.input.get(start..start + taken);
                out[*at..*at + taken].copy_from_slice(bytes.ok_or(Error::Corrupt)?);
                *at += taken;
                self.bits.position += taken;
                if taken < length {
                    self.state = State::Stored(length - taken);
                    return Ok(false);
                }
            }
            State::Codes(length, distance) => {
                let end = out.len().min(*at + length);
                for to in *at..end {
                    out[to] = out[to - distance];
                }
                let left = length - (end - *at);
                *at = end;
                let rest = if left > 0 {
                    Some((left, distance))
                } else {
                    // A copy, for the same reason as in `refilled_at_end`.
                    let mut bits = self.bits;
                    let rest = if self.pairs {
                        block::<true>(&mut bits, &self.literals, &self.distances, out, at)?
                    } else {
                        block::<false>(&mut bits, &self.literals, &self.distances, out, at)?
                    };
                    self.bits = bits;
                    rest
                };
                if self.bits.overrun() {
                    return Err(Error::Corrupt);
                }
                if let Some((length, distance)) = rest {
                    self.state = State::Codes(length, distance);
                    return Ok(false);
                }
            }
            State::End => return Ok(false),
        }
        self.state = if self.last { State::End } else { State::Header };
        Ok(true)
    }
}

/// Decompresses a zlib stream, or a bare Deflate one, until `out` is full.
pub fn decode(input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let mut stream = Inflate::new(input);
    if stream.fill(out, 0)? < out.len() {
        return Err(Error::Corrupt);
    }
    stream.finish()
}

/// Decompresses a whole zlib stream, or a bare Deflate one, of at most `most` bytes.
pub fn decode_to_vec(input: &[u8], most: usize) -> Result<Vec<u8>, Error> {
    let mut stream = Inflate::new(input);
    let mut out = Vec::new();
    // One byte more than allowed tells a stream that is too long from one that just fits.
    let limit = most.saturating_add(1);
    let mut size = input.len().saturating_mul(4).max(1024);
    let mut end = 0;
    loop {
        out.resize(size.min(limit), 0);
        end = stream.fill(&mut out, end)?;
        if end < out.len() || matches!(stream.state, State::End) {
            break;
        }
        if size >= limit {
            return Err(Error::TooLarge);
        }
        size = size.saturating_mul(4);
    }
    if end > most {
        return Err(Error::TooLarge);
    }
    out.truncate(end);
    stream.finish()?;
    Ok(out)
}

/// It gives whether `literals` has pairs.
fn read_tables(
    bits: &mut Bits<'_>,
    literals: &mut LiteralTable,
    distances: &mut DistanceTable,
) -> Result<bool, Error> {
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
    build_distances(distances, &lengths[literal_count..total])?;
    let input = bits.input.len().saturating_sub(bits.position);
    build_literals(literals, &lengths[..literal_count], input)
}

/// Decodes the symbols of a block until its end, or until `out` is full: then it gives the length
/// and the distance of what is left of a match. `PAIRS`: whether `literals` has pairs.
#[inline(always)]
fn block<const PAIRS: bool>(
    bits: &mut Bits<'_>,
    literals: &LiteralTable,
    distances: &DistanceTable,
    out: &mut [u8],
    position: &mut usize,
) -> Result<Option<(usize, usize)>, Error> {
    let first = |bits: &Bits<'_>| literals[(bits.buffer & ((1 << LITERAL_BITS) - 1)) as usize];
    let mut at = *position;
    bits.refill();
    let mut entry = first(bits);
    // Each turn starts with at least 56 bits, `entry` included.
    let rest = loop {
        if entry & LITERAL != 0 {
            // Four lookups of literals take 44 bits, and leave the 11 of the next one.
            for _ in 0..4 {
                if PAIRS && let Some(target) = out.get_mut(at..at + 2) {
                    target.copy_from_slice(&[(entry >> 8) as u8, (entry >> 16) as u8]);
                    at += 1 + (entry >> 30 & 1) as usize;
                    bits.skip_entry(entry);
                } else if let Some(target) = out.get_mut(at) {
                    *target = (entry >> 8) as u8;
                    at += 1;
                    if PAIRS && entry & PAIR != 0 {
                        bits.skip(entry >> 24 & 15);
                    } else {
                        bits.skip_entry(entry);
                    }
                } else {
                    *position = at;
                    return Ok(Some((0, 1)));
                }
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

        // The bits of the first table, if the code is longer.
        let mut before = 0;
        if entry & (NESTED | END_OF_BLOCK) != 0 {
            if entry & NESTED != 0 {
                before = LITERAL_BITS;
                let index = (entry >> 16 & 0xFFF) as usize;
                let mask = (1u64 << (entry >> 8 & 15)) - 1;
                let nested = (bits.buffer >> LITERAL_BITS) & mask;
                entry = literals[(index + nested as usize) & 4095];
                if entry & LITERAL != 0 {
                    let Some(target) = out.get_mut(at) else {
                        break (0, 1);
                    };
                    *target = (entry >> 8) as u8;
                    at += 1;
                    bits.skip(LITERAL_BITS);
                    bits.skip_entry(entry);
                    bits.refill();
                    entry = first(bits);
                    continue;
                }
            }
            if entry & END_OF_BLOCK != 0 {
                bits.skip(before);
                bits.skip_entry(entry);
                *position = at;
                return Ok(None);
            }
        }
        // Nothing after the last byte that is wanted can be an error.
        if at == out.len() {
            break (0, 1);
        }
        if entry == 0 {
            return Err(Error::Corrupt);
        }
        bits.skip(before);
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
                at = out.len();
                break (end - at, distance);
            }
        }
        at = end;
    };
    *position = at;
    Ok(Some(rest))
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
