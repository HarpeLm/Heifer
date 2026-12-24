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
