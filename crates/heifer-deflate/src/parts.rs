//! Compression at several levels, of data cut in parts that several threads can share.

use crate::deflate::{Counts, Sequence, Writer, common_length, write_counted_block};
use crate::optimal;

/// How much time to spend on smaller data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// The fastest: only the last occurrence of the same bytes is tried.
    Fastest,
    /// Few matches are compared.
    Fast,
    /// Many matches are compared, at the next position too.
    Medium,
    /// The cheapest of all the ways to write the matches, found in several passes.
    Slow,
}

pub(crate) const MAX_MATCH: usize = 258;
pub(crate) const WINDOW: usize = 32768;
const HASH_BITS: u32 = 15;
const SHORT_HASH_BITS: u32 = 12;
/// Four codes of this length are written at once.
pub(crate) const LONGEST_CODE: usize = 14;
/// Literals and matches after which a block may end.
const CHUNK_TOKENS: usize = 4096;

/// Compresses `input[start..]` as Deflate blocks that end on a byte, appended to `out`: the parts
/// of some data, one after the other and with the `last` one marked, are a Deflate stream.
///
/// `input[..start]` is what comes before in the data: up to 32 KiB of it are of use. `input` must
/// be shorter than 2 GiB.
pub fn encode_part(input: &[u8], start: usize, last: bool, level: Level, out: &mut Vec<u8>) {
    if level == Level::Slow {
        let mut writer = Writer::new(out);
        optimal::encode(input, start, last, &mut writer);
        if !last {
            // An empty stored block ends on a byte.
            writer.stored(&[], false);
        }
        return writer.finish();
    }
    let mut blocks = Blocks::new(input, start, level, out);
    match level {
        Level::Fastest => single(&mut blocks),
        _ => lazy(&mut blocks),
    }
    blocks.finish(last);
}

/// The Adler-32 checksum of some data, from those of its two halves and the length of the second.
pub fn join_adler32(first: u32, second: u32, second_length: usize) -> u32 {
    const MODULO: u64 = 65521;
    let split = |sum: u32| (u64::from(sum & 0xFFFF), u64::from(sum >> 16));
    let ((a1, b1), (a2, b2)) = (split(first), split(second));
    // The sum starts at 1, which the second half counts once more.
    let before = a1 + MODULO - 1;
    let a = (before + a2) % MODULO;
    let b = (b1 + b2 + before * (second_length as u64 % MODULO)) % MODULO;
    (b << 16 | a) as u32
}

/// The blocks of a part. A block ends when what comes next is better off with its own codes.
struct Blocks<'a, 'b> {
    level: Level,
    writer: Writer<'b>,
    input: &'a [u8],
    /// The sequences of the block and, from `chunk` on, of the chunk that may still leave it.
    sequences: Vec<Sequence>,
    counts: Option<Counts>,
    chunk: usize,
    /// Starts of the block and of the chunk, and end of the last match.
    block_start: usize,
    chunk_start: usize,
    matched: usize,
    /// Literals and matches after which a chunk ends.
    chunk_tokens: usize,
    /// Literals and matches of the chunk, up to the last match.
    tokens: usize,
}

impl<'a, 'b> Blocks<'a, 'b> {
    fn new(input: &'a [u8], start: usize, level: Level, out: &'b mut Vec<u8>) -> Self {
        Self {
            level,
            writer: Writer::new(out),
            input,
            sequences: Vec::with_capacity(4 * CHUNK_TOKENS),
            counts: None,
            chunk: 0,
            block_start: start,
            chunk_start: start,
            matched: start,
            chunk_tokens: if level == Level::Fastest {
                1 << 16
            } else {
                CHUNK_TOKENS
            },
            tokens: 0,
        }
    }

    /// Adds a match at `at`, after the literals since the last one.
    #[inline(always)]
    fn matched(&mut self, at: usize, length: usize, distance: usize) {
        let literals = at - self.matched;
        self.sequences
            .push(Sequence::new(literals, length, distance));
        self.matched = at + length;
        self.tokens += literals + 1;
        if self.tokens >= self.chunk_tokens {
            self.end_chunk();
        }
    }

    /// Ends a chunk of literals only, once they are enough.
    #[inline(always)]
    fn literals(&mut self, at: usize) {
        if at - self.matched >= self.chunk_tokens {
            self.sequences.push(Sequence::new(at - self.matched, 0, 0));
            self.matched = at;
            self.end_chunk();
        }
    }

    /// Ends the chunk at the end of the last match.
    fn end_chunk(&mut self) {
        let (start, end) = (self.chunk_start, self.matched);
        if start == end {
            return;
        }
        let counts = Counts::new(&self.input[start..end], &self.sequences[self.chunk..]);
        self.counts = Some(match self.counts.take() {
            None => counts,
            Some(block) => {
                let both = block.plus(&counts);
                if self.level != Level::Fastest
                    && both.entropy() <= block.entropy() + counts.entropy()
                {
                    both
                } else {
                    write_counted_block(
                        &mut self.writer,
                        &self.input[self.block_start..start],
                        &self.sequences[..self.chunk],
                        &block,
                        LONGEST_CODE,
                        false,
                    );
                    self.sequences.drain(..self.chunk);
                    self.block_start = start;
                    counts
                }
            }
        });
        self.chunk = self.sequences.len();
        self.chunk_start = end;
        self.tokens = 0;
    }

    /// Ends the data: the bytes since the last match are literals.
    fn finish(mut self, last: bool) {
        let end = self.input.len();
        if self.matched < end {
            self.sequences.push(Sequence::new(end - self.matched, 0, 0));
            self.matched = end;
        }
        self.end_chunk();
        let counts = self.counts.unwrap_or_else(|| Counts::new(&[], &[]));
        write_counted_block(
            &mut self.writer,
            &self.input[self.block_start..],
            &self.sequences,
            &counts,
            LONGEST_CODE,
            last,
        );
        if !last {
            // An empty stored block ends on a byte.
            self.writer.stored(&[], false);
        }
        self.writer.finish();
    }
}

impl Counts {
    pub(crate) fn plus(&self, other: &Self) -> Self {
        let mut sum = self.clone();
        for (count, other) in sum.literals.iter_mut().zip(&other.literals) {
            *count += other;
        }
        for (count, other) in sum.distances.iter_mut().zip(&other.distances) {
            *count += other;
        }
        sum
    }

    /// About how many bits a block takes, without the extra bits of its matches.
    fn entropy(&self) -> u64 {
        let mut bits = 0;
        let mut used = 0;
        for counts in [&self.literals[..], &self.distances] {
            let mut total = 0;
            for &count in counts {
                bits -= i64::from(count) * log2(count);
                total += count;
                used += i64::from(count != 0);
            }
            bits += i64::from(total) * log2(total);
        }
        // The header: about three bits for each code length.
        (bits as u64 >> LOG_BITS) + 60 + 3 * used as u64
    }
}

/// Fractional bits of [`log2`].
pub(crate) const LOG_BITS: u32 = 12;

/// The logarithms of 1 to 2, by steps of 1/256.
const LOGS: [u16; 256] = {
    let mut logs = [0; 256];
    let mut step = 0;
    while step < 256 {
        // Each square gives the next bit.
        let mut value = (256 + step as u64) << 22;
        let mut bit = 0;
        while bit < LOG_BITS {
            value = (value * value) >> 30;
            logs[step] = logs[step] << 1 | (value >> 31) as u16;
            if value >> 31 != 0 {
                value >>= 1;
            }
            bit += 1;
        }
        step += 1;
    }
    logs
};

/// The logarithm of a count, 0 for 0. In integers: every machine must write the same data.
#[inline(always)]
pub(crate) fn log2(count: u32) -> i64 {
    let top = (count | 1).ilog2();
    let step = (u64::from(count) << 8 >> top) as usize & 255;
    i64::from(top << LOG_BITS | u32::from(LOGS[step]))
}

/// The previous positions of the same bytes, in 16 bits: that is twice the window, so a position
/// that is too old is seen as such or, as the bytes are compared, does no harm.
struct Chains<'a> {
    input: &'a [u8],
    /// Last position of each hash of four bytes, and before it that of each position.
    heads: Box<[u16; 1 << HASH_BITS]>,
    previous: Box<[u16; WINDOW]>,
    /// Last position of each hash of three bytes.
    short_heads: Box<[u16; 1 << SHORT_HASH_BITS]>,
}

#[inline(always)]
pub(crate) fn word(input: &[u8], at: usize) -> u32 {
    input[at..]
        .first_chunk::<4>()
        .map_or(0, |bytes| u32::from_le_bytes(*bytes))
}

#[inline(always)]
pub(crate) fn hash(word: u32, bits: u32) -> usize {
    (word.wrapping_mul(0x9E37_79B1) >> (32 - bits)) as usize
}

impl<'a> Chains<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            heads: Box::new([0; 1 << HASH_BITS]),
            previous: Box::new([0; WINDOW]),
            short_heads: Box::new([0; 1 << SHORT_HASH_BITS]),
        }
    }

    /// Records `at`, and gives the last positions with the same four and three bytes.
    #[inline(always)]
    fn record(&mut self, at: usize) -> (u16, u16) {
        let word = word(self.input, at);
        let head = &mut self.heads[hash(word, HASH_BITS)];
        let short_head = &mut self.short_heads[hash(word << 8, SHORT_HASH_BITS)];
        self.previous[at % WINDOW] = *head;
        (
            std::mem::replace(head, at as u16),
            std::mem::replace(short_head, at as u16),
        )
    }

    /// Records `at` and gives the length and distance of its longest match, if longer than
    /// `best`.
    #[inline]
    fn find(&mut self, at: usize, mut best: usize, depth: u32) -> (usize, usize) {
        let (mut candidate, short) = self.record(at);
        let longest = MAX_MATCH.min(self.input.len() - at);
        let mut found = 0;
        if best >= longest {
            return (0, 0);
        }
        best = best.max(3);
        let mut tail = word(self.input, at + best - 3);
        let mut last = 0;
        for _ in 0..depth {
            let distance = usize::from((at as u16).wrapping_sub(candidate));
            if distance <= last || distance > WINDOW || distance > at {
                break;
            }
            last = distance;
            let from = at - distance;
            // Only a candidate that agrees one byte further can be longer.
            if word(self.input, from + best - 3) == tail {
                let length = common_length(self.input, from, at, longest);
                if length > best {
                    (best, found) = (length, distance);
                    if length >= NICE_MATCH || length == longest {
                        break;
                    }
                    tail = word(self.input, at + best - 3);
                }
            }
            candidate = self.previous[from % WINDOW];
        }
        let _ = short;
        if found == 0 { (0, 0) } else { (best, found) }
    }
}

const NICE_MATCH: usize = 128;

/// Eight bytes, the first one lowest.
#[inline(always)]
fn long_word(input: &[u8], at: usize) -> u64 {
    input[at..]
        .first_chunk::<8>()
        .map_or(0, |bytes| u64::from_le_bytes(*bytes))
}

/// Tries the last position with the same six bytes, and looks at fewer and fewer positions where
/// there are no matches.
fn single(blocks: &mut Blocks<'_, '_>) {
    const BITS: u32 = 12;
    let input = blocks.input;
    let mut heads = [0u16; 1 << BITS];
    let mut at = blocks.matched;
    let end = input.len().saturating_sub(8);
    let mut misses = 0;
    while at < end {
        let word = long_word(input, at);
        let hash = ((word).wrapping_mul(0x9E37_79B1_85EB_CA87) >> (64 - BITS)) as usize;
        let distance = usize::from((at as u16).wrapping_sub(heads[hash]));
        heads[hash] = at as u16;
        // A hash that is new gives the position 0, one window before the start of most parts.
        if distance.wrapping_sub(1) < (WINDOW - 1).min(at) {
            let same = (word ^ long_word(input, at - distance)).trailing_zeros() / 8;
            if same >= 8 {
                let longest = MAX_MATCH.min(input.len() - at);
                let mut length = common_length(input, at - distance, at, longest);
                // The positions that were left out may be part of it.
                while at > blocks.matched
                    && at > distance
                    && length < MAX_MATCH
                    && input[at - 1] == input[at - 1 - distance]
                {
                    at -= 1;
                    length += 1;
                }
                blocks.matched(at, length, distance);
                at += length;
                // Large flat parts take many matches of the longest length.
                while length == MAX_MATCH {
                    let longest = MAX_MATCH.min(input.len() - at);
                    length = common_length(input, at - distance, at, longest);
                    if length < 8 {
                        break;
                    }
                    blocks.matched(at, length, distance);
                    at += length;
                }
                misses /= 2;
                continue;
            }
        }
        at += 1 + (misses >> 2).min(32);
        misses += 1;
        blocks.literals(at.min(end));
    }
}

fn lazy(blocks: &mut Blocks<'_, '_>) {
    let input = blocks.input;
    let mut chains = Chains::new(input);
    let mut at = blocks.matched;
    for before in at.saturating_sub(WINDOW)..at {
        chains.record(before);
    }
    let end = input.len().saturating_sub(4);
    while at < end {
        let (mut length, mut distance) = chains.find(at, 0, 64);
        if length == 0 {
            at += 1;
            blocks.literals(at);
            continue;
        }
        let mut recorded = at + 1;
        while length < 32 && at + 1 < end {
            let next = chains.find(at + 1, length, 32);
            recorded = at + 2;
            if next.0 <= length {
                break;
            }
            (length, distance) = next;
            at += 1;
        }
        blocks.matched(at, length, distance);
        for inside in recorded..(at + length).min(end) {
            chains.record(inside);
        }
        at += length;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adler32, decode};

    const LEVELS: [Level; 4] = [Level::Fastest, Level::Fast, Level::Medium, Level::Slow];

    /// Encodes `input` in parts of these sizes, and gives the size of the stream.
    fn round_trip(input: &[u8], size: usize, level: Level) -> usize {
        let mut encoded = vec![0x78, 0x9C];
        let mut checksum = 1;
        let count = input.len().div_ceil(size).max(1);
        for index in 0..count {
            let start = index * size;
            let end = input.len().min(start + size);
            let before = start.min(WINDOW);
            let last = index + 1 == count;
            encode_part(
                &input[start - before..end],
                before,
                last,
                level,
                &mut encoded,
            );
            checksum = join_adler32(checksum, adler32(&input[start..end]), end - start);
        }
        assert_eq!(checksum, adler32(input));
        encoded.extend_from_slice(&checksum.to_be_bytes());
        let mut decoded = vec![0; input.len()];
        decode(&encoded, &mut decoded).unwrap();
        assert!(decoded == input, "{level:?} {size}");
        encoded.len()
    }

    #[test]
    fn parts_join_in_one_stream() {
        let mut state = 1u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let noise: Vec<u8> = (0..150_000).map(|_| random()).collect();
        let mixed: Vec<u8> = (0..300_000usize)
            .map(|at| match at / 1000 % 5 {
                0 => 0,
                1 => random().leading_zeros() as u8,
                2 => ((at * at) >> 9) as u8 & 31,
                3 => noise[at / 7],
                _ => (at % 37) as u8,
            })
            .collect();
        let far = [&noise[..40_000], &noise[..40_000], &noise[8_000..39_000]].concat();
        for level in LEVELS {
            for length in 0..70 {
                round_trip(&noise[..length], 1000, level);
                round_trip(&vec![7; length], 1000, level);
                round_trip(&mixed[2000..2000 + length], 1 + length / 3, level);
            }
            assert!(round_trip(&noise, 100_000, level) < 150_100);
            let flat = round_trip(&vec![0; 1_000_000], 300_000, level);
            assert!(flat < 1_300, "{level:?} {flat}");
            // The fastest level only tries a few positions of noise.
            assert!(round_trip(&far, 200_000, level) < 82_000 || level == Level::Fastest);
            let whole = round_trip(&mixed, 300_000, level);
            let most = if level == Level::Fastest {
                130_000
            } else {
                110_000
            };
            assert!(whole < most, "{level:?} {whole}");
            for size in [299_999, 70_000, 32_768, 1000] {
                round_trip(&mixed, size, level);
            }
        }
    }

    #[test]
    fn logarithms() {
        assert_eq!(
            [0, 1, 2, 1 << 20].map(log2),
            [0, 0, 1 << LOG_BITS, 20 << LOG_BITS]
        );
        for count in 1..5000 {
            let exact = f64::from(count).log2();
            assert!((log2(count) as f64 / f64::from(1 << LOG_BITS) - exact).abs() < 0.006);
        }
    }
}
