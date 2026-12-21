//! Groups of prefix codes shared by tiles whose symbols are alike (RFC 9649 §3.7.2.2).

use super::entropy::{entropy, log2};
use super::lz77::{Token, prefix};
use super::threads;
use super::transform::{ChannelCosts, TileMap, tiles};

/// Position of the five alphabets when laid end to end: green with lengths and cache indices, red,
/// blue, alpha, distances.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub cache_bits: u32,
}

impl Layout {
    /// First colour cache symbol.
    pub(super) const CACHE: usize = 256 + 24;

    pub(super) const fn red(self) -> usize {
        if self.cache_bits == 0 {
            Self::CACHE
        } else {
            Self::CACHE + (1 << self.cache_bits)
        }
    }
    pub(super) const fn blue(self) -> usize {
        self.red() + 256
    }
    pub(super) const fn alpha(self) -> usize {
        self.red() + 512
    }
    pub(super) const fn distance(self) -> usize {
        self.red() + 768
    }
    pub(super) const fn symbols(self) -> usize {
        self.distance() + 40
    }
    /// Range of each alphabet, in the order the codes are stored.
    pub(super) const fn alphabets(self) -> [std::ops::Range<usize>; 5] {
        [
            0..self.red(),
            self.red()..self.blue(),
            self.blue()..self.alpha(),
            self.alpha()..self.distance(),
            self.distance()..self.symbols(),
        ]
    }

    /// Calls `f` with each symbol of a token.
    #[inline]
    pub(super) fn symbols_of(self, token: Token, p: u32, mut f: impl FnMut(usize)) {
        if token.length > 0 {
            f(256 + prefix(u32::from(token.length)).0);
            f(self.distance() + prefix(token.code).0);
        } else if token.code > 0 {
            f(Self::CACHE + token.code as usize - 1);
        } else {
            let [b, g, r, a] = p.to_le_bytes().map(usize::from);
            f(g);
            f(self.red() + r);
            f(self.blue() + b);
            f(self.alpha() + a);
        }
    }
}

/// Cost of a symbol a code does not have yet: it also lengthens the header.
const NEW_SYMBOL: f32 = 5.0;

/// Costs in 1/256 bits of the symbols of a group.
fn symbol_costs(counts: &[u32], layout: Layout, out: &mut [u16]) {
    for range in layout.alphabets() {
        let counts = &counts[range.clone()];
        let total: u32 = counts.iter().sum();
        let whole = log2(total.max(1) as f32);
        for (cost, &n) in out[range].iter_mut().zip(counts) {
            let bits = if n > 0 {
                whole - log2(n as f32)
            } else {
                whole + NEW_SYMBOL
            };
            *cost = (bits * 256.0) as u16;
        }
    }
}

/// The group of each tile, and the costs of the symbols of each group.
pub(super) struct Groups {
    pub layout: Layout,
    pub map: TileMap<u16>,
    costs: Vec<u16>,
}

impl Groups {
    /// One group for the whole image.
    pub(super) fn single(layout: Layout, width: usize, height: usize, counts: &[u32]) -> Self {
        let mut costs = vec![0; layout.symbols()];
        symbol_costs(counts, layout, &mut costs);
        // Tiles as large as the image.
        let bits = usize::BITS - width.max(height).leading_zeros();
        Self {
            layout,
            map: TileMap::new(width, height, bits, 0),
            costs,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.costs.len() / self.layout.symbols()
    }

    #[inline]
    pub(super) fn at(&self, x: usize, y: usize) -> usize {
        usize::from(self.map.tiles[(y >> self.map.bits) * self.map.cols + (x >> self.map.bits)])
    }

    #[inline]
    pub(super) fn costs(&self, group: usize) -> &[u16] {
        let n = self.layout.symbols();
        &self.costs[group * n..(group + 1) * n]
    }

    /// Costs of the literals of each group, for the choice of transforms.
    pub(super) fn channel_costs(&self) -> Vec<ChannelCosts> {
        let l = self.layout;
        (0..self.count())
            .map(|g| {
                let costs = self.costs(g);
                let mut out = [0; 1024];
                for (i, start) in [l.blue(), 0, l.red(), l.alpha()].into_iter().enumerate() {
                    out[i * 256..(i + 1) * 256].copy_from_slice(&costs[start..start + 256]);
                }
                out
            })
            .collect()
    }
}

/// Counts of the symbols of the whole image.
pub(super) fn histogram(px: &[u32], tokens: &[Token], layout: Layout) -> Vec<u32> {
    let mut counts = vec![0; layout.symbols()];
    let mut i = 0;
    for &token in tokens {
        layout.symbols_of(token, px[i], |s| counts[s] += 1);
        i += token.pixels();
    }
    counts
}

/// The symbols that occur in a tile, with their counts.
type Sparse = Vec<(u16, u32)>;

/// Symbols of each tile, in raster order.
fn tile_histograms(
    px: &[u32],
    width: usize,
    tokens: &[Token],
    layout: Layout,
    bits: u32,
    workers: usize,
) -> Vec<Sparse> {
    let height = px.len() / width;
    let cols = tiles(width, bits);
    // First token that starts in each row of tiles, and its position.
    let band = width << bits;
    let mut starts = Vec::with_capacity(tiles(height, bits) + 1);
    let mut position = 0;
    for (t, token) in tokens.iter().enumerate() {
        while position >= starts.len() * band {
            starts.push((t, position));
        }
        position += token.pixels();
    }
    let end = (tokens.len(), position);
    starts.resize(tiles(height, bits) + 1, end);
    let rows = threads::map(tiles(height, bits), workers, |ty| {
        let symbols = layout.symbols();
        let mut dense = vec![0u32; cols * symbols];
        let (first, mut i) = starts[ty];
        for &token in &tokens[first..starts[ty + 1].0] {
            let counts = &mut dense[((i % width) >> bits) * symbols..][..symbols];
            layout.symbols_of(token, px[i], |s| counts[s] += 1);
            i += token.pixels();
        }
        dense
            .chunks_exact(symbols)
            .map(|counts| {
                let used = counts.iter().enumerate().filter(|&(_, &n)| n > 0);
                used.map(|(s, &n)| (s as u16, n)).collect()
            })
            .collect::<Vec<Sparse>>()
    });
    rows.concat()
}

/// Estimated bits of the header of a code for these counts.
fn header_bits(counts: &[u32]) -> f32 {
    let total: u32 = counts.iter().sum();
    let used = counts.iter().filter(|&&n| n > 0).count();
    if used <= 2 {
        return if used < 2 { 11.0 } else { 19.0 };
    }
    let whole = log2(total as f32);
    let mut of_lengths = [0u32; 19];
    let mut extra = 0;
    let mut zeros = 0u32;
    let mut previous = 8;
    for &n in counts {
        if n == 0 {
            zeros += 1;
            continue;
        }
        if zeros > 0 {
            extra += zero_run(zeros, &mut of_lengths);
            zeros = 0;
        }
        let length = ((whole - log2(n as f32) + 0.5) as usize).clamp(1, 15);
        // Repeats are not modelled: one symbol for each length, half of one when it repeats.
        if length == previous {
            extra -= 1;
        }
        of_lengths[length] += 1;
        previous = length;
    }
    if zeros > 0 {
        extra += zero_run(zeros, &mut of_lengths);
    }
    50.0 + entropy(&of_lengths) + (extra as f32).max(0.0)
}

fn zero_run(zeros: u32, of_lengths: &mut [u32; 19]) -> i32 {
    match zeros {
        0..=2 => {
            of_lengths[0] += zeros;
            0
        }
        3..=10 => {
            of_lengths[17] += 1;
            3
        }
        _ => {
            let n = zeros.div_ceil(138);
            of_lengths[18] += n;
            7 * n as i32
        }
    }
}

/// Estimated bits of everything coded with these counts, extra bits aside.
fn total_bits(counts: &[u32], layout: Layout) -> f32 {
    layout
        .alphabets()
        .into_iter()
        .map(|r| entropy(&counts[r.clone()]) + header_bits(&counts[r]))
        .sum()
}

/// Same, of the sum of two histograms, computed in `scratch`.
fn merged_bits(a: &[u32], b: &[u32], layout: Layout, scratch: &mut [u32]) -> f32 {
    for ((s, x), y) in scratch.iter_mut().zip(a).zip(b) {
        *s = x + y;
    }
    total_bits(scratch, layout)
}

/// How hard to look for good groups.
#[derive(Clone, Copy)]
pub(super) struct Effort {
    /// Groups to start from.
    pub start: usize,
    /// Rounds of moving each tile to its cheapest group.
    pub rounds: usize,
}

/// Splits the tiles in groups. The second value holds the counts of each group.
pub(super) fn cluster(
    px: &[u32],
    width: usize,
    tokens: &[Token],
    layout: Layout,
    bits: u32,
    effort: Effort,
    workers: usize,
) -> (Groups, Vec<Vec<u32>>) {
    let histograms = tile_histograms(px, width, tokens, layout, bits, workers);
    let height = px.len() / width;
    let mut map = TileMap::new(width, height, bits, 0u16);
    let overall = histogram(px, tokens, layout);

    // Start: tiles of similar cost per symbol under the code of the whole image.
    let mut costs = vec![0; layout.symbols()];
    symbol_costs(&overall, layout, &mut costs);
    let mut order: Vec<(u32, u32)> = histograms
        .iter()
        .enumerate()
        .filter(|(_, h)| !h.is_empty())
        .map(|(t, h)| {
            let count: u32 = h.iter().map(|s| s.1).sum();
            ((tile_cost(h, &costs) / u64::from(count)) as u32, t as u32)
        })
        .collect();
    order.sort_unstable();
    let start = effort.start.min(order.len().div_ceil(2)).max(1);
    for (i, &(_, t)) in order.iter().enumerate() {
        map.tiles[t as usize] = (i * start / order.len()) as u16;
    }
    let mut counts = collect(&histograms, &map.tiles, start, layout);
    for _ in 0..effort.rounds {
        reassign(&histograms, &mut map, &mut counts, layout, workers);
    }
    merge(&mut map, &mut counts, layout, workers);
    for _ in 0..effort.rounds.min(2) {
        reassign(&histograms, &mut map, &mut counts, layout, workers);
    }
    let mut costs = vec![0; layout.symbols() * counts.len()];
    for (c, out) in counts.iter().zip(costs.chunks_exact_mut(layout.symbols())) {
        symbol_costs(c, layout, out);
    }
    (Groups { layout, map, costs }, counts)
}

fn tile_cost(histogram: &Sparse, costs: &[u16]) -> u64 {
    let cost = |&(s, n): &(u16, u32)| u64::from(n) * u64::from(costs[usize::from(s)]);
    histogram.iter().map(cost).sum()
}

fn collect(histograms: &[Sparse], groups: &[u16], count: usize, layout: Layout) -> Vec<Vec<u32>> {
    let mut counts = vec![vec![0; layout.symbols()]; count];
    for (h, &g) in histograms.iter().zip(groups) {
        let counts = &mut counts[usize::from(g)];
        for &(s, n) in h {
            counts[usize::from(s)] += n;
        }
    }
    counts
}

/// Moves each tile to the group that codes it best, and drops the groups left empty.
fn reassign(
    histograms: &[Sparse],
    map: &mut TileMap<u16>,
    counts: &mut Vec<Vec<u32>>,
    layout: Layout,
    workers: usize,
) {
    if counts.len() < 2 {
        return;
    }
    let mut costs = vec![0; layout.symbols() * counts.len()];
    for (c, out) in counts.iter().zip(costs.chunks_exact_mut(layout.symbols())) {
        symbol_costs(c, layout, out);
    }
    let mut members = vec![0u32; counts.len()];
    for &g in &map.tiles {
        members[usize::from(g)] += 1;
    }
    let whole = log2(map.tiles.len() as f32);
    // Naming a group takes bits in the image of groups, fewer when a neighbour has the same.
    let naming: Vec<u64> = members
        .iter()
        .map(|&n| ((whole - log2(n.max(1) as f32)) * 256.0) as u64)
        .collect();
    let cols = map.cols;
    let old = &map.tiles;
    let rows = threads::map(old.len() / cols, workers, |ty| {
        (ty * cols..(ty + 1) * cols)
            .map(|t| {
                let left = if t % cols > 0 { old[t - 1] } else { old[t] };
                let up = if t >= cols { old[t - cols] } else { left };
                if histograms[t].is_empty() {
                    return left;
                }
                let cost = |g: usize| {
                    let name = if g == usize::from(left) || g == usize::from(up) {
                        naming[g].min(384)
                    } else {
                        naming[g]
                    };
                    name + tile_cost(&histograms[t], &costs[g * layout.symbols()..])
                };
                (0..counts.len()).min_by_key(|&g| cost(g)).unwrap_or(0) as u16
            })
            .collect::<Vec<u16>>()
    });
    map.tiles = rows.concat();
    *counts = collect(histograms, &map.tiles, counts.len(), layout);
    renumber(map, counts, |g| g);
}

/// Applies `target` to the group of each tile, then numbers the groups that have symbols from zero.
fn renumber(map: &mut TileMap<u16>, counts: &mut Vec<Vec<u32>>, target: impl Fn(usize) -> usize) {
    let mut names = vec![None; counts.len()];
    let mut kept = 0u16;
    let mut old = std::mem::take(counts);
    for (g, c) in old.iter_mut().enumerate() {
        if target(g) == g && c.iter().any(|&n| n > 0) {
            names[g] = Some(kept);
            kept += 1;
            counts.push(std::mem::take(c));
        }
    }
    for g in &mut map.tiles {
        // A tile without symbols may name a group that is gone.
        *g = names[target(usize::from(*g))].unwrap_or(0);
    }
}

/// Merges the pairs of groups that are cheaper as one, best first.
fn merge(map: &mut TileMap<u16>, counts: &mut Vec<Vec<u32>>, layout: Layout, workers: usize) {
    let n = counts.len();
    if n < 2 {
        return;
    }
    let mut bits: Vec<f32> = threads::map(n, workers, |g| total_bits(&counts[g], layout));
    // Gain of merging g with each later group.
    let mut gains: Vec<Vec<f32>> = threads::map(n, workers, |g| {
        let mut scratch = vec![0; layout.symbols()];
        (g + 1..n)
            .map(|o| bits[g] + bits[o] - merged_bits(&counts[g], &counts[o], layout, &mut scratch))
            .collect()
    });
    let mut target: Vec<usize> = (0..n).collect();
    loop {
        let mut best = (0.0, 0, 0);
        for (g, row) in gains.iter().enumerate() {
            for (o, &gain) in row.iter().enumerate() {
                if gain > best.0 {
                    best = (gain, g, g + 1 + o);
                }
            }
        }
        let (_, a, b) = best;
        if b == 0 {
            break;
        }
        let gone = std::mem::take(&mut counts[b]);
        for (x, y) in counts[a].iter_mut().zip(&gone) {
            *x += y;
        }
        for t in &mut target {
            if *t == b {
                *t = a;
            }
        }
        bits[a] = total_bits(&counts[a], layout);
        let alive: Vec<usize> = (0..n).filter(|&g| target[g] == g && g != a).collect();
        let fresh = threads::map(alive.len(), workers.min(alive.len() / 16 + 1), |i| {
            let mut scratch = vec![0; layout.symbols()];
            let o = alive[i];
            bits[a] + bits[o] - merged_bits(&counts[a], &counts[o], layout, &mut scratch)
        });
        for (g, row) in gains.iter_mut().enumerate().take(b) {
            row[b - g - 1] = 0.0;
        }
        gains[b].fill(0.0);
        for (&o, gain) in alive.iter().zip(fresh) {
            let (low, high) = (a.min(o), a.max(o));
            gains[low][high - low - 1] = gain;
        }
    }
    renumber(map, counts, |g| target[g]);
}
