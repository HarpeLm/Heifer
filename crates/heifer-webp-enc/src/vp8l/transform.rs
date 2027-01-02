//! Reversible transforms: predictor, cross-colour, subtract green, colour indexing (RFC 9649 §3.5).
//!
//! Pixels are `0xAARRGGBB`.

use super::entropy::n_log_n;
use super::threads;
use std::cmp::Ordering;
use std::collections::HashMap;

/// Number of tiles of side `1 << bits` that cover `size` pixels.
pub(super) const fn tiles(size: usize, bits: u32) -> usize {
    size.div_ceil(1 << bits)
}

/// Difference of each channel modulo 256.
#[inline]
const fn sub(a: u32, b: u32) -> u32 {
    let ag = (a | 0x00ff_00ff).wrapping_sub(b & 0xff00_ff00);
    let rb = (a | 0xff00_ff00).wrapping_sub(b & 0x00ff_00ff);
    (ag & 0xff00_ff00) | (rb & 0x00ff_00ff)
}

/// Average of each channel, rounded down.
#[inline]
const fn average(a: u32, b: u32) -> u32 {
    (a & b) + (((a ^ b) & 0xfefe_fefe) >> 1)
}

#[inline]
fn per_channel(a: u32, b: u32, c: u32, f: impl Fn(i32, i32, i32) -> i32) -> u32 {
    let mut out = 0;
    for shift in [0, 8, 16, 24] {
        let channel = |v: u32| ((v >> shift) & 0xff) as i32;
        out |= (f(channel(a), channel(b), channel(c)).clamp(0, 255) as u32) << shift;
    }
    out
}

#[inline]
fn select(left: u32, top: u32, corner: u32) -> u32 {
    let distance = |a: u32, b: u32| -> u32 {
        [0, 8, 16, 24]
            .iter()
            .map(|s| ((a >> s) & 0xff).abs_diff((b >> s) & 0xff))
            .sum()
    };
    // The estimate is left + top - corner: its distance to the left pixel is |top - corner|.
    if distance(top, corner) < distance(left, corner) {
        left
    } else {
        top
    }
}

/// Number of predictor modes.
pub(super) const MODES: usize = 14;
/// Prediction of the first pixel, and of mode 0.
const BLACK: u32 = 0xff00_0000;

/// Residuals of the pixels `x..x + out.len()` of row `y` with one predictor mode.
fn residuals(px: &[u32], width: usize, y: usize, x: usize, mode: u8, out: &mut [u32]) {
    let start = y * width + x;
    if y == 0 {
        for (i, o) in out.iter_mut().enumerate() {
            let left = if x + i == 0 { BLACK } else { px[i + x - 1] };
            *o = sub(px[start + i], left);
        }
        return;
    }
    if x == 0 {
        out[0] = sub(px[start], px[start - width]);
        if out.len() > 1 {
            residuals(px, width, y, 1, mode, &mut out[1..]);
        }
        return;
    }
    let n = out.len();
    let cur = &px[start..start + n];
    let left = &px[start - 1..start - 1 + n];
    let top = &px[start - width..start - width + n];
    let top_left = &px[start - width - 1..start - width - 1 + n];
    // Right of the last pixel of a row comes the first pixel of the next one, as the format wants.
    let top_right = &px[start - width + 1..start - width + 1 + n];
    macro_rules! each {
        ($i:ident, $prediction:expr) => {
            for $i in 0..n {
                out[$i] = sub(cur[$i], $prediction);
            }
        };
    }
    match mode {
        0 => each!(i, BLACK),
        1 => each!(i, left[i]),
        2 => each!(i, top[i]),
        3 => each!(i, top_right[i]),
        4 => each!(i, top_left[i]),
        5 => each!(i, average(average(left[i], top_right[i]), top[i])),
        6 => each!(i, average(left[i], top_left[i])),
        7 => each!(i, average(left[i], top[i])),
        8 => each!(i, average(top_left[i], top[i])),
        9 => each!(i, average(top[i], top_right[i])),
        10 => each!(
            i,
            average(average(left[i], top_left[i]), average(top[i], top_right[i]))
        ),
        11 => each!(i, select(left[i], top[i], top_left[i])),
        12 => each!(
            i,
            per_channel(left[i], top[i], top_left[i], |l, t, c| l + t - c)
        ),
        _ => each!(i, {
            let mean = average(left[i], top[i]);
            per_channel(mean, top_left[i], 0, |m, c, _| m + (m - c) / 2)
        }),
    }
}

/// Bits, in 1/256ths, that each value of each channel is expected to take: blue, green, red, alpha.
pub(super) type ChannelCosts = [u16; 1024];

/// A model with no knowledge of the image: small differences, of either sign, cost less.
pub(super) fn default_costs() -> ChannelCosts {
    std::array::from_fn(|i| {
        let magnitude = u32::from((i as u8 as i8).unsigned_abs());
        (256.0 * (1.0 + 1.6 * super::entropy::log2((1 + magnitude) as f32))) as u16
    })
}

/// How often each value of each channel occurs.
fn channel_counts(px: &[u32]) -> [u32; 1024] {
    let mut counts = [0; 1024];
    let mut add = |p: u32, times: u32| {
        for (channel, v) in p.to_le_bytes().into_iter().enumerate() {
            counts[channel * 256 + usize::from(v)] += times;
        }
    };
    // Residuals of flat areas come in long runs.
    let (mut last, mut times) = (0, 0);
    for &p in px {
        if p != last {
            add(last, times);
            (last, times) = (p, 0);
        }
        times += 1;
    }
    add(last, times);
    counts
}

/// The model of an image: what an ideal code would take for each value.
pub(super) fn measured_costs(px: &[u32]) -> ChannelCosts {
    costs_of_counts(&channel_counts(px))
}

/// Entropy of the pixels taken one by one, in bits.
pub(super) fn entropy(px: &[u32]) -> f32 {
    let counts = channel_counts(px);
    let used: f32 = counts.iter().map(|&n| n_log_n(n)).sum();
    4.0 * n_log_n(px.len() as u32) - used
}

/// The model of values that occur this often.
pub(super) fn costs_of_counts(counts: &[u32; 1024]) -> ChannelCosts {
    let mut costs = [0; 1024];
    for (counts, costs) in counts.chunks_exact(256).zip(costs.chunks_exact_mut(256)) {
        let mut costs = costs.iter_mut();
        super::entropy::symbol_bits(counts, 5.0, |bits| {
            if let Some(cost) = costs.next() {
                *cost = (bits * 256.0) as u16;
            }
        });
    }
    costs
}

#[inline]
fn pixel_cost(costs: &ChannelCosts, p: u32) -> u32 {
    let [b, g, r, a] = p.to_le_bytes();
    u32::from(costs[usize::from(b)])
        + u32::from(costs[256 + usize::from(g)])
        + u32::from(costs[512 + usize::from(r)])
        + u32::from(costs[768 + usize::from(a)])
}

/// Chosen parameter of each tile, in raster order, and the tile size.
#[derive(Clone)]
pub(super) struct TileMap<T> {
    pub bits: u32,
    pub cols: usize,
    pub tiles: Vec<T>,
}

impl<T: Clone> TileMap<T> {
    pub(super) fn new(width: usize, height: usize, bits: u32, value: T) -> Self {
        let cols = tiles(width, bits);
        Self {
            bits,
            cols,
            tiles: vec![value; cols * tiles(height, bits)],
        }
    }
}

/// Whether the colour of a pixel does not show.
const fn is_hidden(p: u32) -> bool {
    p >> 24 == 0
}

/// Makes the fully transparent pixels alike.
pub(super) fn clear_hidden(px: &mut [u32]) {
    let hidden = px.iter_mut().filter(|p| is_hidden(**p));
    hidden.for_each(|p| *p = 0);
}

/// Gives the fully transparent pixels the colours that `modes` predict, so that their residuals are
/// zeros.
pub(super) fn hide(px: &mut [u32], width: usize, modes: &TileMap<u8>) {
    for i in 0..px.len() {
        if is_hidden(px[i]) {
            let (x, y) = (i % width, i / width);
            let mode = modes.tiles[(y >> modes.bits) * modes.cols + (x >> modes.bits)];
            let mut residual = [0];
            residuals(px, width, y, x, mode, &mut residual);
            px[i] = sub(px[i], residual[0]) & 0x00ff_ffff;
        }
    }
}

/// Whether some pixels of a row, and all those that they are predicted from, are the same.
fn is_uniform(px: &[u32], width: usize, x: usize, n: usize, y: usize) -> bool {
    if x == 0 || y == 0 {
        return false;
    }
    let colour = px[y * width + x];
    [y - 1, y].into_iter().all(|y| {
        let start = y * width + x - 1;
        let row = &px[start..(start + n + 2).min(px.len())];
        row.iter().fold(0, |other, p| other | (p ^ colour)) == 0
    })
}

/// Chooses the predictor of each tile that makes the residuals cheapest under `costs`, which gives
/// the model at a pixel position. `prices` is the cost of naming each mode, or `SKIP`. Unless
/// `exact`, the colours of fully transparent pixels cost nothing: see [`hide`].
#[allow(clippy::too_many_arguments)] // One call.
pub(super) fn choose_predictors<'a>(
    px: &[u32],
    width: usize,
    bits: u32,
    prices: &[u32; MODES],
    costs: impl Fn(usize, usize) -> &'a ChannelCosts + Sync,
    cross: Option<&TileMap<Cross>>,
    exact: bool,
    workers: usize,
) -> TileMap<u8> {
    let height = px.len() / width;
    let side = 1usize << bits;
    let mut map = TileMap::new(width, height, bits, 0u8);
    let cols = map.cols;
    let rows = threads::map(tiles(height, bits), workers, |ty| {
        let mut buffer = vec![0u32; side.min(width)];
        let mut mixed = Vec::with_capacity(side);
        let mut chosen = Vec::with_capacity(cols);
        let ys = ty * side..((ty + 1) * side).min(height);
        for tx in 0..cols {
            let x0 = tx * side;
            let n = side.min(width - x0);
            let model = costs(x0, ys.start);
            let element = cross.map(|c| c.tiles[(ys.start >> c.bits) * c.cols + (x0 >> c.bits)]);
            // The mode of the tile before is often good, and makes the others stop early.
            let first = chosen.last().copied().unwrap_or(0);
            let others = (0..MODES as u8).filter(|&m| m != first);
            let modes = std::iter::once(first).chain(others);
            let mut best = (u32::MAX, 0);
            // All but black predict the same in flat rows: all the pixels.
            mixed.clear();
            mixed.extend(ys.clone().filter(|&y| !is_uniform(px, width, x0, n, y)));
            let flat = ((ys.len() - mixed.len()) * n) as u32 * pixel_cost(model, 0);
            for mode in modes {
                let price = prices[usize::from(mode)];
                if price == SKIP {
                    continue;
                }
                let (mut cost, mut all) = (price, ys.clone());
                let mut some = mixed.iter().copied();
                if mode > 0 {
                    cost += flat;
                }
                while let Some(y) = if mode > 0 { some.next() } else { all.next() } {
                    let row = &mut buffer[..n];
                    residuals(px, width, y, x0, mode, row);
                    if !exact {
                        for (p, &source) in row.iter_mut().zip(&px[y * width + x0..]) {
                            if is_hidden(source) {
                                *p &= 0xff00_0000;
                            }
                        }
                    }
                    if let Some(element) = element {
                        for p in row.iter_mut() {
                            *p = element.apply(*p);
                        }
                    }
                    cost += row.iter().map(|&p| pixel_cost(model, p)).sum::<u32>();
                    if cost > best.0 {
                        break;
                    }
                }
                best = best.min((cost, mode));
            }
            chosen.push(best.1);
        }
        chosen
    });
    map.tiles = rows.concat();
    map
}

/// Price of a mode that is not to be tried.
pub(super) const SKIP: u32 = u32::MAX;

/// Bits, in 1/256ths, that naming each mode takes in the image of modes.
pub(super) fn mode_prices(modes: &TileMap<u8>) -> [u32; MODES] {
    let mut counts = [0; MODES];
    for &m in &modes.tiles {
        counts[usize::from(m)] += 1;
    }
    let mut prices = [0; MODES];
    let mut price = prices.iter_mut();
    super::entropy::symbol_bits(&counts, 2.0, |bits| {
        if let Some(price) = price.next() {
            *price = (bits * 256.0) as u32;
        }
    });
    prices
}

/// The image of prediction residuals.
pub(super) fn predict(px: &[u32], width: usize, modes: &TileMap<u8>, workers: usize) -> Vec<u32> {
    let mut out = vec![0; px.len()];
    let side = 1usize << modes.bits;
    threads::rows(&mut out, width, workers, |y, row| {
        let tiles = &modes.tiles[(y >> modes.bits) * modes.cols..];
        for (tx, segment) in row.chunks_mut(side).enumerate() {
            residuals(px, width, y, tx * side, tiles[tx], segment);
        }
    });
    out
}

/// Multipliers of the cross-colour transform, in 1/32nds.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Cross {
    pub green_to_red: i8,
    pub green_to_blue: i8,
    pub red_to_blue: i8,
}

#[inline]
const fn scaled(multiplier: i8, value: i8) -> i32 {
    (multiplier as i32 * value as i32) >> 5
}

impl Cross {
    #[inline]
    fn apply(self, p: u32) -> u32 {
        let [b, g, r, _] = p.to_le_bytes();
        let new_r = i32::from(r) - scaled(self.green_to_red, g as i8);
        let new_b =
            i32::from(b) - scaled(self.green_to_blue, g as i8) - scaled(self.red_to_blue, r as i8);
        (p & 0xff00_ff00) | ((new_r as u32 & 0xff) << 16) | (new_b as u32 & 0xff)
    }

    /// The element as a pixel of the transform's image.
    pub(super) const fn pixel(self) -> u32 {
        BLACK
            | (self.red_to_blue as u8 as u32) << 16
            | (self.green_to_blue as u8 as u32) << 8
            | self.green_to_red as u8 as u32
    }
}

/// Moves each coordinate of `start` by halving steps while the cost falls.
fn descend<const N: usize>(
    start: [i32; N],
    first_step: i32,
    mut cost: impl FnMut([i32; N]) -> u32,
) -> ([i32; N], u32) {
    let mut best = (start, cost(start));
    let mut step = first_step;
    while step > 0 {
        let mut moved = false;
        for axis in 0..N {
            for sign in [-step, step] {
                let mut candidate = best.0;
                candidate[axis] = (candidate[axis] + sign).clamp(-128, 127);
                let c = cost(candidate);
                if c < best.1 {
                    best = (candidate, c);
                    moved = true;
                }
            }
        }
        if !moved {
            step /= 2;
        }
    }
    best
}

/// Chooses the cross-colour multipliers of each tile that make the pixels cheapest under `costs`.
pub(super) fn choose_cross<'a>(
    px: &[u32],
    width: usize,
    bits: u32,
    costs: impl Fn(usize, usize) -> &'a ChannelCosts + Sync,
    first_step: i32,
    workers: usize,
) -> TileMap<Cross> {
    let height = px.len() / width;
    let side = 1usize << bits;
    let mut map = TileMap::new(width, height, bits, Cross::default());
    let cols = map.cols;
    let rows = threads::map(tiles(height, bits), workers, |ty| {
        let mut chosen: Vec<Cross> = Vec::with_capacity(cols);
        let mut tile: Vec<(u8, i8, i8, u8)> = Vec::new();
        for tx in 0..cols {
            let x0 = tx * side;
            tile.clear();
            for y in ty * side..((ty + 1) * side).min(height) {
                let row = &px[y * width + x0..y * width + (x0 + side).min(width)];
                // Pixels without colour differences do not depend on the multipliers.
                tile.extend(row.iter().filter(|&&p| p & 0x00ff_ff00 != 0).map(|&p| {
                    let [b, g, r, _] = p.to_le_bytes();
                    (r, g as i8, r as i8, b)
                }));
            }
            let model = costs(x0, ty * side);
            let previous = chosen.last().copied().unwrap_or_default();
            // A multiplier that differs from the one before costs a few bits.
            let price = |v: i32, before: i8| if v == i32::from(before) { 128 } else { 5 * 256 };
            let red = |[m]: [i32; 1]| {
                let m = m as i8;
                price(i32::from(m), previous.green_to_red)
                    + tile
                        .iter()
                        .map(|&(r, g, _, _)| {
                            let v = (i32::from(r) - scaled(m, g)) as u8;
                            u32::from(model[512 + usize::from(v)])
                        })
                        .sum::<u32>()
            };
            let blue = |[mg, mr]: [i32; 2]| {
                let (mg, mr) = (mg as i8, mr as i8);
                price(i32::from(mg), previous.green_to_blue)
                    + price(i32::from(mr), previous.red_to_blue)
                    + tile
                        .iter()
                        .map(|&(_, g, r, b)| {
                            let v = (i32::from(b) - scaled(mg, g) - scaled(mr, r)) as u8;
                            u32::from(model[usize::from(v)])
                        })
                        .sum::<u32>()
            };
            let (zero, before) = (
                Cross::default(),
                [
                    i32::from(previous.green_to_blue),
                    i32::from(previous.red_to_blue),
                ],
            );
            let start = [i32::from(previous.green_to_red)];
            let start = if red([0]) < red(start) { [0] } else { start };
            let ([green_to_red], cost) = descend(start, first_step, red);
            let green_to_red = if cost < red([0]) {
                green_to_red as i8
            } else {
                0
            };
            let start = if blue([0, 0]) < blue(before) {
                [0, 0]
            } else {
                before
            };
            let ([green_to_blue, red_to_blue], cost) = descend(start, first_step, blue);
            chosen.push(if cost < blue([0, 0]) {
                Cross {
                    green_to_red,
                    green_to_blue: green_to_blue as i8,
                    red_to_blue: red_to_blue as i8,
                }
            } else {
                Cross {
                    green_to_red,
                    ..zero
                }
            });
        }
        chosen
    });
    map.tiles = rows.concat();
    map
}

/// Applies the cross-colour transform in place.
pub(super) fn cross_colour(
    px: &mut [u32],
    width: usize,
    elements: &TileMap<Cross>,
    workers: usize,
) {
    threads::rows(px, width, workers, |y, row| {
        let tiles = &elements.tiles[(y >> elements.bits) * elements.cols..];
        for (segment, &element) in row.chunks_mut(1 << elements.bits).zip(tiles) {
            for p in segment {
                *p = element.apply(*p);
            }
        }
    });
}

/// How far from the image near-lossless pixels may be.
#[derive(Clone, Copy)]
pub(super) struct Loss {
    /// Between the values of residuals, and the difference that no channel reaches unless it is 1.
    pub step: i32,
    /// What the square of a difference costs, in 1/256ths of a bit.
    pub weight: u32,
}

/// Turns the model of exact residuals into that of residuals at multiples of the step, each of which
/// stands for the values around it, and makes the others dear.
pub(super) fn prefer_steps(costs: &mut ChannelCosts, loss: Loss) {
    for costs in costs[..768].chunks_exact_mut(256) {
        let mut shares = [0.0f32; 256];
        let mut near = |v: i32, share: f32| shares[usize::from(v as u8)] += share;
        for (i, &cost) in costs.iter().enumerate() {
            let v = i32::from(i as u8 as i8);
            let share = (-f32::from(cost) / 256.0).exp2();
            let below = v.rem_euclid(loss.step);
            match (2 * below).cmp(&loss.step) {
                Ordering::Less => near(v - below, share),
                Ordering::Greater => near(v - below + loss.step, share),
                Ordering::Equal => {
                    near(v - below, share / 2.0);
                    near(v - below + loss.step, share / 2.0);
                }
            }
        }
        for (cost, share) in costs.iter_mut().zip(shares) {
            *cost = if share > 0.0 {
                (-super::entropy::log2(share)).clamp(0.05, 20.0) * 256.0
            } else {
                f32::from(*cost) + 1024.0
            } as u16;
        }
    }
}

/// Whether the pixels around are the same.
fn is_flat(px: &[u32], width: usize, i: usize) -> bool {
    let x = i % width;
    let same = |other: usize| px.get(other).is_none_or(|&p| p == px[i]);
    (x == 0 || same(i - 1))
        && (x + 1 == width || same(i + 1))
        && same(i.wrapping_sub(width))
        && same(i + width)
}

/// Images with more colours are left to [`approximate`].
const MERGED_COLOURS: usize = 1 << 12;

/// Gives rare colours those of more pixels near them when that is worth the difference. The same
/// pixels stay the same, so that copies stay as long. Keeps colours that flat areas have. Returns
/// none when there is nothing to change.
pub(super) fn merge_colours(px: &[u32], width: usize, loss: Loss) -> Option<Vec<u32>> {
    let mut counts = HashMap::new();
    for (i, &p) in px.iter().enumerate() {
        let (count, flat) = counts.entry(p).or_insert((0u32, false));
        *count += 1;
        *flat |= is_flat(px, width, i);
        if counts.len() > MERGED_COLOURS {
            return None;
        }
    }
    let mut colours: Vec<_> = counts
        .into_iter()
        .map(|(p, (n, flat))| (n, p, flat))
        .collect();
    colours.sort_unstable_by(|a, b| b.cmp(a));
    let most = (loss.step - 1).max(1) as u8;
    let mut kept: Vec<(u32, u32)> = Vec::new();
    let mut new = HashMap::new();
    for (count, p, flat) in colours {
        let cost = |&(frequent, q): &(u32, u32)| {
            let pairs = p.to_le_bytes().into_iter().zip(q.to_le_bytes());
            let differences = pairs.map(|(a, b)| u32::from(a.abs_diff(b)));
            if p >> 24 != q >> 24 || differences.clone().max() > Some(u32::from(most)) {
                return None;
            }
            let error: u32 = differences.map(|d| d * d).sum();
            let n = count as f32;
            let saved = MERGED_BITS + n * super::entropy::log2((frequent as f32 + n) / n);
            let cost = error as f32 * n * loss.weight as f32 / 256.0 - saved;
            (cost < 0.0).then_some((cost, q))
        };
        let near = if flat {
            None
        } else {
            kept.iter()
                .filter_map(cost)
                .min_by(|a, b| a.0.total_cmp(&b.0))
        };
        match near {
            Some((_, q)) => {
                new.insert(p, q);
            }
            None => kept.push((count, p)),
        }
    }
    let changed = |p: &u32| new.get(p).copied().unwrap_or(*p);
    (!new.is_empty()).then(|| px.iter().map(changed).collect())
}

/// Bits that a colour takes the first time.
const MERGED_BITS: f32 = 16.0;

/// Replaces `px` by pixels near those of `original` whose residuals are cheap under `costs`, which
/// gives the model at a pixel position. `green_subtracted` tells whether `px` is what
/// [`subtract_green`] leaves. Keeps alpha, and flat areas, where noise would show; gives hidden
/// pixels the colours that `modes` predict.
#[expect(clippy::too_many_arguments, reason = "one caller")]
pub(super) fn approximate<'a>(
    px: &mut [u32],
    original: &[u32],
    width: usize,
    green_subtracted: bool,
    modes: &TileMap<u8>,
    cross: Option<&TileMap<Cross>>,
    costs: impl Fn(usize, usize) -> &'a ChannelCosts,
    loss: Loss,
) {
    let channel = |p: u32, shift: u32| (p >> shift & 0xff) as i32;
    for (i, &source) in original.iter().enumerate() {
        let (x, y) = (i % width, i / width);
        let mut exact = [source];
        if green_subtracted {
            subtract_green(&mut exact);
        }
        px[i] = exact[0];
        let mode = modes.tiles[(y >> modes.bits) * modes.cols + (x >> modes.bits)];
        let mut residual = [0];
        residuals(px, width, y, x, mode, &mut residual);
        let predicted = sub(px[i], residual[0]);
        if is_hidden(source) {
            px[i] = predicted & 0x00ff_ffff;
            continue;
        }
        if is_flat(original, width, i) {
            continue;
        }
        let element = cross.map_or(Cross::default(), |c| {
            c.tiles[(y >> c.bits) * c.cols + (x >> c.bits)]
        });
        let model = costs(x, y);
        // The cheapest value near `wanted` when `base` is what is subtracted from it to code it.
        let most = (loss.step - 1).max(1);
        let nearest = |wanted: i32, base: i32, model: &[u16]| {
            let values = (wanted - most).max(0)..=(wanted + most).min(255);
            let cost = |v: i32| {
                let bits = u32::from(model[usize::from((v - base) as u8)]);
                bits + ((v - wanted) * (v - wanted)) as u32 * loss.weight
            };
            values.min_by_key(|&v| cost(v)).unwrap_or(wanted)
        };
        let base = channel(predicted, 8);
        let green = nearest(channel(source, 8), base, &model[256..512]);
        let coded_green = (green - base) as i8;
        let subtracted = if green_subtracted { green } else { 0 };
        let base = channel(predicted, 16) + subtracted;
        let to_red = scaled(element.green_to_red, coded_green);
        let red = nearest(channel(source, 16), base + to_red, &model[512..768]);
        let to_blue = scaled(element.green_to_blue, coded_green)
            + scaled(element.red_to_blue, (red - base) as i8);
        let base = channel(predicted, 0) + subtracted;
        let blue = nearest(channel(source, 0), base + to_blue, &model[..256]);
        let mut new = [source & 0xff00_0000 | (red << 16 | green << 8 | blue) as u32];
        if green_subtracted {
            subtract_green(&mut new);
        }
        px[i] = new[0];
    }
}

/// Sum of the squared differences between what [`approximate`] left and the original pixels.
pub(super) fn error(px: &[u32], original: &[u32], green_subtracted: bool) -> u64 {
    let shown = px.iter().zip(original).filter(|(_, q)| !is_hidden(**q));
    let squares = shown.map(|(&p, &q)| {
        let green = if green_subtracted { p >> 8 & 0xff } else { 0 };
        let square = |shift: u32, green: u32| {
            let new = (p >> shift).wrapping_add(green) as u8;
            u64::from(new.abs_diff((q >> shift) as u8)).pow(2)
        };
        square(0, green) + square(8, 0) + square(16, green)
    });
    squares.sum()
}

/// Subtracts green from red and blue.
pub(super) fn subtract_green(px: &mut [u32]) {
    for p in px {
        let green = (*p >> 8) & 0xff;
        *p = sub(*p, green << 16 | green);
    }
}

/// The colours of an image of at most 256, each followed by one that is cheap to tell from it.
pub(super) fn palette(px: &[u32]) -> Option<Vec<u32>> {
    let mut colours: Vec<u32> = Vec::new();
    let mut table = ColourTable::default();
    let mut last = None;
    for &p in px {
        if last != Some(p) {
            last = Some(p);
            if table.get(p).is_none() {
                if colours.len() == 256 {
                    return None;
                }
                table.insert(p, colours.len() as u8);
                colours.push(p);
            }
        }
    }
    colours.sort_unstable();
    for i in 1..colours.len() {
        let last = colours[i - 1];
        let next = (i..colours.len()).min_by_key(|&j| delta_bits(sub(colours[j], last)));
        if let Some(next) = next {
            colours[i..=next].rotate_right(1);
        }
    }
    Some(colours)
}

/// About the bits that the difference between two colours takes.
fn delta_bits(delta: u32) -> u32 {
    let bits = |d: u8| match d.min(d.wrapping_neg()) {
        0 => 0,
        size => 2 + size.ilog2(),
    };
    delta.to_le_bytes().map(bits).iter().sum()
}

/// Hash table from at most 256 colours to their index.
struct ColourTable {
    slots: Vec<Option<(u32, u8)>>,
}

impl Default for ColourTable {
    fn default() -> Self {
        Self {
            slots: vec![None; 1024],
        }
    }
}

impl ColourTable {
    /// The slot of a colour, or the free one where it would go.
    fn slot(&self, colour: u32) -> usize {
        let mut slot = (colour.wrapping_mul(0x9e37_79b1) >> 22) as usize;
        while self.slots[slot].is_some_and(|(c, _)| c != colour) {
            slot = (slot + 1) % 1024;
        }
        slot
    }

    fn get(&self, colour: u32) -> Option<u8> {
        self.slots[self.slot(colour)].map(|(_, i)| i)
    }

    fn insert(&mut self, colour: u32, index: u8) {
        let slot = self.slot(colour);
        self.slots[slot] = Some((colour, index));
    }
}

/// log2 of the number of indices packed in a pixel for a palette of this size.
pub(super) const fn bundling(colours: usize) -> u32 {
    match colours {
        0..=2 => 3,
        3..=4 => 2,
        5..=16 => 1,
        _ => 0,
    }
}

/// Replaces colours by indices in the green channel, several to a pixel for small palettes.
pub(super) fn index_colours(px: &[u32], width: usize, colours: &[u32]) -> Vec<u32> {
    let mut table = ColourTable::default();
    for (i, &c) in colours.iter().enumerate() {
        table.insert(c, i as u8);
    }
    let packing = bundling(colours.len());
    let index_bits = 8 >> packing;
    let mut last = (colours[0], 0);
    let mut out = Vec::with_capacity(tiles(width, packing) * (px.len() / width));
    for row in px.chunks_exact(width) {
        for group in row.chunks(1 << packing) {
            let mut green = 0;
            for (i, &p) in group.iter().enumerate() {
                if last.0 != p {
                    last = (p, u32::from(table.get(p).unwrap_or(0)));
                }
                green |= last.1 << (i as u32 * index_bits);
            }
            out.push(BLACK | green << 8);
        }
    }
    out
}

/// The palette as stored: each colour minus the one before.
pub(super) fn palette_deltas(colours: &[u32]) -> Vec<u32> {
    let mut previous = 0;
    colours
        .iter()
        .map(|&c| {
            let delta = sub(c, previous);
            previous = c;
            delta
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_apply_does_not_overflow_near_i32_bounds() {
        let pixels = [
            0x8000_0000u32,
            0x8000_0001,
            0x8001_0100,
            0x7fff_ffff,
            0x7fff_fffe,
        ];
        let multipliers = [-128i8, -1, 0, 1, 127];
        for p in pixels {
            let [b, g, r, _] = p.to_le_bytes();
            for green_to_red in multipliers {
                for green_to_blue in multipliers {
                    for red_to_blue in multipliers {
                        let cross = Cross {
                            green_to_red,
                            green_to_blue,
                            red_to_blue,
                        };
                        let out = cross.apply(p);
                        assert_eq!(out & 0xff00_ff00, p & 0xff00_ff00);
                        let expected_r = r.wrapping_sub(scaled(green_to_red, g as i8) as u8);
                        let expected_b = b
                            .wrapping_sub(scaled(green_to_blue, g as i8) as u8)
                            .wrapping_sub(scaled(red_to_blue, r as i8) as u8);
                        assert_eq!((out >> 16) as u8, expected_r);
                        assert_eq!(out as u8, expected_b);
                    }
                }
            }
        }
    }
}
