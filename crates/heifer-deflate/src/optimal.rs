//! Slow compression: all the matches of a part are found once, then the cheapest way through them
//! is searched several times, each time with the codes that the last one leads to.

use crate::deflate::{
    Counts, LENGTH_SYMBOLS, Sequence, Writer, common_length, distance_symbol, write_counted_block,
};
use crate::parts::{LOG_BITS, LONGEST_CODE, MAX_MATCH, WINDOW, gain, hash, log2, word};
use crate::{DISTANCE_EXTRA, LENGTH_EXTRA, fixed_lengths};

const HASH_BITS: u32 = 16;
const SHORT_HASH_BITS: u32 = 14;
/// Earlier positions compared with each one.
const SEARCH_DEPTH: u32 = 64;
/// Times that the cheapest way is searched.
const PASSES: u32 = 4;
/// Fractional bits of the prices.
const PRICE_BITS: u32 = 8;
/// Literals and matches after which a block may end.
const CHUNK_TOKENS: usize = 2048;

/// Up to this length, every way is tried: the fixed codes, and the matches inside the longest ones.
const FEW_BYTES: usize = 4096;

/// Writes `input[start..]`.
pub(crate) fn encode(input: &[u8], start: usize, last: bool, writer: &mut Writer<'_>) {
    let matches = Matches::new(input, start);
    let bytes = &input[start..];
    let mut best = (usize::MAX, Vec::new(), Vec::new());
    let mut improve = |mut sequences: Vec<Sequence>| {
        for pass in 0..=PASSES {
            let blocks = split(bytes, &sequences);
            let next = (pass < PASSES).then(|| matches.cheapest(input, &blocks));
            let cost = blocks.iter().map(|block| block.cost).sum();
            if cost < best.0 {
                best = (cost, sequences, blocks);
            }
            match next {
                Some(next) => sequences = next,
                None => break,
            }
        }
    };
    improve(matches.first(input));
    if bytes.len() <= FEW_BYTES {
        let fixed = Block::new(Counts::new(&[], &[]), 0, bytes.len());
        improve(matches.cheapest(input, &[fixed]));
    }
    let (_, sequences, blocks) = best;
    let (mut at, mut sequence) = (start, 0);
    let count = blocks.len();
    for (index, block) in blocks.iter().enumerate() {
        write_counted_block(
            writer,
            &input[at..at + block.bytes],
            &sequences[sequence..sequence + block.sequences],
            &block.counts,
            LONGEST_CODE,
            last && index + 1 == count,
        );
        at += block.bytes;
        sequence += block.sequences;
    }
}

/// Some sequences that share their codes, and the number of bytes that they stand for.
struct Block {
    sequences: usize,
    bytes: usize,
    counts: Counts,
    /// Its size in bits.
    cost: usize,
    /// Whether the fixed codes are shorter than its own ones.
    fixed: bool,
}

impl Block {
    fn new(counts: Counts, sequences: usize, bytes: usize) -> Self {
        let [fixed, own] = counts.sizes(LONGEST_CODE);
        Self {
            sequences,
            bytes,
            counts,
            cost: fixed.min(own),
            fixed: fixed <= own,
        }
    }

    fn join(&self, next: &Self) -> Self {
        Self::new(
            self.counts.plus(&next.counts),
            self.sequences + next.sequences,
            self.bytes + next.bytes,
        )
    }
}

/// Cuts `sequences`, which code `bytes`, in blocks.
fn split(mut bytes: &[u8], mut sequences: &[Sequence]) -> Vec<Block> {
    let mut blocks = Vec::new();
    while !sequences.is_empty() || blocks.is_empty() {
        let (mut count, mut tokens, mut length) = (0, 0, 0);
        while tokens < CHUNK_TOKENS && count < sequences.len() {
            tokens += sequences[count].literals as usize + 1;
            length += (sequences[count].literals + u32::from(sequences[count].length)) as usize;
            count += 1;
        }
        let counts = Counts::new(&bytes[..length], &sequences[..count]);
        blocks.push(Block::new(counts, count, length));
        (bytes, sequences) = (&bytes[length..], &sequences[count..]);
    }
    // Join the two neighbours that gain the most from it, until none does.
    let mut joined: Vec<Block> = blocks.windows(2).map(|two| two[0].join(&two[1])).collect();
    loop {
        let gain = |at: usize| (blocks[at].cost + blocks[at + 1].cost).checked_sub(joined[at].cost);
        let best = (0..joined.len())
            .filter_map(|at| gain(at).map(|gain| (gain, at)))
            .max();
        let Some((_, at)) = best else {
            return blocks;
        };
        blocks[at] = joined.remove(at);
        blocks.remove(at + 1);
        if at > 0 {
            joined[at - 1] = blocks[at - 1].join(&blocks[at]);
        }
        if at < joined.len() {
            joined[at] = blocks[at].join(&blocks[at + 1]);
        }
    }
}

/// The matches of each position of a part.
struct Matches {
    /// Where the part starts.
    start: usize,
    /// The length in the high 16 bits and the distance in the low ones: the nearest match of each
    /// length, by growing length.
    list: Vec<u32>,
    /// Where the matches of each position start in the list, and where the last ones end.
    starts: Vec<u32>,
}

impl Matches {
    fn new(input: &[u8], start: usize) -> Self {
        let mut matches = Self {
            start,
            list: Vec::new(),
            starts: Vec::with_capacity(input.len() - start + 1),
        };
        let mut tree = Tree::new(input);
        for at in start.saturating_sub(WINDOW)..start {
            tree.find(at, None);
        }
        let mut covered = start;
        for at in start..input.len() {
            matches.starts.push(matches.list.len() as u32);
            if at < covered {
                // Inside one of the longest matches, others are of little use.
                tree.find(at, None);
                continue;
            }
            tree.find(at, Some(&mut matches.list));
            let longest = matches
                .list
                .last()
                .map_or(0, |found| (found >> 16) as usize);
            let found = matches.starts.last() != Some(&(matches.list.len() as u32));
            if found && longest == MAX_MATCH && input.len() - start > FEW_BYTES {
                covered = at + longest;
            }
        }
        matches.starts.push(matches.list.len() as u32);
        matches
    }

    fn at(&self, index: usize) -> &[u32] {
        &self.list[self.starts[index] as usize..self.starts[index + 1] as usize]
    }

    /// The match that saves the most everywhere, for a first idea of the codes. With too many short
    /// matches at first, their codes would stay cheap in the next passes.
    fn first(&self, input: &[u8]) -> Vec<Sequence> {
        let literals = Counts::new(
            &input[self.start..],
            &[Sequence::new(input.len() - self.start, 0, 0)],
        );
        let price = literals.literal_price().unwrap_or(0);
        let best = |at: usize| {
            self.at(at)
                .iter()
                .map(|&found| {
                    let (length, distance) = (found >> 16, found & 0xFFFF);
                    (gain(length as usize, distance as usize, price), found)
                })
                .max()
                .filter(|&(gain, _)| gain > 0)
                .unwrap_or((0, 0))
        };
        self.path(input, |at| {
            let (gain, found) = best(at);
            // A better match one byte later is worth a literal.
            let next = if at + 2 < self.starts.len() {
                best(at + 1).0
            } else {
                0
            };
            if next > gain { 0 } else { found }
        })
    }

    /// The sequences that follow the choice of each position: a match, or 0 for a literal.
    fn path(&self, input: &[u8], choice: impl Fn(usize) -> u32) -> Vec<Sequence> {
        let length = input.len() - self.start;
        let mut sequences = Vec::new();
        let (mut at, mut matched) = (0, 0);
        while at < length {
            let found = choice(at);
            if found == 0 {
                at += 1;
                // The blocks of a long run of literals may differ.
                if at - matched == CHUNK_TOKENS {
                    sequences.push(Sequence::new(at - matched, 0, 0));
                    matched = at;
                }
                continue;
            }
            let (length, distance) = ((found >> 16) as usize, (found & 0xFFFF) as usize);
            sequences.push(Sequence::new(at - matched, length, distance));
            at += length;
            matched = at;
        }
        if matched < length {
            sequences.push(Sequence::new(length - matched, 0, 0));
        }
        sequences
    }

    /// The cheapest sequences with the codes of `blocks`.
    fn cheapest(&self, input: &[u8], blocks: &[Block]) -> Vec<Sequence> {
        let bytes = &input[self.start..];
        // From the end: the cost from each position to the end, and the first step of the way.
        let mut costs = vec![0u32; bytes.len() + 1];
        let mut choices = vec![0u32; bytes.len()];
        let mut end = bytes.len();
        for block in blocks.iter().rev() {
            let prices = Prices::new(block);
            let start = end - block.bytes;
            for at in (start..end).rev() {
                let mut best = prices.literals[usize::from(bytes[at])] + costs[at + 1];
                let mut choice = 0;
                let mut length = 3;
                for &found in self.at(at) {
                    let longest = (found >> 16) as usize;
                    let distance = found & 0xFFFF;
                    let price = prices.distances[distance_symbol(distance as usize)];
                    let lengths = &prices.lengths[length - 3..=longest - 3];
                    for (length, (more, cost)) in (length as u32..)
                        .zip(lengths.iter().zip(&costs[at + length..=at + longest]))
                    {
                        let cost = price + more + cost;
                        if cost < best {
                            (best, choice) = (cost, length << 16 | distance);
                        }
                    }
                    length = longest + 1;
                }
                costs[at] = best;
                choices[at] = choice;
            }
            end = start;
        }
        self.path(input, |at| choices[at])
    }
}

/// What each symbol of a block costs, with its extra bits, in 256ths of a bit: a part of a few MiB
/// fits in 32 bits.
struct Prices {
    literals: [u32; 256],
    lengths: [u32; 256],
    distances: [u32; 30],
}

impl Prices {
    fn new(block: &Block) -> Self {
        fn prices<const N: usize>(counts: &[u32; N]) -> [u32; N] {
            let log2 = |count: u32| (log2(count) >> (LOG_BITS - PRICE_BITS)) as u32;
            let total = log2(counts.iter().sum());
            // A symbol that is not used yet costs more than one that is used once.
            counts.map(|count| match count {
                0 => total + (1 << PRICE_BITS),
                _ => (total - log2(count)).max(1 << PRICE_BITS >> 1),
            })
        }
        let (symbols, mut distances) = if block.fixed {
            let bits = |length: u8| u32::from(length) << PRICE_BITS;
            let literals = fixed_lengths();
            (std::array::from_fn(|at| bits(literals[at])), [bits(5); 30])
        } else {
            (
                prices(&block.counts.literals),
                prices(&block.counts.distances),
            )
        };
        for (price, extra) in distances.iter_mut().zip(DISTANCE_EXTRA) {
            *price += u32::from(extra) << PRICE_BITS;
        }
        Self {
            literals: std::array::from_fn(|byte| symbols[byte]),
            lengths: LENGTH_SYMBOLS.map(|symbol| {
                let symbol = usize::from(symbol);
                symbols[257 + symbol] + (u32::from(LENGTH_EXTRA[symbol]) << PRICE_BITS)
            }),
            distances,
        }
    }
}

/// The positions of the window with the same hash, as a binary tree sorted by the bytes that
/// follow: on the way down to the place of a new position are its longest matches. Newer positions
/// are above older ones. Positions are stored plus one, 0 is none.
struct Tree<'a> {
    input: &'a [u8],
    heads: Vec<u32>,
    short_heads: Vec<u32>,
    /// The positions below each one, with lower then with higher bytes.
    below: Vec<[u32; 2]>,
}

impl<'a> Tree<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            heads: vec![0; 1 << HASH_BITS],
            short_heads: vec![0; 1 << SHORT_HASH_BITS],
            below: vec![[0; 2]; WINDOW],
        }
    }

    /// Adds the position `at`, and its matches to `list`.
    fn find(&mut self, at: usize, mut list: Option<&mut Vec<u32>>) {
        let longest = MAX_MATCH.min(self.input.len() - at);
        if longest < 4 {
            return;
        }
        let word = word(self.input, at);
        let mark = at as u32 + 1;
        // The position one window before has the place of the new one in the tree.
        let near =
            |head: u32| Some(head as usize).filter(|&head| head != 0 && at + 1 - head < WINDOW);
        let mut best = 3;
        let short = std::mem::replace(
            &mut self.short_heads[hash(word << 8, SHORT_HASH_BITS)],
            mark,
        );
        if let (Some(list), Some(head)) = (&mut list, near(short)) {
            let from = head - 1;
            if self.input[from..from + 3] == self.input[at..at + 3] {
                list.push(3 << 16 | (at - from) as u32);
            }
        }
        let mut next = std::mem::replace(&mut self.heads[hash(word, HASH_BITS)], mark);
        // The two places where the rest of the tree goes, and the lengths known to match there.
        let mut places = [(at % WINDOW, 0), (at % WINDOW, 1)];
        let mut known = [0, 0];
        for _ in 0..SEARCH_DEPTH {
            let Some(head) = near(next) else {
                break;
            };
            let from = head - 1;
            let start = known[0].min(known[1]);
            let length =
                start + common_length(self.input, from + start, at + start, longest - start);
            if length > best {
                best = length;
                if let Some(list) = &mut list {
                    list.push((length as u32) << 16 | (at - from) as u32);
                }
            }
            if length == longest {
                // The same bytes: the new position takes the place of this one.
                let [lower, higher] = self.below[from % WINDOW];
                self.below[places[0].0][places[0].1] = lower;
                self.below[places[1].0][places[1].1] = higher;
                return;
            }
            // This position goes on one side, and the search goes on below it, on the other one.
            let side = usize::from(self.input[from + length] > self.input[at + length]);
            self.below[places[side].0][places[side].1] = next;
            places[side] = (from % WINDOW, 1 - side);
            known[side] = length;
            next = self.below[from % WINDOW][1 - side];
        }
        for (position, side) in places {
            self.below[position][side] = 0;
        }
    }
}
