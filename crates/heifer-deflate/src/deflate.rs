//! Compression.

use crate::{
    DISTANCE_BASE, DISTANCE_EXTRA, LENGTH_BASE, LENGTH_EXTRA, LENGTH_ORDER, adler32, fixed_lengths,
};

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
pub fn encode(input: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&[0x78, 0x9C]);
    let mut writer = Writer::new(out);
    let mut finder = Finder::new(input);
    let mut sequences = Vec::with_capacity(BLOCK_TOKENS);
    // Start of the block, end of the last match, and number of literals and matches of the block.
    let (mut start, mut matched, mut tokens) = (0, 0, 0);
    let mut at = 0;
    let mut found = (0, 0);
    while at < input.len() {
        let (length, distance) = if found.0 != 0 {
            found
        } else {
            finder.find(at, 0, SEARCH_DEPTH)
        };
        found = (0, 0);
        tokens += 1;
        if length < MIN_MATCH {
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
                    at += 1;
                    found = next;
                    continue;
                }
                finder.insert(at + 2..at + length);
            } else {
                finder.insert(at + 1..at + length);
            }
            sequences.push(Sequence::new(at - matched, length, distance));
            at += length;
            matched = at;
        }
        if tokens >= BLOCK_TOKENS && at < input.len() {
            sequences.push(Sequence::new(at - matched, 0, 0));
            write_block(&mut writer, &input[start..at], &sequences, false);
            sequences.clear();
            (start, matched, tokens) = (at, at, 0);
        }
    }
    sequences.push(Sequence::new(at - matched, 0, 0));
    write_block(&mut writer, &input[start..], &sequences, true);
    writer.finish();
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
pub(crate) fn common_length(input: &[u8], a: usize, b: usize, longest: usize) -> usize {
    let mut length = 0;
    let (from, to) = (&input[a..][..longest], &input[b..][..longest]);
    let (from_words, to_words) = (from.as_chunks::<8>().0, to.as_chunks::<8>().0);
    for (from, to) in from_words.iter().zip(to_words) {
        let difference = u64::from_le_bytes(*from) ^ u64::from_le_bytes(*to);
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
pub(crate) const LENGTH_SYMBOLS: [u8; 256] = {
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

#[inline(always)]
pub(crate) fn distance_symbol(distance: usize) -> usize {
    let value = distance as u32 - 1;
    if value < 4 {
        return value as usize;
    }
    let top = value.ilog2();
    (2 * top + (value >> (top - 1) & 1)) as usize
}

/// Bytes that stay as they are, then a match, if `length` is not 0.
#[derive(Clone, Copy)]
pub(crate) struct Sequence {
    pub(crate) literals: u32,
    pub(crate) length: u16,
    pub(crate) distance: u16,
}

impl Sequence {
    #[inline(always)]
    pub(crate) fn new(literals: usize, length: usize, distance: usize) -> Self {
        Self {
            literals: literals as u32,
            length: length as u16,
            distance: distance as u16,
        }
    }
}

/// How often each symbol occurs in a block.
#[derive(Clone)]
pub(crate) struct Counts {
    pub(crate) literals: [u32; 286],
    pub(crate) distances: [u32; 30],
}

impl Counts {
    /// The counts of `sequences`, which code `bytes`, and of the end of the block.
    pub(crate) fn new(bytes: &[u8], sequences: &[Sequence]) -> Self {
        let mut counts = Self {
            literals: [0; 286],
            distances: [0; 30],
        };
        // Four tables: the same byte twice in a row would wait for its own count.
        let mut tables = [[0u32; 256]; 4];
        let mut rest = bytes;
        for sequence in sequences {
            let (literals, others) = rest.split_at(sequence.literals as usize);
            let (rows, end) = literals.as_chunks::<8>();
            for row in rows {
                let row = u64::from_le_bytes(*row);
                let byte = |index: u32| (row >> (8 * index)) as usize & 255;
                tables[0][byte(0)] += 1;
                tables[1][byte(1)] += 1;
                tables[2][byte(2)] += 1;
                tables[3][byte(3)] += 1;
                tables[0][byte(4)] += 1;
                tables[1][byte(5)] += 1;
                tables[2][byte(6)] += 1;
                tables[3][byte(7)] += 1;
            }
            for &byte in end {
                tables[0][usize::from(byte)] += 1;
            }
            let length = usize::from(sequence.length);
            if length != 0 {
                counts.literals[257 + usize::from(LENGTH_SYMBOLS[length - MIN_MATCH])] += 1;
                counts.distances[distance_symbol(usize::from(sequence.distance))] += 1;
            }
            rest = &others[length..];
        }
        for (byte, count) in counts.literals[..256].iter_mut().enumerate() {
            *count = tables.iter().map(|table| table[byte]).sum();
        }
        counts.literals[256] = 1;
        counts
    }

    /// The bits of a block with the fixed codes, and of one with its own codes of at most
    /// `longest` bits.
    pub(crate) fn sizes(&self, longest: usize) -> [usize; 2] {
        let literals = code_lengths::<286>(&self.literals, longest);
        let distances = code_lengths::<30>(&self.distances, longest);
        let header = Header::new(&literals, &distances).bits;
        [
            3 + self.cost(&fixed_lengths(), &[5; 30]),
            3 + header + self.cost(&literals, &distances),
        ]
    }

    /// The bits of the symbols with codes of these lengths.
    fn cost(&self, literals: &[u8], distances: &[u8]) -> usize {
        let mut bits = 0;
        for (symbol, &count) in self.literals.iter().enumerate() {
            let extra = if symbol > 256 {
                LENGTH_EXTRA[symbol - 257]
            } else {
                0
            };
            bits += count as usize * usize::from(literals[symbol] + extra);
        }
        for (symbol, &count) in self.distances.iter().enumerate() {
            bits += count as usize * usize::from(distances[symbol] + DISTANCE_EXTRA[symbol]);
        }
        bits
    }
}

/// Writes `sequences`, which code `bytes`, in the shortest of the three forms of a block.
pub(crate) fn write_block(
    writer: &mut Writer<'_>,
    bytes: &[u8],
    sequences: &[Sequence],
    last: bool,
) {
    write_counted_block(
        writer,
        bytes,
        sequences,
        &Counts::new(bytes, sequences),
        15,
        last,
    );
}

/// Like [`write_block`], with the counts of the block, and codes of at most `longest` bits.
pub(crate) fn write_counted_block(
    writer: &mut Writer<'_>,
    bytes: &[u8],
    sequences: &[Sequence],
    counts: &Counts,
    longest: usize,
    last: bool,
) {
    let last = u64::from(last);
    let literal_lengths = code_lengths::<286>(&counts.literals, longest);
    let distance_lengths = code_lengths::<30>(&counts.distances, longest);
    let header = Header::new(&literal_lengths, &distance_lengths);
    let fixed = fixed_lengths();
    let dynamic_cost = header.bits + counts.cost(&literal_lengths, &distance_lengths);
    let fixed_cost = counts.cost(&fixed, &[5; 30]);
    let stored_cost = (bytes.len() + 5 * bytes.len().div_ceil(65535).max(1)) * 8;
    if stored_cost < dynamic_cost.min(fixed_cost) {
        let mut parts = bytes.chunks(65535).peekable();
        while let Some(part) = parts.next() {
            writer.stored(part, last != 0 && parts.peek().is_none());
        }
    } else if fixed_cost <= dynamic_cost {
        writer.reserve(3 + fixed_cost);
        writer.bits.put(writer.out, last | 1 << 1, 3);
        // All 288 lengths: the two symbols nobody uses still shift the codes of 9 bits.
        write_sequences(writer, bytes, sequences, &fixed, &[5; 30]);
    } else {
        writer.reserve(3 + dynamic_cost);
        writer.bits.put(writer.out, last | 2 << 1, 3);
        header.write(writer);
        write_sequences(
            writer,
            bytes,
            sequences,
            &literal_lengths,
            &distance_lengths,
        );
    }
}

fn write_sequences(
    writer: &mut Writer<'_>,
    bytes: &[u8],
    sequences: &[Sequence],
    literals: &[u8],
    distances: &[u8],
) {
    let mut literal_codes = [(0, 0); 512];
    codes(literals, &mut literal_codes);
    let mut distance_codes = [(0, 0); 32];
    codes(distances, &mut distance_codes);
    // The codes of the lengths with their extra bits.
    let mut length_codes = [(0u32, 0u32); 256];
    for ((entry, &symbol), length) in length_codes.iter_mut().zip(&LENGTH_SYMBOLS).zip(3u32..) {
        let symbol = usize::from(symbol);
        let (code, count) = literal_codes[257 + symbol];
        let extra = length - u32::from(LENGTH_BASE[symbol]);
        *entry = (
            u32::from(code) | extra << count,
            count + u32::from(LENGTH_EXTRA[symbol]),
        );
    }
    // Four codes of 14 bits fit with the 7 bits that may be left. Each code is after its length: a
    // shift by both of them only takes the length, and lengths can be added together.
    let short = literals[..256].iter().all(|&length| length <= 14);
    let packed: [u32; 256] = std::array::from_fn(|byte| {
        let (code, count) = literal_codes[byte];
        u32::from(code) << 8 | count
    });
    // On its own, the compiler keeps it in registers.
    let (out, mut bits) = (&mut writer.out[..], writer.bits);
    let mut rest = bytes;
    for sequence in sequences {
        let (run, others) = rest.split_at(sequence.literals as usize);
        let (rows, end) = if short {
            run.as_chunks::<4>()
        } else {
            (&[][..], run)
        };
        for row in rows {
            let [a, b, c, d] = row.map(|byte| packed[usize::from(byte)]);
            // In pairs, so that the processor joins them at the same time.
            let code = |packed: u32| u64::from(packed >> 8);
            let first = code(a) | code(b).wrapping_shl(a);
            let second = code(c) | code(d).wrapping_shl(c);
            let value = first | second.wrapping_shl(a + b);
            bits.put(out, value, (a + b + c + d) & 63);
        }
        for &byte in end {
            let (code, count) = literal_codes[usize::from(byte)];
            bits.put(out, u64::from(code), count);
        }
        let length = usize::from(sequence.length);
        if length != 0 {
            // At most 15 + 5 + 15 + 13 bits.
            let (code, count) = length_codes[length - MIN_MATCH];
            bits.add(u64::from(code), count);
            let distance = usize::from(sequence.distance);
            let symbol = distance_symbol(distance);
            let (code, count) = distance_codes[symbol];
            bits.add(u64::from(code), count);
            let extra = distance - usize::from(DISTANCE_BASE[symbol]);
            bits.put(out, extra as u64, u32::from(DISTANCE_EXTRA[symbol]));
        }
        rest = &others[length..];
    }
    let (code, count) = literal_codes[256];
    bits.put(out, u64::from(code), count);
    writer.bits = bits;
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
        let (out, bits) = (&mut writer.out[..], &mut writer.bits);
        bits.put(out, self.literal_count as u64 - 257, 5);
        bits.put(out, self.distance_count as u64 - 1, 5);
        bits.put(out, self.length_count as u64 - 4, 4);
        for &symbol in &LENGTH_ORDER[..self.length_count] {
            bits.put(out, u64::from(self.lengths[symbol]), 3);
        }
        let mut table = [(0, 0); 19];
        codes(&self.lengths, &mut table);
        for &(symbol, extra, extra_bits) in &self.symbols {
            let (code, count) = table[usize::from(symbol)];
            bits.put(out, u64::from(code), count);
            bits.put(out, u64::from(extra), u32::from(extra_bits));
        }
    }
}

/// Lengths of at most `longest` bits of a Huffman code for symbols that occur `counts` times.
pub(crate) fn code_lengths<const N: usize>(counts: &[u32; N], longest: usize) -> [u8; N] {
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

/// Bits that wait for the end of their byte, the first ones lowest.
#[derive(Clone, Copy)]
struct Bits {
    /// Where that byte goes.
    at: usize,
    buffer: u64,
    count: u32,
}

impl Bits {
    /// Appends the low `count` bits of `value`. No more than 63 may wait for [`Self::flush`].
    #[inline(always)]
    fn add(&mut self, value: u64, count: u32) {
        self.buffer |= value << self.count;
        self.count += count;
    }

    /// Writes the whole bytes in `out`, leaving less than 8 bits.
    #[inline(always)]
    fn flush(&mut self, out: &mut [u8]) {
        out[self.at..][..8].copy_from_slice(&self.buffer.to_le_bytes());
        self.at += self.count as usize / 8;
        self.buffer >>= self.count & !7;
        self.count &= 7;
    }

    #[inline(always)]
    fn put(&mut self, out: &mut [u8], value: u64, count: u32) {
        self.add(value, count);
        self.flush(out);
    }
}

/// Appends blocks to some data.
pub(crate) struct Writer<'a> {
    out: &'a mut Vec<u8>,
    bits: Bits,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            bits: Bits {
                at: out.len(),
                buffer: 0,
                count: 0,
            },
            out,
        }
    }

    /// Makes room for `bits` more bits, and for the 8 bytes that are written at a time.
    fn reserve(&mut self, bits: usize) {
        self.out.resize(self.bits.at + bits / 8 + 16, 0);
    }

    /// Writes a stored block of at most 65535 bytes.
    pub(crate) fn stored(&mut self, bytes: &[u8], last: bool) {
        self.reserve(3);
        self.bits.put(self.out, u64::from(last), 3);
        self.align();
        let length = bytes.len() as u16;
        self.out.extend_from_slice(&length.to_le_bytes());
        self.out.extend_from_slice(&(!length).to_le_bytes());
        self.out.extend_from_slice(bytes);
        self.bits.at = self.out.len();
    }

    /// Pads with zeros to a whole byte, the last one of `out`.
    fn align(&mut self) {
        // The bits left are in `out` already.
        self.bits.at += usize::from(self.bits.count > 0);
        (self.bits.buffer, self.bits.count) = (0, 0);
        self.out.truncate(self.bits.at);
    }

    /// Ends the data on a whole byte.
    pub(crate) fn finish(mut self) {
        self.align();
    }
}
