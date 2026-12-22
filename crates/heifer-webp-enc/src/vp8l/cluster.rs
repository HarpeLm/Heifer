//! Groups of prefix codes shared by tiles whose symbols are alike (RFC 9649 §3.7.2.2).

use super::entropy::{are_zeros, coded_bits, log2, n_log_n, symbol_bits};
use super::lz77::{Place, Token, prefix};
use super::threads;
use super::transform::{ChannelCosts, TileMap, costs_of_counts, tiles};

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
        if token.length() > 0 {
            f(256 + prefix(token.length() as u32).0);
            f(self.distance() + prefix(token.code()).0);
        } else if token.code() > 0 {
            f(Self::CACHE + token.code() as usize - 1);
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

/// Costs in 1/256 bits of the symbols of an alphabet, from `first` on.
pub(super) fn symbol_costs(counts: &[u32], first: usize, out: &mut [u16]) {
    let mut index = 0;
    symbol_bits(counts, NEW_SYMBOL, |bits| {
        if index >= first {
            out[index - first] = (bits * 256.0) as u16;
        }
        index += 1;
    });
}

/// Costs in 1/256 bits of the symbols of a group.
fn group_costs(counts: &[u32], layout: Layout, out: &mut [u16]) {
    for range in layout.alphabets() {
        let (counts, out) = (&counts[range.clone()], &mut out[range]);
        symbol_costs(counts, 0, out);
        let mut used = counts.iter().filter(|&&n| n > 0);
        if let (Some(&n), None) = (used.next(), used.next()) {
            // A lone symbol takes no bits: any other would give a bit to each.
            let bits = n.min(255) as u16 * 256;
            let others = out.iter_mut().zip(counts).filter(|(_, n)| **n == 0);
            others.for_each(|(cost, _)| *cost = bits.max(*cost));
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
        group_costs(counts, layout, &mut costs);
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

    /// The model of the pixels of each group, for the choice of transforms.
    pub(super) fn channel_costs(&self, px: &[u32], width: usize) -> Vec<ChannelCosts> {
        let mut counts = vec![[0u32; 1024]; self.count()];
        for (y, row) in px.chunks_exact(width).enumerate() {
            for (x, p) in row.iter().enumerate() {
                let counts = &mut counts[self.at(x, y)];
                for (channel, v) in p.to_le_bytes().into_iter().enumerate() {
                    counts[channel * 256 + usize::from(v)] += 1;
                }
            }
        }
        counts.iter().map(costs_of_counts).collect()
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

/// The symbols of each tile, in raster order. Much of the memory of large images goes there.
struct Histograms {
    rows: Vec<TileRow>,
    cols: usize,
}

struct TileRow {
    /// Where the counts of each tile end.
    ends: Vec<u32>,
    counts: Vec<Count>,
}

/// A symbol in the 12 low bits, and its count: those over 15 are split.
#[derive(Clone, Copy)]
struct Count(u16);

impl Count {
    const MOST: u32 = 15;

    #[inline]
    const fn get(self) -> (usize, u32) {
        ((self.0 & 0xfff) as usize, (self.0 >> 12) as u32)
    }
}

impl Histograms {
    /// The counts of tile `t`.
    #[inline]
    fn of(&self, t: usize) -> &[Count] {
        let row = &self.rows[t / self.cols];
        let col = t % self.cols;
        let start = if col == 0 { 0 } else { row.ends[col - 1] };
        &row.counts[start as usize..row.ends[col] as usize]
    }
}

fn tile_histograms(
    px: &[u32],
    width: usize,
    tokens: &[Token],
    layout: Layout,
    bits: u32,
    workers: usize,
) -> Histograms {
    let height = px.len() / width;
    let cols = tiles(width, bits);
    // First token that starts in each row of tiles, and its position.
    let mut starts = Vec::with_capacity(tiles(height, bits) + 1);
    let mut place = Place::default();
    for (t, token) in tokens.iter().enumerate() {
        while place.y >= starts.len() << bits {
            starts.push((t, place));
        }
        place.advance(token.pixels(), width);
    }
    starts.resize(tiles(height, bits) + 1, (tokens.len(), place));
    // Each thread takes a megabyte per hundred tiles or so.
    let rows = threads::map(tiles(height, bits), workers.min(4), |ty| {
        let symbols = layout.symbols();
        let mut dense = vec![0u32; cols * symbols];
        let mut used = vec![Vec::new(); cols];
        let (first, mut place) = starts[ty];
        for &token in &tokens[first..starts[ty + 1].0] {
            let tile = place.x >> bits;
            let counts = &mut dense[tile * symbols..][..symbols];
            layout.symbols_of(token, px[place.index], |s| {
                if counts[s] == 0 {
                    used[tile].push(s as u16);
                }
                counts[s] += 1;
            });
            place.advance(token.pixels(), width);
        }
        let mut row = TileRow {
            ends: Vec::with_capacity(cols),
            counts: Vec::with_capacity(used.iter().map(Vec::len).sum()),
        };
        for (used, dense) in used.iter().zip(dense.chunks_exact(symbols)) {
            for &s in used {
                let mut left = dense[usize::from(s)];
                while left > 0 {
                    let some = left.min(Count::MOST);
                    row.counts.push(Count((some as u16) << 12 | s));
                    left -= some;
                }
            }
            row.ends.push(row.counts.len() as u32);
        }
        row.counts.shrink_to_fit();
        row
    });
    Histograms { rows, cols }
}

/// Estimated bits of the header of a code for these counts.
fn header_bits(counts: &[u32]) -> f32 {
    let (total, used) = counts.iter().fold((0, 0), |(total, used), &n| {
        (total + n, used + u32::from(n > 0))
    });
    if used <= 2 {
        return if used < 2 { 11.0 } else { 19.0 };
    }
    let whole = log2(total as f32);
    let mut of_lengths = [0u32; 19];
    let mut extra = 0;
    let mut zeros = 0u32;
    let mut previous = 8;
    for counts in counts.chunks(16) {
        // Most symbols do not occur.
        if are_zeros(counts) {
            zeros += counts.len() as u32;
            continue;
        }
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
    }
    if zeros > 0 {
        extra += zero_run(zeros, &mut of_lengths);
    }
    50.0 + coded_bits(&of_lengths) + (extra as f32).max(0.0)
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
pub(super) fn total_bits(counts: &[u32], layout: Layout) -> f32 {
    scaled_bits(counts, layout, 1.0)
}

/// Same, when the counts are of a sample of the pixels, `scale` times fewer.
pub(super) fn scaled_bits(counts: &[u32], layout: Layout, scale: f32) -> f32 {
    layout
        .alphabets()
        .into_iter()
        .map(|r| scale * coded_bits(&counts[r.clone()]) + header_bits(&counts[r]))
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

/// Tiles split in groups.
pub(super) struct Clustering {
    pub groups: Groups,
    /// Counts of the symbols of each group.
    pub counts: Vec<Vec<u32>>,
    /// Estimated bits of the image without the extra bits of copies.
    pub bits: f32,
}

/// Puts all the tiles in one group.
pub(super) fn single_group(
    px: &[u32],
    width: usize,
    tokens: &[Token],
    layout: Layout,
) -> Clustering {
    let counts = histogram(px, tokens, layout);
    Clustering {
        groups: Groups::single(layout, width, px.len() / width, &counts),
        bits: total_bits(&counts, layout),
        counts: vec![counts],
    }
}

/// Keeps the groups of tiles, for tokens with another colour cache.
pub(super) fn regroup(
    px: &[u32],
    width: usize,
    tokens: &[Token],
    layout: Layout,
    groups: Groups,
) -> Clustering {
    if groups.count() == 1 {
        return single_group(px, width, tokens, layout);
    }
    let mut counts = vec![vec![0; layout.symbols()]; groups.count()];
    let mut place = Place::default();
    for &token in tokens {
        let counts = &mut counts[groups.at(place.x, place.y)];
        layout.symbols_of(token, px[place.index], |s| counts[s] += 1);
        place.advance(token.pixels(), width);
    }
    finish(groups.map, counts, layout)
}

/// Splits the tiles in groups, from those of an earlier parse when given.
#[expect(clippy::too_many_arguments, reason = "all are needed")]
pub(super) fn cluster(
    px: &[u32],
    width: usize,
    tokens: &[Token],
    layout: Layout,
    bits: u32,
    effort: Effort,
    from: Option<&Groups>,
    workers: usize,
) -> Clustering {
    let histograms = tile_histograms(px, width, tokens, layout, bits, workers);
    let height = px.len() / width;
    let mut map = TileMap::new(width, height, bits, 0u16);
    let one = single_group(px, width, tokens, layout);

    let mut start = 1;
    if let Some(groups) = from {
        start = groups.count();
        map.tiles.copy_from_slice(&groups.map.tiles);
    } else {
        // Tiles of similar cost per symbol under the code of the whole image.
        let costs = one.groups.costs(0);
        let mut order: Vec<(u32, u32)> = (0..map.tiles.len())
            .map(|t| (t, histograms.of(t)))
            .filter(|(_, h)| !h.is_empty())
            .map(|(t, h)| {
                let count: u32 = h.iter().map(|s| s.get().1).sum();
                ((tile_cost(h, costs) / u64::from(count)) as u32, t as u32)
            })
            .collect();
        order.sort_unstable();
        start = effort.start.min(order.len().div_ceil(2)).max(start);
        for (i, &(_, t)) in order.iter().enumerate() {
            map.tiles[t as usize] = (i * start / order.len()) as u16;
        }
    }
    let mut counts = collect(&histograms, &map.tiles, start, layout);
    for _ in 0..effort.rounds {
        reassign(&histograms, &mut map, &mut counts, layout, workers);
    }
    merge(&mut map, &mut counts, layout, workers);
    for _ in 0..effort.rounds.min(2) {
        reassign(&histograms, &mut map, &mut counts, layout, workers);
    }
    let split = finish(map, counts, layout);
    if split.bits < one.bits { split } else { one }
}

fn finish(map: TileMap<u16>, counts: Vec<Vec<u32>>, layout: Layout) -> Clustering {
    let mut costs = vec![0; layout.symbols() * counts.len()];
    for (c, out) in counts.iter().zip(costs.chunks_exact_mut(layout.symbols())) {
        group_costs(c, layout, out);
    }
    let mut members = vec![0; counts.len()];
    for &g in &map.tiles {
        members[usize::from(g)] += 1;
    }
    let bits = coded_bits(&members)
        + header_bits(&members)
        + counts.iter().map(|c| total_bits(c, layout)).sum::<f32>();
    Clustering {
        groups: Groups { layout, map, costs },
        counts,
        bits,
    }
}

fn tile_cost(histogram: &[Count], costs: &[u16]) -> u64 {
    let cost = |(s, n): (usize, u32)| u64::from(n) * u64::from(costs[s]);
    histogram.iter().map(|c| cost(c.get())).sum()
}

fn collect(histograms: &Histograms, groups: &[u16], count: usize, layout: Layout) -> Vec<Vec<u32>> {
    let mut counts = vec![vec![0; layout.symbols()]; count];
    for (t, &g) in groups.iter().enumerate() {
        let counts = &mut counts[usize::from(g)];
        for (s, n) in histograms.of(t).iter().map(|c| c.get()) {
            counts[s] += n;
        }
    }
    counts
}

/// Moves each tile to the group that codes it best, and drops the groups left empty.
fn reassign(
    histograms: &Histograms,
    map: &mut TileMap<u16>,
    counts: &mut Vec<Vec<u32>>,
    layout: Layout,
    workers: usize,
) {
    if counts.len() < 2 {
        return;
    }
    let count = counts.len();
    // Costs of a symbol in all the groups side by side.
    let mut costs = vec![0; layout.symbols() * count];
    let mut one = vec![0; layout.symbols()];
    for (g, c) in counts.iter().enumerate() {
        group_costs(c, layout, &mut one);
        for (&cost, all) in one.iter().zip(costs.chunks_exact_mut(count)) {
            all[g] = cost;
        }
    }
    let mut members = vec![0u32; counts.len()];
    for &g in &map.tiles {
        members[usize::from(g)] += 1;
    }
    let whole = log2(map.tiles.len() as f32);
    // Naming a group takes bits in the image of groups.
    let naming: Vec<u32> = members
        .iter()
        .map(|&n| ((whole - log2(n.max(1) as f32)) * 256.0) as u32)
        .collect();
    let cols = map.cols;
    let old = &map.tiles;
    let rows = threads::map(old.len() / cols, workers, |ty| {
        let mut sums = vec![0u32; count];
        let mut last = 0;
        (ty * cols..(ty + 1) * cols)
            .map(|t| {
                sums.copy_from_slice(&naming);
                for (s, n) in histograms.of(t).iter().map(|c| c.get()) {
                    let all = &costs[s * count..][..count];
                    for (sum, &cost) in sums.iter_mut().zip(all) {
                        *sum += n * u32::from(cost);
                    }
                }
                // Repeating the name of the tile before takes less.
                sums[last] -= naming[last] / 4 * 3;
                let best = sums.iter().enumerate().min_by_key(|s| s.1);
                let best = best.map_or(0, |(g, _)| g);
                last = best;
                best as u16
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
    // Fewer groups also make the image of groups smaller.
    let mut members = vec![0u32; n];
    for &g in &map.tiles {
        members[usize::from(g)] += 1;
    }
    let naming = |a: u32, b: u32| n_log_n(a + b) - n_log_n(a) - n_log_n(b);
    // Gain of merging g with each later group.
    let mut gains: Vec<Vec<f32>> = threads::map(n, workers, |g| {
        let mut scratch = vec![0; layout.symbols()];
        (g + 1..n)
            .map(|o| {
                naming(members[g], members[o]) + bits[g] + bits[o]
                    - merged_bits(&counts[g], &counts[o], layout, &mut scratch)
            })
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
        members[a] += members[b];
        bits[a] = total_bits(&counts[a], layout);
        let alive: Vec<usize> = (0..n).filter(|&g| target[g] == g && g != a).collect();
        let fresh = threads::map(alive.len(), workers.min(alive.len() / 16 + 1), |i| {
            let mut scratch = vec![0; layout.symbols()];
            let o = alive[i];
            naming(members[a], members[o]) + bits[a] + bits[o]
                - merged_bits(&counts[a], &counts[o], layout, &mut scratch)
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
