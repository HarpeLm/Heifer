//! Deflate (RFC 1951) in its zlib wrapper (RFC 1950), both ways.

use crate::error::Error;

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// Order in which the lengths of the code length code are stored.
const LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// The lengths of the fixed literal/length code.
fn fixed_lengths() -> [u8; 288] {
    let mut lengths = [8u8; 288];
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    lengths
}

/// Adler-32, in rows of 32 bytes so that the compiler vectorizes it.
fn adler32(data: &[u8]) -> u32 {
    const MODULO: u32 = 65521;
    let (mut a, mut b) = (1u32, 0u32);
    // 5536 bytes: the most that cannot overflow `b`, rounded down to whole rows.
    for part in data.chunks(5536) {
        let (rows, rest) = part.as_chunks::<32>();
        // The sum of each column, and the sum of what it was before each row.
        let mut sums = [0u16; 32];
        let mut earlier = [0u32; 32];
        for row in rows {
            for ((sum, earlier), &byte) in sums.iter_mut().zip(&mut earlier).zip(row) {
                *earlier += u32::from(*sum);
                *sum += u16::from(byte);
            }
        }
        b += 32 * (a * rows.len() as u32 + earlier.iter().sum::<u32>());
        for (&sum, weight) in sums.iter().zip((1..=32).rev()) {
            a += u32::from(sum);
            b += weight * u32::from(sum);
        }
        for &byte in rest {
            a += u32::from(byte);
            b += a;
        }
        a %= MODULO;
        b %= MODULO;
    }
    b << 16 | a
}

// --- Decoding ------------------------------------------------------------------------------

// Table entries. The low 6 bits are the bits to consume; an entry of 0 is a code nobody has.
/// One literal in bits 8..16, and with `TWO` a second one in bits 16..24.
const LITERAL: u32 = 1 << 31;
const TWO: u32 = 1 << 30;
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
            return Err(Error::Decompression);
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
    for length in 1..=longest {
        while counts[length as usize] > 0 {
            let symbol = symbols.next().ok_or(Error::Decompression)?;
            let reversed = (code.reverse_bits() >> (32 - length)) as usize;
            if length <= first_bits {
                for slot in (reversed..first_size).step_by(1 << length) {
                    table[slot] = entry(symbol, length);
                }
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
                        return Err(Error::Decompression);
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
    })?;
    // Pair up the literals whose two codes fit in one lookup. Going down, the entry of the second
    // one is still single.
    for index in (0..1usize << LITERAL_BITS).rev() {
        let first = table[index];
        let bits = first & 31;
        let second = table[index >> bits];
        if first & second & LITERAL != 0
            && second & TWO == 0
            && bits + (second & 31) <= LITERAL_BITS
        {
            table[index] = (first | TWO | (second & 0xFF00) << 8) + (second & 31);
        }
    }
    Ok(())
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

/// Decompresses a zlib stream, or a bare Deflate one, until `out` is full.
pub(crate) fn decode(input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let zlib = matches!(input, [method, flags, ..]
        if method & 15 == 8 && method >> 4 < 8 && flags & 32 == 0
            && u16::from_be_bytes([*method, *flags]) % 31 == 0);
    if zlib {
        if let Some(end) = inflate(&input[2..], out)? {
            let sum = input[2..]
                .get(end..)
                .and_then(|rest| rest.first_chunk::<4>());
            // Some writers leave the checksum out; a wrong one means damaged pixels.
            if sum.is_some_and(|sum| u32::from_be_bytes(*sum) != adler32(out)) {
                return Err(Error::Decompression);
            }
        }
        return Ok(());
    }
    inflate(input, out).map(|_| ())
}

/// Fills `out`, and gives the length of the Deflate stream if it ends there.
fn inflate(input: &[u8], out: &mut [u8]) -> Result<Option<usize>, Error> {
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
                let rest = input.get(start..).ok_or(Error::Decompression)?;
                let (header, rest) = rest.split_first_chunk::<4>().ok_or(Error::Decompression)?;
                let length = u16::from_le_bytes([header[0], header[1]]);
                if length != !u16::from_le_bytes([header[2], header[3]]) {
                    return Err(Error::Decompression);
                }
                let length = usize::from(length);
                let taken = length.min(out.len() - at);
                let bytes = rest.get(..taken).ok_or(Error::Decompression)?;
                out[at..at + taken].copy_from_slice(bytes);
                at += taken;
                if taken < length {
                    return Ok(None);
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
                    return Err(Error::Decompression);
                }
                if full {
                    return Ok(None);
                }
            }
            _ => return Err(Error::Decompression),
        }
        if last {
            break;
        }
    }
    if at < out.len() {
        return Err(Error::Decompression);
    }
    Ok(Some(bits.align()))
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
        return Err(Error::Decompression);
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
            return Err(Error::Decompression);
        }
        bits.skip(entry & 31);
        let (value, repeat) = match entry >> 8 {
            16 if index == 0 => return Err(Error::Decompression),
            16 => (lengths[index - 1], 3 + bits.take(2)),
            17 => (0, 3 + bits.take(3)),
            18 => (0, 11 + bits.take(7)),
            length => (length as u8, 1),
        };
        if index + repeat > total {
            return Err(Error::Decompression);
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
                let Some(target) = out.get_mut(at..at + 2) else {
                    // Zero or one byte of room.
                    if let Some(target) = out.get_mut(at) {
                        *target = (entry >> 8) as u8;
                        at += 1;
                        if entry & TWO == 0 {
                            bits.skip_entry(entry);
                            entry = first(bits);
                            break;
                        }
                    }
                    return Ok(true);
                };
                target.copy_from_slice(&[(entry >> 8) as u8, (entry >> 16) as u8]);
                at += 1 + (entry >> 30 & 1) as usize;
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
            return Err(Error::Decompression);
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
            return Err(Error::Decompression);
        }
        let distance = value(bits, code);
        if distance > at {
            return Err(Error::Decompression);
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
#[inline(always)]
fn copy(out: &mut [u8], at: usize, distance: usize, end: usize) {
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

// --- Encoding ------------------------------------------------------------------------------

const WINDOW: usize = 32768;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
/// Candidates compared at each position.
const SEARCH_DEPTH: u32 = 128;
/// A match of this length is taken without looking for a better one.
const NICE_MATCH: usize = 128;
/// After a match of this length, a longer one is searched with a quarter of the candidates.
const GOOD_MATCH: usize = 8;
/// After a match of this length, no longer one is searched.
const LAZY_MATCH: usize = 16;
/// Symbols of a block, after which the codes adapt again.
const BLOCK_TOKENS: usize = 1 << 15;
const HASH_BITS: u32 = 15;
const SHORT_HASH_BITS: u32 = 13;

/// Compresses `input` as a zlib stream, appended to `out`.
pub(crate) fn encode(input: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&[0x78, 0x9C]);
    let mut writer = Writer {
        out,
        buffer: 0,
        bits: 0,
    };
    let mut finder = Finder::new(input);
    let mut block = Block::new(0);
    let mut at = 0;
    let mut found = (0, 0);
    while at < input.len() {
        let (length, distance) = if found.0 != 0 {
            found
        } else {
            finder.find(at, 0, SEARCH_DEPTH)
        };
        found = (0, 0);
        if length < MIN_MATCH {
            block.literal(input[at]);
            at += 1;
        } else {
            // A longer match one byte later is worth a literal.
            if length < LAZY_MATCH && at + 1 < input.len() {
                let depth = if length < GOOD_MATCH {
                    SEARCH_DEPTH
                } else {
                    SEARCH_DEPTH / 4
                };
                let next = finder.find(at + 1, length, depth);
                if next.0 > length {
                    block.literal(input[at]);
                    at += 1;
                    found = next;
                    continue;
                }
                finder.insert(at + 2..at + length);
            } else {
                finder.insert(at + 1..at + length);
            }
            block.matched(length, distance);
            at += length;
        }
        if block.tokens.len() >= BLOCK_TOKENS && at < input.len() {
            block.write(&mut writer, &input[block.start..at], false);
            block = Block::new(at);
        }
    }
    block.write(&mut writer, &input[block.start..], true);
    writer.align();
    out.extend_from_slice(&adler32(input).to_be_bytes());
}

/// Finds the previous occurrences of the bytes at a position.
struct Finder<'a> {
    input: &'a [u8],
    /// Last position plus one of each hash of four bytes, and before it that of each position.
    heads: Vec<u32>,
    previous: Vec<u32>,
    /// Last position plus one of each hash of three bytes.
    short_heads: Vec<u32>,
}

impl<'a> Finder<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            heads: vec![0; 1 << HASH_BITS],
            previous: vec![0; WINDOW],
            short_heads: vec![0; 1 << SHORT_HASH_BITS],
        }
    }

    /// Records `at`, and gives the last positions plus one with the same four and three bytes.
    #[inline(always)]
    fn record(&mut self, at: usize) -> (u32, u32) {
        let Some(bytes) = self
            .input
            .get(at..)
            .and_then(|rest| rest.first_chunk::<4>())
        else {
            return (0, 0);
        };
        let word = u32::from_le_bytes(*bytes);
        let hash = word.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS);
        let short = (word << 8).wrapping_mul(0x9E37_79B1) >> (32 - SHORT_HASH_BITS);
        let mark = at as u32 + 1;
        let head = std::mem::replace(&mut self.heads[hash as usize], mark);
        let short_head = std::mem::replace(&mut self.short_heads[short as usize], mark);
        self.previous[at % WINDOW] = head;
        (head, short_head)
    }

    fn insert(&mut self, positions: std::ops::Range<usize>) {
        for at in positions {
            self.record(at);
        }
    }

    /// Records `at` and gives the length and distance of its longest match, if longer than
    /// `best`.
    #[inline]
    fn find(&mut self, at: usize, mut best: usize, depth: u32) -> (usize, usize) {
        let (mut candidate, short) = self.record(at);
        let longest = MAX_MATCH.min(self.input.len() - at);
        let mut distance = 0;
        if best >= longest {
            return (0, 0);
        }
        for _ in 0..depth {
            let from = (candidate as usize).wrapping_sub(1);
            if candidate == 0 || from >= at || at - from > WINDOW {
                break;
            }
            // Only a candidate that agrees one byte further can be longer.
            if self.input[from + best] == self.input[at + best] {
                let length = common_length(self.input, from, at, longest);
                if length > best {
                    (best, distance) = (length, at - from);
                    if length >= NICE_MATCH || length == longest {
                        break;
                    }
                }
            }
            candidate = self.previous[from % WINDOW];
        }
        if best < MIN_MATCH && short != 0 && (short as usize) <= at {
            let from = short as usize - 1;
            // Farther, the distance costs more than three literals.
            if at - from <= 4096 {
                let length = common_length(self.input, from, at, longest);
                if length >= MIN_MATCH {
                    (best, distance) = (length, at - from);
                }
            }
        }
        if distance == 0 {
            (0, 0)
        } else {
            (best, distance)
        }
    }
}

/// How many bytes, up to `longest`, are the same from `a` and from `b`.
#[inline(always)]
fn common_length(input: &[u8], a: usize, b: usize, longest: usize) -> usize {
    let mut length = 0;
    while length + 8 <= longest {
        let word = |at: usize| {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&input[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let difference = word(a + length) ^ word(b + length);
        if difference != 0 {
            return length + (difference.trailing_zeros() / 8) as usize;
        }
        length += 8;
    }
    while length < longest && input[a + length] == input[b + length] {
        length += 1;
    }
    length
}

/// The symbol of a match length, less 257.
const LENGTH_SYMBOLS: [u8; 256] = {
    let mut symbols = [0; 256];
    let mut symbol = 0;
    while symbol < 29 {
        let mut length = LENGTH_BASE[symbol] as usize;
        while length <= MAX_MATCH
            && length < LENGTH_BASE[symbol] as usize + (1 << LENGTH_EXTRA[symbol])
        {
            symbols[length - MIN_MATCH] = symbol as u8;
            length += 1;
        }
        symbol += 1;
    }
    symbols
};

fn distance_symbol(distance: usize) -> usize {
    let value = distance as u32 - 1;
    if value < 4 {
        return value as usize;
    }
    let top = value.ilog2();
    (2 * top + (value >> (top - 1) & 1)) as usize
}

/// The symbols of a block, and how often each one occurs.
struct Block {
    /// Position of its first byte in the input.
    start: usize,
    /// A literal, or a length in the high 16 bits and a distance in the low ones.
    tokens: Vec<u32>,
    literal_counts: [u32; 286],
    distance_counts: [u32; 30],
}

impl Block {
    fn new(start: usize) -> Self {
        Self {
            start,
            tokens: Vec::with_capacity(BLOCK_TOKENS),
            literal_counts: [0; 286],
            distance_counts: [0; 30],
        }
    }

    #[inline]
    fn literal(&mut self, byte: u8) {
        self.tokens.push(u32::from(byte));
        self.literal_counts[usize::from(byte)] += 1;
    }

    #[inline]
    fn matched(&mut self, length: usize, distance: usize) {
        self.tokens.push((length as u32) << 16 | distance as u32);
        self.literal_counts[257 + usize::from(LENGTH_SYMBOLS[length - MIN_MATCH])] += 1;
        self.distance_counts[distance_symbol(distance)] += 1;
    }

    /// Writes the block, which codes `bytes`, in the shortest of its three forms.
    fn write(&mut self, writer: &mut Writer<'_>, bytes: &[u8], last: bool) {
        self.literal_counts[256] = 1;
        let last = u64::from(last);
        let literal_lengths = code_lengths::<286>(&self.literal_counts, 15);
        let distance_lengths = code_lengths::<30>(&self.distance_counts, 15);
        let header = Header::new(&literal_lengths, &distance_lengths);
        let cost = |literals: &[u8], distances: &[u8]| -> usize {
            let mut bits = 0;
            for (symbol, &count) in self.literal_counts.iter().enumerate() {
                let extra = if symbol > 256 {
                    LENGTH_EXTRA[symbol - 257]
                } else {
                    0
                };
                bits += count as usize * usize::from(literals[symbol] + extra);
            }
            for (symbol, &count) in self.distance_counts.iter().enumerate() {
                bits += count as usize * usize::from(distances[symbol] + DISTANCE_EXTRA[symbol]);
            }
            bits
        };
        let fixed = fixed_lengths();
        let dynamic_cost = header.bits + cost(&literal_lengths, &distance_lengths);
        let fixed_cost = cost(&fixed, &[5; 30]);
        let stored_cost = (bytes.len() + 5 * bytes.len().div_ceil(65535).max(1)) * 8;
        if stored_cost < dynamic_cost.min(fixed_cost) {
            let mut parts = bytes.chunks(65535).peekable();
            while let Some(part) = parts.next() {
                writer.put(last & u64::from(parts.peek().is_none()), 3);
                writer.align();
                let length = part.len() as u16;
                writer.out.extend_from_slice(&length.to_le_bytes());
                writer.out.extend_from_slice(&(!length).to_le_bytes());
                writer.out.extend_from_slice(part);
            }
        } else if fixed_cost <= dynamic_cost {
            writer.put(last | 1 << 1, 3);
            // All 288 lengths: the two symbols nobody uses still shift the codes of 9 bits.
            self.write_tokens(writer, &fixed, &[5; 30]);
        } else {
            writer.put(last | 2 << 1, 3);
            header.write(writer);
            self.write_tokens(writer, &literal_lengths, &distance_lengths);
        }
    }

    fn write_tokens(&self, writer: &mut Writer<'_>, literals: &[u8], distances: &[u8]) {
        let mut literal_codes = [(0, 0); 512];
        codes(literals, &mut literal_codes);
        let mut distance_codes = [(0, 0); 32];
        codes(distances, &mut distance_codes);
        writer.out.reserve(self.tokens.len() * 2);
        for &token in &self.tokens {
            if token < 256 {
                let (code, bits) = literal_codes[token as usize];
                writer.put(u64::from(code), bits);
                continue;
            }
            // At most 15 + 5 + 15 + 13 bits.
            let (length, distance) = ((token >> 16) as usize, (token & 0xFFFF) as usize);
            let symbol = usize::from(LENGTH_SYMBOLS[length - MIN_MATCH]);
            let (code, mut bits) = literal_codes[257 + symbol];
            let mut value = u64::from(code);
            value |= ((length - usize::from(LENGTH_BASE[symbol])) as u64) << bits;
            bits += u32::from(LENGTH_EXTRA[symbol]);
            let symbol = distance_symbol(distance);
            let (code, code_bits) = distance_codes[symbol];
            value |= u64::from(code) << bits;
            bits += code_bits;
            value |= ((distance - usize::from(DISTANCE_BASE[symbol])) as u64) << bits;
            bits += u32::from(DISTANCE_EXTRA[symbol]);
            writer.put(value, bits);
        }
        let (code, bits) = literal_codes[256];
        writer.put(u64::from(code), bits);
    }
}

/// The code lengths of a dynamic block, run-length and Huffman coded.
struct Header {
    literal_count: usize,
    distance_count: usize,
    length_count: usize,
    lengths: [u8; 19],
    /// Symbols of the code length code, their extra bits and the number of those.
    symbols: Vec<(u8, u8, u8)>,
    /// Size of the whole header.
    bits: usize,
}

impl Header {
    fn new(literals: &[u8; 286], distances: &[u8; 30]) -> Self {
        let used = |lengths: &[u8], least: usize| {
            lengths
                .iter()
                .rposition(|&length| length != 0)
                .map_or(least, |last| least.max(last + 1))
        };
        let literal_count = used(literals, 257);
        let distance_count = used(distances, 1);
        let all = [&literals[..literal_count], &distances[..distance_count]].concat();
        let mut symbols = Vec::new();
        let mut rest = all.as_slice();
        while let Some(&length) = rest.first() {
            let run = rest.iter().take_while(|&&other| other == length).count();
            rest = &rest[run..];
            let mut left = run;
            if length != 0 {
                symbols.push((length, 0, 0));
                left -= 1;
            }
            while left > 0 {
                let (symbol, count, least, bits) = match (length, left) {
                    (0, 11..) => (18, left.min(138), 11, 7),
                    (0, 3..) => (17, left, 3, 3),
                    (1.., 3..) => (16, left.min(6), 3, 2),
                    _ => (length, 1, 1, 0),
                };
                symbols.push((symbol, (count - least) as u8, bits));
                left -= count;
            }
        }
        let mut counts = [0; 19];
        for &(symbol, _, _) in &symbols {
            counts[usize::from(symbol)] += 1;
        }
        let lengths = code_lengths::<19>(&counts, 7);
        let length_count = LENGTH_ORDER
            .iter()
            .rposition(|&symbol| lengths[symbol] != 0)
            .map_or(4, |last| 4.max(last + 1));
        let coded: usize = symbols
            .iter()
            .map(|&(symbol, _, bits)| usize::from(lengths[usize::from(symbol)] + bits))
            .sum();
        Self {
            literal_count,
            distance_count,
            length_count,
            lengths,
            symbols,
            bits: 14 + 3 * length_count + coded,
        }
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.put(self.literal_count as u64 - 257, 5);
        writer.put(self.distance_count as u64 - 1, 5);
        writer.put(self.length_count as u64 - 4, 4);
        for &symbol in &LENGTH_ORDER[..self.length_count] {
            writer.put(u64::from(self.lengths[symbol]), 3);
        }
        let mut table = [(0, 0); 19];
        codes(&self.lengths, &mut table);
        for &(symbol, extra, extra_bits) in &self.symbols {
            let (code, bits) = table[usize::from(symbol)];
            writer.put(u64::from(code), bits);
            writer.put(u64::from(extra), u32::from(extra_bits));
        }
    }
}

/// Lengths of at most `longest` bits of a Huffman code for symbols that occur `counts` times.
fn code_lengths<const N: usize>(counts: &[u32; N], longest: usize) -> [u8; N] {
    let mut lengths = [0; N];
    let mut leaves: Vec<(u32, u16)> = (0u16..)
        .zip(counts)
        .filter(|&(_, &count)| count != 0)
        .map(|(symbol, &count)| (count, symbol))
        .collect();
    if leaves.len() < 2 {
        for &(_, symbol) in &leaves {
            lengths[usize::from(symbol)] = 1;
        }
        return lengths;
    }
    leaves.sort_unstable();

    // Merge the two lightest nodes until one is left. New nodes come out in order of weight, so
    // two queues are enough.
    let count = leaves.len();
    let mut weights: Vec<u32> = leaves.iter().map(|&(weight, _)| weight).collect();
    let mut parents = vec![0usize; 2 * count - 1];
    let (mut leaf, mut node) = (0, count);
    for new in count..2 * count - 1 {
        let mut weight = 0;
        for _ in 0..2 {
            let lightest = if leaf < count && (node >= new || weights[leaf] <= weights[node]) {
                &mut leaf
            } else {
                &mut node
            };
            weight += weights[*lightest];
            parents[*lightest] = new;
            *lightest += 1;
        }
        weights.push(weight);
    }
    let mut depths = vec![0usize; 2 * count - 1];
    let mut of_length = [0usize; 17];
    for index in (0..2 * count - 2).rev() {
        depths[index] = depths[parents[index]] + 1;
        if index < count {
            of_length[depths[index].min(longest)] += 1;
        }
    }
    // Codes cut to the longest length take too much room: lengthen shorter ones until all fit.
    let mut total: usize = (1..=longest)
        .map(|length| of_length[length] << (longest - length))
        .sum();
    while total > 1 << longest {
        of_length[longest] -= 1;
        if let Some(length) = (1..longest).rev().find(|&length| of_length[length] != 0) {
            of_length[length] -= 1;
            of_length[length + 1] += 2;
        }
        total -= 1;
    }
    let mut symbols = leaves.iter();
    for length in (1..=longest).rev() {
        for &(_, symbol) in symbols.by_ref().take(of_length[length]) {
            lengths[usize::from(symbol)] = length as u8;
        }
    }
    lengths
}

/// The canonical code of `lengths`, bit-reversed for the writer, with its number of bits.
fn codes(lengths: &[u8], table: &mut [(u16, u32)]) {
    let mut code = 0u16;
    for length in 1..=15 {
        for (entry, _) in table
            .iter_mut()
            .zip(lengths)
            .filter(|&(_, &other)| other == length)
        {
            *entry = (code.reverse_bits() >> (16 - length), u32::from(length));
            code += 1;
        }
        code <<= 1;
    }
}

/// LSB-first bits.
struct Writer<'a> {
    out: &'a mut Vec<u8>,
    buffer: u64,
    bits: u32,
}

impl Writer<'_> {
    /// Appends the low `bits` bits of `value`, at most 48.
    #[inline(always)]
    fn put(&mut self, value: u64, bits: u32) {
        if self.bits + bits >= 64 {
            self.flush();
        }
        self.buffer |= value << self.bits;
        self.bits += bits;
    }

    /// Writes the whole bytes, leaving less than 8 bits.
    #[inline]
    fn flush(&mut self) {
        let bytes = self.bits as usize / 8;
        self.out
            .extend_from_slice(&self.buffer.to_le_bytes()[..bytes]);
        self.buffer >>= 8 * bytes;
        self.bits %= 8;
    }

    /// Pads with zeros to a whole byte.
    fn align(&mut self) {
        self.flush();
        if self.bits > 0 {
            self.out.push(self.buffer as u8);
        }
        (self.buffer, self.bits) = (0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(input: &[u8]) -> usize {
        let mut encoded = Vec::new();
        encode(input, &mut encoded);
        let mut decoded = vec![0; input.len()];
        decode(&encoded, &mut decoded).unwrap();
        assert!(decoded == input);
        encoded.len()
    }

    #[test]
    fn round_trips_stored_fixed_and_dynamic_blocks() {
        let mut state = 1u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 24
        };
        let noise: Vec<u8> = (0..200_000).map(|_| random() as u8).collect();
        let skewed: Vec<u8> = (0..300_000)
            .map(|_| (random().leading_zeros() * 3) as u8)
            .collect();
        let far: Vec<u8> = [&noise[..40_000], &noise[..40_000], &noise[8_000..39_000]].concat();
        for length in 0..300 {
            round_trip(&noise[..length]);
            round_trip(&vec![7; length]);
            round_trip(&skewed[..length]);
        }
        assert!(round_trip(&noise) < 200_100);
        assert!(round_trip(&skewed) < 120_000);
        // The second part is out of the window, the third one is just inside.
        assert!(round_trip(&far) < 82_000);
        assert!(round_trip(&vec![0; 1_000_000]) < 1_200);
        let pattern: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        assert!(round_trip(&pattern) < 1_500);
    }

    #[test]
    fn damaged_streams_are_errors() {
        let input: Vec<u8> = (0..5000u32).map(|i| ((i * i) >> 5) as u8).collect();
        let mut encoded = Vec::new();
        encode(&input, &mut encoded);
        // Without its last bits, a stream may still have all of its output.
        for length in 0..encoded.len() - 4 {
            let mut out = vec![0; input.len()];
            let result = decode(&encoded[..length], &mut out);
            assert!(result.is_err() || out == input, "{length}");
            assert!(result.is_err() || length + 6 >= encoded.len(), "{length}");
        }
        // The checksum notices what the codes let through, unless the output is full too early.
        let unnoticed = (2..encoded.len())
            .filter(|&index| {
                let mut damaged = encoded.clone();
                damaged[index] ^= 0x10;
                decode(&damaged, &mut vec![0; input.len()]).is_ok()
            })
            .count();
        assert!(
            unnoticed < encoded.len() / 2,
            "{unnoticed} of {}",
            encoded.len()
        );
        let mut out = vec![0; input.len()];
        // Too short for the output, and longer than it.
        assert!(decode(&encoded, &mut vec![0; input.len() + 1]).is_err());
        let mut start = vec![0; 1234];
        decode(&encoded, &mut start).unwrap();
        assert_eq!(start, input[..1234]);
        // Without the zlib wrapper.
        decode(&encoded[2..encoded.len() - 4], &mut out).unwrap();
        assert_eq!(out, input);
    }

    #[test]
    fn code_lengths_respect_the_limit() {
        let mut counts = [0u32; 30];
        let (mut a, mut b) = (1u32, 1u32);
        for count in &mut counts {
            *count = a;
            (a, b) = (b, a + b);
        }
        let lengths = code_lengths(&counts, 15);
        let room: usize = lengths.iter().map(|&length| 1usize << (15 - length)).sum();
        assert_eq!(room, 1 << 15);
        assert!(lengths[29] < lengths[0]);
    }
}
