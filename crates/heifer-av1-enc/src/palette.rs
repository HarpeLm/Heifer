//! Palette blocks (AV1 §5.11.46 to §5.11.50): blocks drawn with 2 to 8 colors of their own and one
//! index per sample, for the flat areas and the text of screenshots.

use std::cmp::Ordering;

use heifer_av1_dec::cdf_tables::Cdfs;
use heifer_av1_dec::predict::{Plane, Sample};

use crate::symbol::SymbolEncoder;
use crate::tile::sym_bits;

/// `PALETTE_COLORS`.
const MAX_COLORS: usize = 8;
/// Blocks with more colors than this are pictures, not drawings.
const MAX_DISTINCT: usize = 64;

/// The colors of a block and the index of each of its samples.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Palette {
    /// Number of colors, 2 to 8.
    pub(crate) n: usize,
    /// Increasing Y values, or U values with the V value of each color.
    pub(crate) colors: [[u16; MAX_COLORS]; 2],
    chroma: bool,
    /// `w * h` indices, row by row.
    map: Vec<u8>,
    w: usize,
    h: usize,
    /// The coded part of the block, inside the picture.
    coded: (usize, usize),
}

/// The CDFs of the indices of a palette of `$n` colors, as `$c`.
macro_rules! index_cdfs {
    ($c:ident, [$($r:tt)*] $cdf:ident, $chroma:expr, $n:expr, $e:expr) => {
        match ($chroma, $n) {
            (false, 2) => { let $c = $($r)* $cdf.palette_size_2_y_color; $e }
            (false, 3) => { let $c = $($r)* $cdf.palette_size_3_y_color; $e }
            (false, 4) => { let $c = $($r)* $cdf.palette_size_4_y_color; $e }
            (false, 5) => { let $c = $($r)* $cdf.palette_size_5_y_color; $e }
            (false, 6) => { let $c = $($r)* $cdf.palette_size_6_y_color; $e }
            (false, 7) => { let $c = $($r)* $cdf.palette_size_7_y_color; $e }
            (false, _) => { let $c = $($r)* $cdf.palette_size_8_y_color; $e }
            (true, 2) => { let $c = $($r)* $cdf.palette_size_2_uv_color; $e }
            (true, 3) => { let $c = $($r)* $cdf.palette_size_3_uv_color; $e }
            (true, 4) => { let $c = $($r)* $cdf.palette_size_4_uv_color; $e }
            (true, 5) => { let $c = $($r)* $cdf.palette_size_5_uv_color; $e }
            (true, 6) => { let $c = $($r)* $cdf.palette_size_6_uv_color; $e }
            (true, 7) => { let $c = $($r)* $cdf.palette_size_7_uv_color; $e }
            (true, _) => { let $c = $($r)* $cdf.palette_size_8_uv_color; $e }
        }
    };
}

/// `get_palette_color_context()`: the context of an index, and its rank when the neighbours come
/// first.
fn context(index: u8, left: u8, top: u8, corner: u8) -> (usize, usize) {
    let (ctx, first, len) = if left == top {
        if corner == top {
            (4, [top; 3], 1)
        } else {
            (3, [top, corner, corner], 2)
        }
    } else if corner == top {
        (2, [top, left, left], 2)
    } else if corner == left {
        (2, [left, top, top], 2)
    } else {
        (1, [left.min(top), left.max(top), corner], 3)
    };
    let first = &first[..len];
    let rank = first
        .iter()
        .position(|&i| i == index)
        .unwrap_or_else(|| len + usize::from(index) - first.iter().filter(|&&i| i < index).count());
    (ctx, rank)
}

impl Palette {
    /// Calls `f` with the context and the symbol of each index after the first, in coding order.
    fn for_each_index(&self, mut f: impl FnMut(usize, usize)) {
        let (w, h) = self.coded;
        for i in 1..w + h - 1 {
            for x in (i.saturating_sub(h - 1)..=i.min(w - 1)).rev() {
                let at = (i - x) * self.w + x;
                let index = self.map[at];
                let (ctx, rank) = if x == i {
                    let left = self.map[at - 1];
                    (0, context(index, left, left, left).1)
                } else if x == 0 {
                    let top = self.map[at - self.w];
                    (0, context(index, top, top, top).1)
                } else {
                    let (left, top) = (self.map[at - 1], self.map[at - self.w]);
                    context(index, left, top, self.map[at - self.w - 1])
                };
                f(ctx, rank);
            }
        }
    }

    /// How many times [`for_each_index`](Self::for_each_index) gives each context and symbol.
    fn index_counts(&self) -> [[u32; MAX_COLORS]; 5] {
        let mut counts = [[0; MAX_COLORS]; 5];
        let (w, h) = self.coded;
        // The context, times 8, plus the symbol of each index of a row.
        let mut keys = [0u8; 64];
        for y in 0..h {
            let row = &self.map[y * self.w..][..w];
            let above = &self.map[y.saturating_sub(1) * self.w..][..w];
            let alone = |index: u8, neighbour: u8| match index.cmp(&neighbour) {
                Ordering::Less => index + 1,
                Ordering::Equal => 0,
                Ordering::Greater => index,
            };
            if y == 0 {
                for (key, i) in keys.iter_mut().zip(row.windows(2)) {
                    *key = alone(i[1], i[0]);
                }
            } else {
                counts[0][usize::from(alone(row[0], above[0]))] += 1;
                let neighbours = row.iter().zip(&above[1..]).zip(above);
                let keys = keys.iter_mut().zip(&row[1..]).zip(neighbours);
                for ((key, &index), ((&left, &top), &corner)) in keys {
                    *key = Self::key(index, left, top, corner);
                }
            }
            for &key in &keys[..w - 1] {
                counts[usize::from(key / 8) % 5][usize::from(key % 8)] += 1;
            }
        }
        counts
    }

    /// The context, times 8, plus the symbol of an index with three neighbours: [`context`] without
    /// branches, for the compiler to make vectors of the loop.
    fn key(index: u8, left: u8, top: u8, corner: u8) -> u8 {
        let pick = |test: bool, yes: u8, no: u8| no ^ ((yes ^ no) & u8::from(test).wrapping_neg());
        let [sides, tops, lefts] = [left == top, corner == top, corner == left].map(u8::from);
        // The symbol of an index equal to each neighbour: how many go before it.
        let at_top = (1 - sides) & (1 - tops) & (lefts | u8::from(top > left));
        let at_left = tops | ((1 - lefts) & u8::from(left > top));
        let at_corner = 2 - sides;
        // Of another index: the neighbours after it move it.
        let other = index
            + u8::from(top > index)
            + (u8::from(left > index) & (1 - sides))
            + (u8::from(corner > index) & (1 - tops) & (1 - lefts));
        let rank = pick(index == corner, at_corner, other);
        let rank = pick(index == left, at_left, rank);
        let rank = pick(index == top, at_top, rank);
        let ctx = pick(left == top, 3 + tops, 1 + (tops | lefts));
        ctx * 8 + rank
    }

    /// Calls `lit` with the length and the value of each literal of the colors.
    fn for_each_color_literal(&self, cache: &[u16], bd: u32, mut lit: impl FnMut(u32, u32)) {
        let colors = &self.colors[0][..self.n];
        let mut rest = colors.to_vec();
        for color in cache {
            if rest.is_empty() {
                break;
            }
            let at = rest.iter().position(|c| c == color);
            lit(1, u32::from(at.is_some()));
            if let Some(at) = at {
                rest.remove(at);
            }
        }
        if let Some(&first) = rest.first() {
            lit(bd, u32::from(first));
        }
        // Two Y values always differ.
        let offset = u32::from(!self.chroma);
        let bit_len = |v: u32| 32 - v.leading_zeros();
        if let Some(delta) = rest.windows(2).map(|c| u32::from(c[1] - c[0])).max() {
            let mut bits = bit_len(delta - offset).max(bd - 3);
            lit(2, bits + 3 - bd);
            for c in rest.windows(2) {
                lit(bits, u32::from(c[1] - c[0]) - offset);
                let range = (1 << bd) - u32::from(c[1]) - offset;
                bits = bits.min(bit_len(range.saturating_sub(1)));
            }
        }
        if !self.chroma {
            return;
        }
        let v = &self.colors[1][..self.n];
        let half = 1i32 << (bd - 1);
        let deltas = v.windows(2).map(|c| {
            // Modulo `1 << bd`, the closest to zero.
            (i32::from(c[1]) - i32::from(c[0]) + half).rem_euclid(2 * half) - half
        });
        let largest = deltas.clone().map(i32::unsigned_abs).max().unwrap_or(0);
        let bits = bit_len(largest).max(bd - 4);
        let signs = deltas.clone().filter(|&d| d != 0).count() as u32;
        let steps = self.n as u32 - 1;
        if bits < bd && 2 + steps * bits + signs < steps * bd {
            lit(1, 1);
            lit(2, bits + 4 - bd);
            lit(bd, u32::from(v[0]));
            for d in deltas {
                lit(bits, d.unsigned_abs());
                if d != 0 {
                    lit(1, u32::from(d < 0));
                }
            }
        } else {
            lit(1, 0);
            for &v in v {
                lit(bd, u32::from(v));
            }
        }
    }

    /// Writes the number of colors and the colors.
    pub(crate) fn write_colors(
        &self,
        enc: &mut SymbolEncoder,
        cdf: &mut Cdfs,
        size_ctx: usize,
        cache: &[u16],
        bd: u32,
    ) {
        let sizes = if self.chroma {
            &mut cdf.palette_uv_size[size_ctx]
        } else {
            &mut cdf.palette_y_size[size_ctx]
        };
        enc.symbol(sizes, self.n - 2);
        self.for_each_color_literal(cache, bd, |n, v| enc.literal(n, v));
    }

    /// `palette_tokens()` of one map.
    pub(crate) fn write_indices(&self, enc: &mut SymbolEncoder, cdf: &mut Cdfs) {
        enc.ns(self.n as u32, u32::from(self.map[0]));
        index_cdfs!(c, [&mut] cdf, self.chroma, self.n, {
            self.for_each_index(|ctx, rank| enc.symbol(&mut c[ctx], rank));
        });
    }

    /// The cost of the colors and the indices, in bits.
    pub(crate) fn bits(&self, cdf: &Cdfs, size_ctx: usize, cache: &[u16], bd: u32) -> f64 {
        let sizes = if self.chroma {
            &cdf.palette_uv_size[size_ctx]
        } else {
            &cdf.palette_y_size[size_ctx]
        };
        let mut literals = self.n.ilog2();
        self.for_each_color_literal(cache, bd, |n, _| literals += n);
        let counts = self.index_counts();
        let indices: f64 = index_cdfs!(c, [&] cdf, self.chroma, self.n, {
            (0..5 * self.n)
                .map(|i| (i / self.n, i % self.n))
                .filter(|&(ctx, rank)| counts[ctx][rank] > 0)
                .map(|(ctx, rank)| f64::from(counts[ctx][rank]) * sym_bits(&c[ctx], rank))
                .sum()
        });
        sym_bits(sizes, self.n - 2) + f64::from(literals) + indices
    }

    /// The palette prediction process, for the `w` by `h` samples at `(x, y)` of the block, which
    /// starts at `(x0, y0)` of `out`. `second` for the V plane.
    pub(crate) fn predict<S: Sample>(
        &self,
        out: &mut Plane<S>,
        second: bool,
        (x0, y0): (usize, usize),
        (x, y): (usize, usize),
        (w, h): (usize, usize),
    ) {
        let colors = self.colors[usize::from(second)].map(S::from_u16);
        for row in y..y + h {
            let to = out.idx(x0 + x, y0 + row);
            let from = &self.map[row * self.w + x..][..w];
            for (o, &i) in out.data[to..][..w].iter_mut().zip(from) {
                *o = colors[usize::from(i)];
            }
        }
    }
}

/// `PaletteSizes` and `PaletteColors` of the blocks above and on the left, for Y and U, by column
/// and row of the tile. Empty when the frame has no palette.
#[derive(Default)]
pub(crate) struct Neighbours {
    pub(crate) above: [Vec<(u8, [u16; MAX_COLORS])>; 2],
    pub(crate) left: [Vec<(u8, [u16; MAX_COLORS])>; 2],
}

impl Neighbours {
    pub(crate) fn new(cols: usize, rows: usize) -> Self {
        Self {
            above: std::array::from_fn(|_| vec![(0, [0; MAX_COLORS]); cols]),
            left: std::array::from_fn(|_| vec![(0, [0; MAX_COLORS]); rows]),
        }
    }

    /// The context of `has_palette_y`.
    pub(crate) fn ctx(&self, row: usize, col: usize, avail_u: bool, avail_l: bool) -> usize {
        usize::from(avail_u && self.above[0][col].0 > 0)
            + usize::from(avail_l && self.left[0][row].0 > 0)
    }

    /// `get_palette_cache()`: the colors above and on the left, increasing, without duplicates.
    pub(crate) fn cache(
        &self,
        plane: usize,
        row: usize,
        col: usize,
        avail_u: bool,
        avail_l: bool,
    ) -> Vec<u16> {
        let mut cache = Vec::with_capacity(2 * MAX_COLORS);
        // Not from the superblock above.
        if avail_u && row % 16 != 0 {
            let (n, colors) = &self.above[plane][col];
            cache.extend_from_slice(&colors[..usize::from(*n)]);
        }
        if avail_l {
            let (n, colors) = &self.left[plane][row];
            cache.extend_from_slice(&colors[..usize::from(*n)]);
        }
        cache.sort_unstable();
        cache.dedup();
        cache
    }

    /// Records the palettes of a block, or that it has none.
    pub(crate) fn fill(
        &mut self,
        (row, col): (usize, usize),
        (bw4, bh4): (usize, usize),
        palettes: [Option<&Palette>; 2],
    ) {
        for (plane, palette) in palettes.into_iter().enumerate() {
            let entry = palette.map_or((0, [0; MAX_COLORS]), |p| (p.n as u8, p.colors[0]));
            self.above[plane][col..col + bw4].fill(entry);
            self.left[plane][row..row + bh4].fill(entry);
        }
    }
}

/// The smallest squared error of groups of colors and their means, for each number of groups
/// from 2 to 8. Exact for Y; for U and V, exact along the plane that varies most. On 40 pictures of
/// graphics, starting from them gave files 2.7% smaller than starting from the most common colors.
struct Groups {
    /// The sums of the samples of the points before each one, once sorted: their number, their
    /// values in each plane and the squares of these.
    sums: Vec<[f64; 4]>,
    /// The error of the points before each one, in as many groups as there are `starts`.
    errors: Vec<f64>,
    /// Where the last group of the points before each one starts, for each number of groups.
    starts: Vec<Vec<usize>>,
}

impl Groups {
    fn new(points: &[([u16; 2], u32)], chroma: bool) -> Self {
        let spread = |plane: usize| {
            let values = || points.iter().map(|p| p.0[plane]);
            values().max().zip(values().min()).map(|(a, b)| a - b)
        };
        let plane = usize::from(chroma && spread(1) > spread(0));
        let mut points = points.to_vec();
        points.sort_unstable_by_key(|p| (p.0[plane], p.0[1 - plane]));
        let mut sums = vec![[0.0; 4]];
        sums.extend(points.iter().scan([0.0; 4], |sums, &(color, count)| {
            let ([a, b], n) = (color.map(f64::from), f64::from(count));
            for (sum, v) in sums.iter_mut().zip([1.0, a, b, a * a + b * b]) {
                *sum += n * v;
            }
            Some(*sums)
        }));
        let mut errors = vec![0.0];
        errors.extend(sums[1..].iter().map(|to| Self::error(&sums[0], to)));
        Self {
            starts: vec![vec![0; sums.len()]],
            sums,
            errors,
        }
    }

    /// The squared error of a group, from the sums before it and those with it.
    fn error(from: &[f64; 4], to: &[f64; 4]) -> f64 {
        let [n, a, b, squares] = std::array::from_fn(|i| to[i] - from[i]);
        squares - (a * a + b * b) / n
    }
}

impl Iterator for Groups {
    type Item = (f64, Vec<[u16; 2]>);

    fn next(&mut self) -> Option<Self::Item> {
        let (points, groups) = (self.errors.len() - 1, self.starts.len() + 1);
        if groups > points.min(MAX_COLORS) {
            return None;
        }
        let mut errors = vec![0.0; points + 1];
        let mut starts = vec![groups - 1; points + 1];
        for end in (groups..=points).rev() {
            // With one more group, or one more point, the last group never starts earlier.
            let first = self.starts[groups - 2][end].max(groups - 1);
            let last = starts
                .get(end + 1)
                .map_or(end - 1, |&start| start.min(end - 1));
            let mut least = f64::INFINITY;
            for i in first..=last {
                let error = self.errors[i] + Self::error(&self.sums[i], &self.sums[end]);
                if error < least {
                    least = error;
                    starts[end] = i;
                }
            }
            errors[end] = least;
        }
        self.errors = errors;
        self.starts.push(starts);
        let mut end = points;
        let mean = |starts: &Vec<usize>| {
            let to = self.sums[end];
            end = starts[end];
            let from = self.sums[end];
            [1, 2].map(|i| ((to[i] - from[i]) / (to[0] - from[0])).round() as u16)
        };
        let centers = self.starts.iter().rev().map(mean).collect();
        Some((self.errors[points], centers))
    }
}

/// The distinct colors of a block.
pub(crate) struct Colors {
    /// Each color and its number of samples, in order of appearance.
    points: Vec<([u16; 2], u32)>,
    /// The point of each coded sample.
    samples: Vec<u8>,
    chroma: bool,
    size: (usize, usize),
    coded: (usize, usize),
}

impl Colors {
    /// The colors of the `size` block at `(x, y)` of `planes` (Y, or U and V), whose `coded` part
    /// is in the picture. `None` with one color or too many.
    pub(crate) fn new<S: Sample>(
        planes: &[Plane<S>],
        (x, y): (usize, usize),
        size: (usize, usize),
        coded: (usize, usize),
    ) -> Option<Self> {
        let chroma = planes.len() == 2;
        let mut points: Vec<([u16; 2], u32)> = Vec::with_capacity(MAX_DISTINCT);
        let mut samples = Vec::with_capacity(coded.0 * coded.1);
        // Where to find a color first: the last point of each hash.
        let mut slots = [0u8; 256];
        for row in y..y + coded.1 {
            let first = &planes[0].data[planes[0].idx(x, row)..][..coded.0];
            let second = planes.last()?;
            let second = &second.data[second.idx(x, row)..][..coded.0];
            for (a, b) in first.iter().zip(second) {
                let color = [a.to_u16(), if chroma { b.to_u16() } else { 0 }];
                let slot = &mut slots[usize::from(color[0] ^ color[1].rotate_left(3)) % 256];
                match points.get_mut(usize::from(*slot)) {
                    Some(point) if point.0 == color => point.1 += 1,
                    _ => {
                        let known = points.iter().position(|p| p.0 == color);
                        let i = known.unwrap_or(points.len());
                        if i == MAX_DISTINCT {
                            return None;
                        }
                        if known.is_none() {
                            points.push((color, 0));
                        }
                        points[i].1 += 1;
                        *slot = i as u8;
                    }
                }
                samples.push(*slot);
            }
        }
        (points.len() > 1).then_some(Self {
            points,
            samples,
            chroma,
            size,
            coded,
        })
    }

    /// The best palette by `lambda * bits` plus the squared error, with its bits and its cost.
    /// `None` when 8 colors cover less than half of the block. The colors of `cache` cost fewer
    /// bits.
    pub(crate) fn best_palette(
        &self,
        lambda: f64,
        cache: &[u16],
        bits: impl Fn(&Palette) -> f64,
    ) -> Option<(Palette, f64, f64)> {
        let mut counts: Vec<u32> = self.points.iter().map(|p| p.1).collect();
        counts.sort_unstable();
        let main: u32 = counts.iter().rev().take(MAX_COLORS).sum();
        if (main as usize) < self.samples.len() / 2 {
            return None;
        }
        let mut best: Option<(Palette, f64, f64)> = None;
        // More colors until the cost rises.
        let mut groups = Groups::new(&self.points, self.chroma).peekable();
        while let Some((error, centers)) = groups.next() {
            // About the most bits that one more color adds: no need to try this number of colors
            // when the next one removes more error than that.
            let grown = 1.0 + 1.0 / centers.len() as f64;
            let more = 10.0 + self.samples.len() as f64 * grown.log2();
            if matches!(groups.peek(), Some((next, _)) if error - next > lambda * more) {
                continue;
            }
            let mut centers = if self.chroma {
                self.settle(centers)
            } else {
                centers
            };
            self.reuse(&mut centers, cache, 10.0 * lambda);
            let best_cost = best.as_ref().map_or(f64::INFINITY, |b| b.2);
            let Some((centers, index, sse)) = self.assign(centers) else {
                break;
            };
            if sse as f64 >= best_cost {
                break;
            }
            let palette = self.palette(&centers, &index);
            let bits = bits(&palette);
            let cost = sse as f64 + lambda * bits;
            if cost >= best_cost {
                break;
            }
            best = Some((palette, bits, cost));
        }
        best
    }

    fn nearest(color: [u16; 2], centers: &[[u16; 2]]) -> (usize, u32) {
        let distance = |c: &[u16; 2]| {
            let d = [0, 1].map(|i| u32::from(color[i].abs_diff(c[i])));
            d[0] * d[0] + d[1] * d[1]
        };
        let nearest = centers.iter().map(distance).enumerate();
        nearest.min_by_key(|&(_, d)| d).unwrap_or((0, 0))
    }

    /// Moves `centers` to the mean of the samples closest to them (k-means).
    fn settle(&self, mut centers: Vec<[u16; 2]>) -> Vec<[u16; 2]> {
        for _ in 0..8 {
            let mut sums = [[0u64; 3]; MAX_COLORS];
            for &(color, count) in &self.points {
                let sum = &mut sums[Self::nearest(color, &centers).0];
                sum[0] += u64::from(color[0]) * u64::from(count);
                sum[1] += u64::from(color[1]) * u64::from(count);
                sum[2] += u64::from(count);
            }
            let mut moved = false;
            for (center, [a, b, n]) in centers.iter_mut().zip(sums) {
                let mean = |sum: u64| (sum + n / 2).checked_div(n);
                if let (Some(a), Some(b)) = (mean(a), mean(b)) {
                    let mean = [a as u16, b as u16];
                    moved |= mean != *center;
                    *center = mean;
                }
            }
            if !moved {
                break;
            }
        }
        centers
    }

    /// Replaces the centers by the closest colors of `cache` that add a squared error under `limit`.
    fn reuse(&self, centers: &mut [[u16; 2]], cache: &[u16], limit: f64) {
        if cache.is_empty() {
            return;
        }
        let mut counts = [0; MAX_COLORS];
        for &(color, count) in &self.points {
            counts[Self::nearest(color, centers).0] += count;
        }
        for (center, count) in centers.iter_mut().zip(counts) {
            let distance = |color: &&u16| color.abs_diff(center[0]);
            if let Some(&closest) = cache.iter().min_by_key(distance) {
                let distance = f64::from(distance(&&closest));
                if f64::from(count) * distance * distance < limit {
                    center[0] = closest;
                }
            }
        }
    }

    /// Sorts `centers`, then gives the closest to each point and the squared error. `None` when
    /// fewer than 2 differ.
    fn assign(
        &self,
        mut centers: Vec<[u16; 2]>,
    ) -> Option<(Vec<[u16; 2]>, [u8; MAX_DISTINCT], u64)> {
        centers.sort_unstable();
        centers.dedup();
        if centers.len() < 2 {
            return None;
        }
        let mut index = [0u8; MAX_DISTINCT];
        let mut sse = 0;
        for (index, &(color, count)) in index.iter_mut().zip(&self.points) {
            let (i, d) = Self::nearest(color, &centers);
            *index = i as u8;
            sse += u64::from(d) * u64::from(count);
        }
        Some((centers, index, sse))
    }

    /// The palette of `centers`, where `index` gives the color of each point.
    fn palette(&self, centers: &[[u16; 2]], index: &[u8; MAX_DISTINCT]) -> Palette {
        let mut colors = [[0; MAX_COLORS]; 2];
        for (i, c) in centers.iter().enumerate() {
            (colors[0][i], colors[1][i]) = (c[0], c[1]);
        }
        let (w, h) = self.size;
        let mut map = Vec::with_capacity(w * h);
        for row in self.samples.chunks_exact(self.coded.0) {
            map.extend(row.iter().map(|&s| index[usize::from(s)]));
            // Outside the picture, the last column and row repeat.
            let last = map[map.len() - 1];
            map.resize(map.len().next_multiple_of(w), last);
        }
        let last_row = (self.coded.1 - 1) * w;
        for _ in self.coded.1..h {
            map.extend_from_within(last_row..last_row + w);
        }
        Palette {
            n: centers.len(),
            colors,
            chroma: self.chroma,
            map,
            w,
            h,
            coded: self.coded,
        }
    }
}

/// Whether `luma` has the sharp drawing of a screenshot, an icon or a diagram: some of its 16 by 16
/// blocks have 2 to 8 colors that are not all close.
pub(crate) fn is_screen_content<S: Sample>(
    luma: &Plane<S>,
    (w, h): (usize, usize),
    bit_depth: u32,
) -> bool {
    let (cols, rows) = (w / 16, h / 16);
    // Whether a block has few colors, far enough apart. Most blocks of photos have too many of
    // them after one row.
    let drawn = |i: &usize| {
        let (x, y) = (i % cols * 16, i / cols * 16);
        let (mut colors, mut n) = ([0; MAX_COLORS], 0);
        for y in y..y + 16 {
            for sample in &luma.data[luma.idx(x, y)..][..16] {
                let sample = sample.to_i32();
                if !colors[..n].contains(&sample) {
                    if n == MAX_COLORS {
                        return false;
                    }
                    colors[n] = sample;
                    n += 1;
                }
            }
        }
        let colors = colors[..n].iter();
        let range = colors.clone().max().zip(colors.min());
        range.is_some_and(|(max, min)| max - min >= 16 << (bit_depth - 8))
    };
    // 0 to 0.1 % of the blocks of photos, over 0.25 % of those of pictures that palettes shrink.
    let blocks = cols * rows;
    (0..blocks).filter(drawn).nth(blocks / 400).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One block in 400 is not enough, two are; a block has up to 8 colors, far enough apart.
    #[test]
    fn screen_content_has_blocks_of_few_colors() {
        let picture = |blocks: usize, colors: usize, step: usize| Plane {
            data: (0..320 * 320)
                .map(|i| {
                    let (x, y) = (i % 320, i / 320);
                    let drawn = y < 16 && x < 16 * blocks;
                    (if drawn { x % colors * step } else { i % 251 }) as u16
                })
                .collect(),
            stride: 320,
            x0: 0,
            y0: 0,
        };
        for (blocks, colors, step, bit_depth, expected) in [
            (1, 8, 20, 8, false),
            (2, 8, 20, 8, true),
            (2, 9, 20, 8, false),
            (2, 2, 16, 8, true),
            (2, 2, 15, 8, false),
            (2, 2, 63, 10, false),
            (2, 2, 64, 10, true),
        ] {
            assert_eq!(
                is_screen_content(&picture(blocks, colors, step), (320, 320), bit_depth),
                expected,
                "{blocks} blocks of {colors} colors {step} apart, {bit_depth} bits"
            );
        }
    }

    /// Colors that differ only in V, or only in U, are different, even with the same hash.
    #[test]
    fn colors_differ_in_either_plane() {
        let plane = |f: fn(usize) -> u16| Plane {
            data: (0..64).map(f).collect(),
            stride: 8,
            x0: 0,
            y0: 0,
        };
        let planes = [
            plane(|i| if i % 4 == 3 { 264 } else { 8 }),
            plane(|i| if i % 4 == 1 { 9 } else { 5 }),
        ];
        let colors = Colors::new(&planes, (0, 0), (8, 8), (8, 8)).unwrap();
        assert_eq!(colors.points, [([8, 5], 32), ([8, 9], 16), ([264, 5], 16)]);
        assert_eq!(colors.samples[..4], [0, 1, 0, 2]);
    }

    /// The bounds of the search lose nothing: every start of every group gives no smaller error.
    #[test]
    fn groups_have_the_smallest_error() {
        let mut seed = 7u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        for n in [2, 3, 5, 9, 20, 64] {
            let mut value = 0;
            let points: Vec<_> = (0..n)
                .map(|_| {
                    value += 1 + random(9) as u16;
                    ([value, 0], 1 + random(200))
                })
                .collect();
            let error = |group: &[([u16; 2], u32)]| {
                let sum = |f: fn(f64) -> f64| -> f64 {
                    let terms = group.iter().map(|p| f(f64::from(p.0[0])) * f64::from(p.1));
                    terms.sum()
                };
                sum(|v| v * v) - sum(|v| v).powi(2) / sum(|_| 1.0)
            };
            let mut least: Vec<f64> = (1..=n).map(|end| error(&points[..end])).collect();
            let mut found = Groups::new(&points, false);
            for groups in 2..=n.min(MAX_COLORS) {
                least = (0..n)
                    .map(|end| {
                        let starts = groups - 1..=end;
                        let errors = starts.map(|i| least[i - 1] + error(&points[i..=end]));
                        errors.fold(f64::INFINITY, f64::min)
                    })
                    .collect();
                let (error, centers) = found.next().unwrap();
                assert_eq!(centers.len(), groups);
                assert!(
                    (error - least[n - 1]).abs() < 1e-3,
                    "{groups} groups of {n}"
                );
            }
            assert!(found.next().is_none());
        }
    }

    /// The counts, made without branches, are those of the indices written.
    #[test]
    fn counts_match_the_indices_written() {
        let mut seed = 1u32;
        for n in 2..=MAX_COLORS {
            for (w, h, coded) in [(8, 8, (8, 8)), (16, 8, (12, 8)), (64, 32, (64, 28))] {
                let map = (0..w * h).map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (seed >> 16) as u8 % n as u8
                });
                let palette = Palette {
                    n,
                    colors: [[0; MAX_COLORS]; 2],
                    chroma: false,
                    map: map.collect(),
                    w,
                    h,
                    coded,
                };
                let mut counts = [[0; MAX_COLORS]; 5];
                palette.for_each_index(|ctx, rank| counts[ctx][rank] += 1);
                assert_eq!(palette.index_counts(), counts);
            }
        }
    }
}
