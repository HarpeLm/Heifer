//! What the coding pass of [`SpeedPreset::Fast`](crate::SpeedPreset::Fast) adds to the decisions
//! made from the source: a choice between the best modes and sizes from what was decoded, by their
//! errors and bits, and levels chosen the same way.

use super::super::coder;
use super::*;
use heifer_hevc_dec::scan::{scan_order, sub_raster};

/// The Lagrangian: the cost of a bit, in the units of the errors of [`super`].
const LAMBDA: u32 = 360;

/// Magnitudes, in 1/64 of a level, below which a level is zero without a comparison.
const NOTHING: u16 = 38;

/// The weights of the errors of the coefficients of a block, in 1/256, as 4×4 blocks.
type ByFrequency = [[u32; 16]; 64];

/// Those of blocks that skip the transform.
const EVEN: ByFrequency = [[256; 16]; 64];

/// Those of the sizes of transforms: 1.3 for the mean of a block, less for finer details, which
/// the eye sees less. `ratio`, in 1/65536, is the change over a 32nd of the finest line or column.
const fn by_frequency(ratio: u64) -> [ByFrequency; 4] {
    let mut curve = [0u32; 63];
    let (mut i, mut w) = (0, (13 << 24) / 10);
    while i < 63 {
        curve[i] = (w >> 16) as u32;
        // Never below 0.2.
        if curve[i] < 51 {
            curve[i] = 51;
        }
        w = (w * ratio) >> 16;
        i += 1;
    }
    let mut all = [EVEN; 4];
    let mut size = 0;
    while size < 4 {
        let n = 4 << size;
        let mut k = 0;
        while k < n * n {
            let (x, y) = (k % n, k / n);
            all[size][(y / 4) * (n / 4) + x / 4][(y % 4) * 4 + x % 4] = curve[(x + y) * 32 / n];
            k += 1;
        }
        size += 1;
    }
    all
}

static LUMA_WEIGHTS: [ByFrequency; 4] = by_frequency(63918);
static CHROMA_WEIGHTS: [ByFrequency; 4] = by_frequency(60801);
static EVEN_WEIGHTS: ByFrequency = EVEN;

/// The most modes that are compared by their errors and bits.
const FULL: usize = 8;

/// How far a preset searches around the decisions made from the source.
pub(super) struct Reach {
    /// How many modes are compared by their errors and bits.
    modes: usize,
    /// The same where splitting the source gained something.
    doubtful: usize,
    /// Modes whose Hadamard cost is above that of the best, in sixteenths, are not compared.
    near: u32,
    /// The step between the angular modes that are all tried by their Hadamard cost.
    step: Option<usize>,
    /// How many sizes below those chosen from the source are compared; above, it is one.
    down: u8,
    /// From this gain of splitting the source on, in 1/32, the whole block is not tried.
    split_from: Option<u8>,
    /// Whether the errors and bits of chroma count in the choice of sizes, in 4:2:0.
    pub(super) colour: bool,
}

impl Reach {
    pub(super) const FAST: Self = Self {
        modes: 4,
        doubtful: 1,
        near: 24,
        step: None,
        down: 1,
        split_from: Some(44),
        colour: false,
    };
    pub(super) const MEDIUM: Self = Self {
        near: 28,
        step: Some(4),
        ..Self::FAST
    };
    pub(super) const THOROUGH: Self = Self {
        split_from: None,
        colour: true,
        ..Self::MEDIUM
    };
    pub(super) const SLOW: Self = Self {
        modes: FULL,
        doubtful: 2,
        near: 32,
        step: Some(2),
        down: 3,
        ..Self::THOROUGH
    };
}

/// Bits below which a block is not split.
const ENOUGH: u32 = 10;

/// The weights of the errors of 8×8 blocks by class, in 1/256, a quarter of an octave apart. The
/// blocks of a class between two others are averages of them.
const WEIGHTS: [u32; 9] = [128, 152, 181, 215, 256, 304, 362, 431, 512];

/// The class of the weight 1.
pub(super) const NEUTRAL: u8 = 4;

/// How much the weight of an 8×8 block follows its activity, in octaves per octave. The QP of the
/// tree block follows the rest.
const SPREAD: f64 = 0.15;

/// The cost of a bit of chroma for `Medium`, in percent of that of luma.
const CHROMA_BIT: u32 = 108;

/// The classes of the 8×8 blocks of a tree block by the logarithms of their activities: SSIM shows
/// errors in smooth blocks more.
pub(super) fn classes(energies: [f64; 16]) -> [u8; 16] {
    let mean = energies.iter().sum::<f64>() / 16.0;
    let last = WEIGHTS.len() as f64 - 1.0;
    energies.map(|e| {
        let class = f64::from(NEUTRAL) + 4.0 * SPREAD * (mean - e);
        class.round().clamp(0.0, last) as u8
    })
}

/// The cost of a bin per context (`state << 1 | mps`), and that of a bit.
struct Rates([[u32; 2]; 128], u32);

impl Rates {
    fn new(lambda: u32) -> Self {
        let bits = crate::estimate::entropy_bits();
        Self(
            std::array::from_fn(|i| {
                [0, 1].map(|bin| (bits[i >> 1][usize::from(bin != i & 1)] * lambda as f32) as u32)
            }),
            lambda,
        )
    }
}

/// The costs of bins for luma, by the class of the block, and for chroma if they are its own.
pub(super) struct AllRates {
    luma: [Rates; WEIGHTS.len()],
    chroma: Option<Rates>,
}

impl AllRates {
    pub(super) fn new(thorough: bool) -> Self {
        Self {
            // Where errors weigh more, bits weigh less.
            luma: WEIGHTS.map(|weight| Rates::new((LAMBDA << 8) / weight)),
            chroma: thorough.then(|| Rates::new(LAMBDA * CHROMA_BIT / 100)),
        }
    }
}

/// The costs in a tree block.
pub(super) struct TreeCosts {
    /// By class: only those of the tree block, and the neutral one, are up to date.
    luma: [Costs; WEIGHTS.len()],
    chroma: Option<Costs>,
    /// The class of each 8×8 samples.
    classes: [u8; 16],
}

impl TreeCosts {
    pub(super) fn new(rates: &AllRates) -> Self {
        Self {
            luma: [Costs::EMPTY; WEIGHTS.len()],
            chroma: rates.chroma.is_some().then_some(Costs::EMPTY),
            classes: [NEUTRAL; 16],
        }
    }

    /// Takes the contexts at the start of the next tree block.
    pub(super) fn update(&mut self, rates: &AllRates, classes: [u8; 16], models: &[u8; 256]) {
        let (least, most) = classes
            .iter()
            .fold((NEUTRAL, NEUTRAL), |(l, m), &c| (l.min(c), m.max(c)));
        for class in usize::from(least)..=usize::from(most) {
            self.luma[class].update(&rates.luma[class], models);
        }
        if let (Some(costs), Some(rates)) = (&mut self.chroma, &rates.chroma) {
            costs.update(rates, models);
        }
        self.classes = classes;
    }

    fn neutral(&self) -> &Costs {
        &self.luma[usize::from(NEUTRAL)]
    }

    pub(super) fn chroma(&self) -> &Costs {
        self.chroma.as_ref().unwrap_or(self.neutral())
    }

    /// The costs in the block of `n` samples a side at `(x, y)`, and the weight of its errors, in
    /// 1/256: those of the mean class of its 8×8 blocks.
    fn of(&self, x: usize, y: usize, n: usize) -> (&Costs, u32) {
        let side = n.div_ceil(8);
        let mut sum = 0;
        for j in 0..side {
            for i in 0..side {
                sum += usize::from(self.classes[(y % CTB / 8 + j) * 4 + x % CTB / 8 + i]);
            }
        }
        let class = (sum + side * side / 2) / (side * side);
        (&self.luma[class], WEIGHTS[class])
    }
}

/// The costs with the contexts at the start of a tree block.
#[derive(Clone, Copy)]
pub(super) struct Costs {
    lambda: u32,
    bins: [[u32; 2]; 256],
    /// Those of the coordinates of the last level: for luma or chroma, by the logarithm of the size
    /// less 2, for x or y.
    last: [[[[u32; 32]; 2]; 4]; 2],
    /// The least that the significance of a level costs; only the last one does without.
    significant: u32,
}

impl Costs {
    const EMPTY: Self = Self {
        lambda: 0,
        bins: [[0; 2]; 256],
        last: [[[[0; 32]; 2]; 4]; 2],
        significant: 0,
    };

    fn update(&mut self, rates: &Rates, models: &[u8; 256]) {
        for (costs, &m) in self.bins.iter_mut().zip(models) {
            *costs = rates.0[usize::from(m & 127)];
        }
        let bins = &self.bins;
        for (chroma, sizes) in self.last.iter_mut().enumerate() {
            for (size, both) in sizes.iter_mut().enumerate() {
                let log2 = size as u8 + 2;
                let (offset, shift) = crate::rdo::last_ctx(log2, chroma == 0);
                let longest = 2 * u32::from(log2) - 1;
                for (costs, base) in both
                    .iter_mut()
                    .zip([ctx::LAST_SIG_COEFF_X_PREFIX, ctx::LAST_SIG_COEFF_Y_PREFIX])
                {
                    let model = |i: u32| (base + usize::from(offset) + (i >> shift) as usize) & 255;
                    // Positions go with longer and longer prefixes.
                    let (mut ones, mut coded) = (0, 0);
                    for (at, cost) in costs.iter_mut().enumerate().take(1 << log2) {
                        let (prefix, suffix) = crate::rdo::last_prefix(at as u32);
                        while coded < prefix {
                            ones += bins[model(coded)][1];
                            coded += 1;
                        }
                        *cost = ones + suffix.map_or(0, |(_, n)| n * rates.1);
                        if prefix < longest {
                            *cost += bins[model(prefix)][0];
                        }
                    }
                }
            }
        }
        let contexts = &bins[ctx::SIG_COEFF_FLAG..ctx::SIG_COEFF_FLAG + 44];
        self.significant = contexts.iter().map(|b| b[1]).min().unwrap_or(0);
        self.lambda = rates.1;
    }

    #[inline(always)]
    fn bin(&self, index: usize, bin: bool) -> u32 {
        self.bins[index & 255][usize::from(bin)]
    }

    /// Chooses the levels of a block from its magnitudes `exact` in 1/64 of a level, whose errors
    /// count as `weights` says, all as 4×4 blocks in raster order: each one is rounded up, down or to zero, 4×4 blocks may be left
    /// out, and the last levels too. Returns the errors and bits, with those of the coded block
    /// flag, or `None` as soon as they are sure to reach `limit`.
    pub(super) fn quantize(
        &self,
        (exact, weights): (&[[u16; 16]], &ByFrequency),
        log2_blocks: u8,
        luma: bool,
        scan: ScanType,
        levels: &mut [[i16; 16]],
        limit: u32,
    ) -> Option<u32> {
        let width = 1usize << log2_blocks;
        let blocks = scan_order(log2_blocks, scan);
        let raster = sub_raster(scan);
        let last_costs = &self.last[usize::from(!luma)][usize::from(log2_blocks) & 3];
        let cbf = if luma {
            ctx::CBF_LUMA + usize::from(log2_blocks > 0)
        } else {
            ctx::CBF_CHROMA
        };
        let none = self.bin(cbf, false);
        let mut squares = [0u32; 64];
        // The least that each 4×4 block may cost: errors, and the sign and significance of levels.
        let level = self.lambda + self.significant;
        let mut floors = [0u32; 64];
        let mut to_come = 0u32;
        let mut busy = 0u64;
        let mut total = 0u32;
        for (i, block) in exact.iter().enumerate() {
            let most = block.iter().fold(0, |a, &e| a.max(e));
            let (mut sum, mut floor) = (0, 0);
            for (&e, &weight) in block.iter().zip(&weights[i & 63]) {
                // Large magnitudes are never left out: a limit keeps the sums small.
                let square = (u32::from(e.min(1023)).pow(2) * weight) >> 8;
                // Each one costs its square, or a level and at least the distance to the nearest.
                let away = u32::from((e.wrapping_add(32) & 63).abs_diff(32));
                sum += square;
                floor += square.min(((away * away * weight) >> 8) + level);
            }
            squares[i] = sum;
            total += sum;
            floors[i] = floor;
            to_come += floor;
            busy |= u64::from(most >= NOTHING) << i;
        }
        if to_come.saturating_sub(self.significant) + none.min(self.bin(cbf, true)) >= limit {
            return None;
        }
        levels.fill([0; 16]);
        if busy == 0 {
            return Some(total + none);
        }
        let coded_flag = i64::from(self.bin(cbf, true));
        let place = |i: usize| usize::from(blocks[i].1) << log2_blocks | usize::from(blocks[i].0);
        let mut last = blocks.len() - 1;
        while busy >> place(last) & 1 == 0 {
            last -= 1;
        }
        // The cost of the positions seen so far, and their errors without levels. With another
        // last position, the errors after it replace the costs up to it: `best` is the position
        // where that changes the total most.
        let mut cost = 0u32;
        let mut after = 0u32;
        let mut best: Option<(i64, usize, usize)> = None;
        let mut coded = 0u64;
        let mut greater1_state = 1u8;
        let mut searching = true;
        for i in (last + 1..blocks.len()).rev() {
            after += squares[place(i)];
            to_come -= floors[place(i)];
        }
        for i in (0..=last).rev() {
            let (xs, ys) = (usize::from(blocks[i].0), usize::from(blocks[i].1));
            let at = place(i);
            to_come -= floors[at];
            let right = xs + 1 < width && coded >> (at + 1) & 1 != 0;
            let below = ys + 1 < width && coded >> (at + width) & 1 != 0;
            let flagged = i > 0;
            let flag =
                ctx::CODED_SUB_BLOCK_FLAG + usize::from(right | below) + if luma { 0 } else { 2 };
            if busy >> at & 1 == 0 && flagged {
                let skip = squares[at] + self.bin(flag, false);
                cost += skip;
                if searching {
                    after += squares[at];
                }
                continue;
            }
            let sigs =
                coder::significance_contexts(luma, log2_blocks, scan, xs + ys == 0, (right, below));
            let set = if i == 0 || !luma { 0 } else { 2 } + usize::from(greater1_state == 0);
            let base = ctx::COEFF_ABS_LEVEL_GREATER1_FLAG + set * 4 + if luma { 0 } else { 16 };
            let greater2 = ctx::COEFF_ABS_LEVEL_GREATER2_FLAG + set + if luma { 0 } else { 4 };
            let (mut state, mut count, mut above1, mut rice) = (1u8, 0, false, 0u32);
            let mut block_cost = if flagged { self.bin(flag, true) } else { 0 };
            let started = (after, best, searching);
            let weights = &weights[at & 63];
            let out = &mut levels[at];
            // What the positions from each one to the last cost without levels, and their errors
            // alone; only the sums are needed once the last level is known.
            let (mut zeros, mut errors) = ([0u32; 17], [0u32; 17]);
            let mut free = squares[at];
            if searching {
                for n in (0..16).rev() {
                    let p = usize::from(raster[n] & 15);
                    let e = u32::from(exact[at][p].min(1023));
                    let square = (e * e * weights[p]) >> 8;
                    errors[n] = errors[n + 1] + square;
                    zeros[n] = zeros[n + 1] + square + self.bins[usize::from(sigs[n])][0];
                }
                free = zeros[0];
            } else {
                free += sigs
                    .iter()
                    .map(|&s| self.bins[usize::from(s)][0])
                    .sum::<u32>();
            }
            // What the levels chosen change.
            let mut change = 0i32;
            let mut likely = coder::mask(&exact[at].map(|e| i16::from(e >= NOTHING)), scan);
            while likely != 0 {
                let n = 31 - likely.leading_zeros() as usize;
                likely &= !(1 << n);
                let p = usize::from(raster[n & 15] & 15);
                let e = i32::from(exact[at][p]);
                let square = ((e.min(1023) * e.min(1023)) as u32 * weights[p]) >> 8;
                let sig = usize::from(sigs[n & 15]);
                let zero = square + self.bin(sig, false);
                let mut choice = (zero, 0i32, 0u32);
                let one = self.bin(sig, true);
                let up = (e + 32) >> 6;
                for level in [up, up - 1] {
                    if level < 1 {
                        continue;
                    }
                    let error = ((e - (level << 6)).pow(2) as u32 * weights[p]) >> 8;
                    let mut bits = self.lambda;
                    let mut threshold = 1;
                    if count < 8 {
                        bits += self.bin(base + usize::from(state), level > 1);
                        threshold = 2;
                        if !above1 {
                            threshold = 3;
                            if level > 1 {
                                bits += self.bin(greater2, level > 2);
                            }
                        }
                    }
                    if level >= threshold {
                        bits += self.lambda * remaining((level - threshold) as u32, rice);
                    }
                    if error + one + bits < choice.0 {
                        choice = (error + one + bits, level, one);
                    }
                }
                let (paid, level, one) = choice;
                out[p] = level as i16;
                change += paid as i32 - zero as i32;
                if level > 0 {
                    if searching {
                        // This one as the last: nothing before it is coded, nor is its own flag.
                        let end = after + errors[n + 1] + paid - one
                            + last_costs[0][(xs << 2 | (p & 3)) & 31]
                            + last_costs[1][(ys << 2 | p >> 2) & 31];
                        let here = i64::from(cost + block_cost + zeros[n]) + i64::from(change);
                        let change = i64::from(end) - here;
                        if best.is_none_or(|b| change < b.0) {
                            best = Some((change, i, n));
                        }
                        if level > 1 {
                            searching = false;
                        }
                    }
                    if count < 8 {
                        if level > 1 {
                            above1 = true;
                            state = 0;
                        } else if state > 0 && state < 3 {
                            state += 1;
                        }
                    }
                    count += 1;
                    if level > 3 << rice && rice < 4 {
                        rice += 1;
                    }
                }
            }
            block_cost = (block_cost + free).wrapping_add_signed(change);
            if searching {
                after += errors[0];
            }
            if count > 0 {
                coded |= 1 << at;
                greater1_state = state;
            }
            // Leaving out the whole block, when it is not the first one.
            let skip = squares[at] + self.bin(flag, false);
            if flagged && skip < block_cost {
                out.fill(0);
                coded &= !(1 << at);
                block_cost = skip;
                (after, best, searching) = started;
                if searching {
                    after += squares[at];
                }
            }
            cost += block_cost;
            // What follows only adds. The last level is one of those seen, or comes after errors.
            let seen = best.map_or(i64::MAX, |(change, ..)| i64::from(cost) + change);
            let later = if searching {
                i64::from(after) - i64::from(self.significant)
            } else {
                i64::MAX
            };
            let coded_cost = seen
                .min(later)
                .saturating_add(coded_flag + i64::from(to_come));
            if coded_cost.min(i64::from(total + none)) >= i64::from(limit) {
                return None;
            }
        }
        let choice = best.map(|(change, i, n)| (i64::from(cost) + change + coded_flag, i, n));
        let Some((whole, block, position)) = choice.filter(|c| c.0 < i64::from(total + none))
        else {
            levels.fill([0; 16]);
            return Some(total + none);
        };
        for i in block + 1..=last {
            levels[place(i)] = [0; 16];
        }
        for n in position + 1..16 {
            levels[place(block)][usize::from(raster[n] & 15)] = 0;
        }
        Some(whole as u32)
    }

    /// The levels of the coefficients of a block of plane `c`, as 4×4 blocks, with their magnitudes
    /// in 1/64 of a level. Returns their errors and bits, if they are below `limit`.
    #[inline(always)]
    pub(super) fn choose<const N: usize>(
        &self,
        coefficients: &[[i32; N]; N],
        quantizer: &Quantizer,
        (c, scan, skip): (usize, ScanType, bool),
        levels: &mut [[i16; 16]],
        exact: &mut [[u16; 16]],
        limit: u32,
    ) -> Option<u32> {
        let mut most = 0;
        for (k, exact) in exact.iter_mut().enumerate() {
            let (j, i) = (k / (N / 4) * 4, k % (N / 4) * 4);
            // Written at once: the next loop reads it wider than its rows.
            let mut block = [0; 16];
            for (e, row) in block.chunks_exact_mut(4).zip(&coefficients[j..j + 4]) {
                for (e, &c) in e.iter_mut().zip(&row[i..i + 4]) {
                    let x = quantizer.exact(c);
                    most |= x;
                    *e = x.min(65535) as u16;
                }
            }
            *exact = block;
        }
        // Levels above 1023, at the lowest QPs, do not fit the estimates.
        if most > 65535 {
            for (k, block) in levels.iter_mut().enumerate() {
                for (p, l) in block.iter_mut().enumerate() {
                    let c = coefficients[k / (N / 4) * 4 + p / 4][k % (N / 4) * 4 + p % 4];
                    let level = ((quantizer.exact(c) + ROUND) >> FRACTION).min(32767) as i32;
                    *l = if c < 0 { -level } else { level } as i16;
                }
            }
            return Some(rate_distortion(coefficients, quantizer)).filter(|&cost| cost < limit);
        }
        let log2 = N.ilog2() as u8;
        let size = usize::from(log2) - 2;
        let weights = match (skip, c) {
            (true, _) => &EVEN_WEIGHTS,
            (_, 0) => &LUMA_WEIGHTS[size],
            _ => &CHROMA_WEIGHTS[size],
        };
        let cost = self.quantize((exact, weights), log2 - 2, c == 0, scan, levels, limit)?;
        for (k, block) in levels.iter_mut().enumerate() {
            let (j, i) = (k / (N / 4) * 4, k % (N / 4) * 4);
            for (l, row) in block.chunks_exact_mut(4).zip(&coefficients[j..j + 4]) {
                for (l, &c) in l.iter_mut().zip(&row[i..i + 4]) {
                    // The sign of the coefficient, as 0 or -1.
                    let sign = (c >> 31) as i16;
                    *l = (*l ^ sign) - sign;
                }
            }
        }
        Some(cost).filter(|&cost| cost < limit)
    }
}

/// What the search of a tree block works with.
pub(super) struct Search<'a> {
    costs: &'a TreeCosts,
    quantizers: &'a [[Quantizer; 4]; 3],
    /// The decoded samples of the row, below the last line of the row above.
    decoded: &'a mut [Vec<u16>; 3],
    /// Of chroma, in the order of coding, where it counts in the choice of sizes.
    levels: &'a mut [Levels; 3],
    exact: &'a mut [[u16; 16]; 64],
    modes: &'a mut Modes,
    y0: usize,
    /// Per 8×8 samples, the logarithm of the size of the blocks chosen from the source, 2 for 4×4.
    sizes: [u8; 16],
    /// Their modes, per 4×4 samples.
    hints: [u8; 64],
    /// Per size and 8×8 samples, what splitting the source gained.
    gains: [[u8; 16]; 3],
    /// The levels of the units chosen, as 4×4 blocks in raster order over the tree block.
    pub(super) coded: Levels,
    /// The chroma of the units chosen, where it counts in the choice.
    pub(super) colours: Vec<Coded>,
}

impl<'a> Search<'a> {
    pub(super) fn new(
        costs: &'a TreeCosts,
        quantizers: &'a [[Quantizer; 4]; 3],
        (decoded, levels, exact): (
            &'a mut [Vec<u16>; 3],
            &'a mut [Levels; 3],
            &'a mut [[u16; 16]; 64],
        ),
        modes: &'a mut Modes,
        y0: usize,
    ) -> Self {
        Self {
            costs,
            quantizers,
            decoded,
            levels,
            exact,
            modes,
            y0,
            sizes: [0; 16],
            hints: [0; 64],
            gains: [[0; 16]; 3],
            coded: [[0; 16]; 64],
            colours: Vec::new(),
        }
    }

    fn neutral(&self) -> &'a Costs {
        self.costs.neutral()
    }

    /// Takes the units chosen from the source.
    pub(super) fn hint(&mut self, units: &[Unit]) {
        for u in units {
            let n = 1usize << u.log2;
            for y in (0..n).step_by(4) {
                for x in (0..n).step_by(4) {
                    let (at_x, at_y) = ((u.x + x) % CTB / 4, (u.y + y) % CTB / 4);
                    let k = if u.four { y / 4 * 2 + x / 4 } else { 0 };
                    self.hints[at_y * 8 + at_x] = u.blocks[k].mode;
                    let place = at_y / 2 * 4 + at_x / 2;
                    self.sizes[place] = if u.four { 2 } else { u.log2 };
                    for (gains, gain) in self.gains.iter_mut().zip(u.gains) {
                        gains[place] = gain;
                    }
                }
            }
        }
    }

    /// What splitting the source of the block at `(x, y)`, of 8×8 samples or more, gained.
    fn gain(&self, x: usize, y: usize, log2: u8) -> u8 {
        self.gains[usize::from(log2) - 3][y % CTB / 8 * 4 + x % CTB / 8]
    }
}

/// The decoded luma of a block, and its levels as 4×4 blocks.
type Luma<const N: usize, const B: usize> = ([[u16; N]; N], [[[i16; 16]; B]; B]);

/// The decoded chroma of a unit.
struct Colour {
    samples: [[[u16; CTB]; CTB]; 2],
    levels: [[[i16; 16]; 64]; 2],
    coded: Coded,
}

impl Picture<'_> {
    /// Chooses the units of the block at `(x, y)` and decodes its luma; returns its cost,
    /// or `u32::MAX` when it reaches `limit`, with nothing decoded.
    pub(super) fn search(
        &self,
        at: (usize, usize),
        log2: u8,
        s: &mut Search<'_>,
        units: &mut Vec<Unit>,
        limit: u32,
    ) -> u32 {
        match log2 {
            5 => self.search_sized::<32, 8>(at, s, units, limit),
            4 => self.search_sized::<16, 4>(at, s, units, limit),
            _ => self.search_sized::<8, 2>(at, s, units, limit),
        }
    }

    /// Copies the decoded luma of a block of `B` 4×4 blocks a side, and its levels.
    #[inline(always)]
    fn keep_luma<const N: usize, const B: usize>(
        &self,
        (x, y): (usize, usize),
        s: &Search<'_>,
    ) -> Luma<N, B> {
        let mut kept = ([[0; N]; N], [[[0; 16]; B]; B]);
        let lines = s.decoded[0][(y - s.y0 + 1) * self.width + x..].chunks(self.width);
        for (kept, line) in kept.0.iter_mut().zip(lines) {
            kept.copy_from_slice(&line[..N]);
        }
        let lines = s.coded[y % CTB / 4 * 8 + x % CTB / 4..].chunks(8);
        for (kept, line) in kept.1.iter_mut().zip(lines) {
            kept.copy_from_slice(&line[..B]);
        }
        kept
    }

    /// Puts them back.
    #[inline(always)]
    fn put_luma<const N: usize, const B: usize>(
        &self,
        (x, y): (usize, usize),
        s: &mut Search<'_>,
        kept: &Luma<N, B>,
    ) {
        let lines = s.decoded[0][(y - s.y0 + 1) * self.width + x..].chunks_mut(self.width);
        for (kept, line) in kept.0.iter().zip(lines) {
            line[..N].copy_from_slice(kept);
        }
        let lines = s.coded[y % CTB / 4 * 8 + x % CTB / 4..].chunks_mut(8);
        for (kept, line) in kept.1.iter().zip(lines) {
            line[..B].copy_from_slice(kept);
        }
    }

    /// [`search`](Self::search) for a block of `N` samples a side, of `B` 4×4 blocks.
    fn search_sized<const N: usize, const B: usize>(
        &self,
        (x, y): (usize, usize),
        s: &mut Search<'_>,
        units: &mut Vec<Unit>,
        limit: u32,
    ) -> u32 {
        let (n, log2) = (N, N.ilog2() as u8);
        let (mut least, mut most) = (5, 2);
        for j in 0..n / 8 {
            for i in 0..n / 8 {
                let size = s.sizes[((y % CTB) / 8 + j) * 4 + (x % CTB) / 8 + i];
                (least, most) = (least.min(size), most.max(size));
            }
        }
        let gain = s.gain(x, y, log2);
        let whole = most + 1 >= log2 && self.reach.split_from.is_none_or(|from| gain < from);
        let split = least < log2 + self.reach.down;
        let colour = self.reach.colour && self.src.len() == 3;
        let first = units.len();
        let mut best = u32::MAX;
        let mut mode = 0;
        let mut tree = None;
        if whole {
            (best, mode, _) = match log2 {
                5 => self.best::<32, 16>(x, y, s, limit, None),
                4 => self.best::<16, 8>(x, y, s, limit, None),
                _ => self.best::<8, 4>(x, y, s, limit, None),
            };
            if self.thorough && best < u32::MAX {
                let flag = ctx::SPLIT_TRANSFORM_FLAG + 5 - usize::from(log2);
                best = best.saturating_add(s.neutral().bin(flag, false));
                if best > ENOUGH * LAMBDA {
                    (best, tree) = self.transforms::<N, B>((x, y), mode, s, best);
                }
            }
            if log2 > 3 {
                best = best.saturating_add(s.neutral().bin(ctx::SPLIT_CU_FLAG + 1, false));
            } else {
                best = best.saturating_add(s.neutral().bin(ctx::PART_MODE, true));
            }
        }
        let mut unit = Unit::new(x, y, log2, mode);
        unit.split = tree.is_some();
        unit.skips = tree.unwrap_or_default();
        // In 4:2:0, the chroma of 8×8 samples hardly depends on how their luma is split.
        let early = colour && (log2 > 3 || self.half == 0);
        let mut kept_colour = None;
        if early && best < u32::MAX {
            let (paid, coded) = self.colour(&unit, s);
            best = best.saturating_add(paid);
            kept_colour = Some(self.keep_colour(&unit, s, coded));
        }
        if split && best > ENOUGH * LAMBDA {
            let kept = self.keep_luma::<N, B>((x, y), s);
            let flag = if log2 > 3 {
                ctx::SPLIT_CU_FLAG + 1
            } else {
                ctx::PART_MODE
            };
            let limit = best.min(limit);
            let mut cost = s.neutral().bin(flag, log2 > 3);
            let mut parts = unit;
            parts.split = false;
            parts.skips = [false; 4];
            for k in 0..4 {
                let (x, y) = (x + (k & 1) * n / 2, y + (k >> 1) * n / 2);
                let left = limit.saturating_sub(cost);
                if log2 > 3 {
                    let part = self.search((x, y), log2 - 1, s, units, left);
                    cost = cost.saturating_add(part);
                } else {
                    let (c, m, skip) = self.best::<4, 2>(x, y, s, left, None);
                    cost = cost.saturating_add(c);
                    parts.blocks[k].mode = m;
                    parts.skips[k] = skip;
                }
                if cost >= limit {
                    break;
                }
            }
            if cost < limit && log2 > 3 {
                return cost;
            }
            if cost < limit {
                parts.four = true;
                let coded = colour.then(|| self.colour(&parts, s));
                cost = cost.saturating_add(coded.as_ref().map_or(0, |c| c.0));
                if !early || cost < limit {
                    units.push(parts);
                    s.colours.extend(coded.map(|c| c.1));
                    return cost;
                }
            }
            self.put_luma((x, y), s, &kept);
            if let Some(kept) = &kept_colour {
                self.put_colour(&unit, s, kept);
            }
        }
        units.truncate(first);
        units.push(unit);
        if colour && best < u32::MAX {
            s.colours.truncate(first);
            let coded = if let Some(kept) = kept_colour {
                kept.coded
            } else {
                let (paid, coded) = self.colour(&unit, s);
                best = best.saturating_add(paid);
                coded
            };
            s.colours.push(coded);
        }
        s.modes.set(x, y, n, mode);
        best
    }

    /// Decodes the chroma of a unit; returns its errors and bits, and what there is to code.
    fn colour(&self, unit: &Unit, s: &mut Search<'_>) -> (u32, Coded) {
        let mut block = Block {
            quantizers: *s.quantizers,
            delta: None,
            modes: s.modes,
            decoded: s.decoded,
            levels: s.levels,
            exact: s.exact,
            costs: Some(s.costs.chroma()),
            chosen: None,
            paid: Some(0),
            y0: s.y0,
        };
        // Units come in the order of coding: the bits of the coordinates, interleaved.
        let (x, y) = (unit.x % CTB / 4, unit.y % CTB / 4);
        let first = (0..3).fold(0, |a, i| {
            a | (x >> i & 1) << (2 * i) | (y >> i & 1) << (2 * i + 1)
        });
        let mut coded = Coded::new(unit, first);
        self.decode_colour(unit, &mut coded, &mut block);
        (block.paid.unwrap_or(u32::MAX), coded)
    }

    /// The first sample of the chroma of a unit, and the samples of its side.
    fn colour_place(&self, unit: &Unit, s: &Search<'_>) -> (usize, usize) {
        let half = self.half;
        let at = (((unit.y - s.y0) >> half) + 1) * (self.width >> half) + (unit.x >> half);
        (at, 1 << (usize::from(unit.log2) - half))
    }

    /// Copies the chroma of a unit, which smaller units are about to replace.
    fn keep_colour(&self, unit: &Unit, s: &Search<'_>, coded: Coded) -> Colour {
        let (at, n) = self.colour_place(unit, s);
        let mut kept = Colour {
            samples: [[[0; CTB]; CTB]; 2],
            levels: [[[0; 16]; 64]; 2],
            coded,
        };
        for c in 0..2 {
            let lines = s.decoded[c + 1][at..].chunks(self.width >> self.half);
            for (kept, line) in kept.samples[c].iter_mut().zip(lines).take(n) {
                kept[..n].copy_from_slice(&line[..n]);
            }
            let blocks = n * n / 16;
            let from = kept.coded.first >> (2 * self.half);
            kept.levels[c][..blocks].copy_from_slice(&s.levels[c + 1][from..][..blocks]);
        }
        kept
    }

    /// Puts it back.
    fn put_colour(&self, unit: &Unit, s: &mut Search<'_>, kept: &Colour) {
        let (at, n) = self.colour_place(unit, s);
        for c in 0..2 {
            let lines = s.decoded[c + 1][at..].chunks_mut(self.width >> self.half);
            for (kept, line) in kept.samples[c].iter().zip(lines).take(n) {
                line[..n].copy_from_slice(&kept[..n]);
            }
            let blocks = n * n / 16;
            let from = kept.coded.first >> (2 * self.half);
            s.levels[c + 1][from..][..blocks].copy_from_slice(&kept.levels[c][..blocks]);
        }
    }

    /// Tries four transforms in the block at `(x, y)`, just decoded with `mode` and one, whose cost
    /// is `best`. Returns the lower cost, and, if it is that of the four, then
    /// decoded, which 4×4 ones are skipped.
    fn transforms<const N: usize, const B: usize>(
        &self,
        (x, y): (usize, usize),
        mode: u8,
        s: &mut Search<'_>,
        best: u32,
    ) -> (u32, Option<[bool; 4]>) {
        let (n, log2) = (N, N.ilog2() as u8);
        let kept = self.keep_luma::<N, B>((x, y), s);
        let costs = s.neutral();
        let place = s.modes.likely(x, y).iter().position(|&m| m == mode);
        let bits = [5, 1, 2, 2][place.map_or(0, |p| p + 1)];
        let mut cost = bits * LAMBDA
            + costs.bin(ctx::PREV_INTRA_LUMA_PRED_FLAG, place.is_some())
            + costs.bin(ctx::SPLIT_TRANSFORM_FLAG + 5 - usize::from(log2), true);
        let mut skips = [false; 4];
        for (k, skip) in skips.iter_mut().enumerate() {
            let (x, y) = (x + (k & 1) * n / 2, y + (k >> 1) * n / 2);
            let left = best.saturating_sub(cost);
            let part = match log2 {
                5 => self.best::<16, 8>(x, y, s, left, Some(mode)),
                4 => self.best::<8, 4>(x, y, s, left, Some(mode)),
                _ => self.best::<4, 2>(x, y, s, left, Some(mode)),
            };
            cost = cost.saturating_add(part.0);
            *skip = part.2;
            if cost >= best {
                break;
            }
        }
        if cost < best {
            return (cost, Some(skips));
        }
        self.put_luma((x, y), s, &kept);
        s.modes.set(x, y, n, mode);
        (best, None)
    }

    /// The best chroma mode of a block whose luma has `luma`, its `intra_chroma_pred_mode`, and
    /// whether each plane skips the transform, for 4×4 blocks.
    #[inline(never)]
    pub(super) fn chroma_mode<const N: usize, const H: usize>(
        &self,
        costs: &Costs,
        (x, y): (usize, usize),
        luma: u8,
        block: &mut Block<'_>,
    ) -> ChromaMode {
        let log2 = N.ilog2() as u8;
        let refs = [1, 2].map(|c| self.references::<N>((c, x, y), block));
        let mut best = (u32::MAX, (luma, 4, [false; 2]));
        let mut levels = [[0; 16]; 64];
        for (index, mode) in [(4, luma), (0, 0), (1, 26), (2, 10), (3, 1)] {
            // The mode of luma has its own index: 34 takes its place.
            let mode = if index < 4 && mode == luma { 34 } else { mode };
            let model = ctx::INTRA_CHROMA_PRED_MODE;
            let mut cost = costs.bin(model, index < 4);
            if index < 4 {
                cost += 2 * costs.lambda;
            }
            if cost >= best.0 {
                continue;
            }
            let scan = self.chroma_scan(mode, log2);
            let mut skips = [false; 2];
            for (c, refs) in [1, 2].into_iter().zip(&refs) {
                let quantizer = block.quantizers[c][usize::from(log2) - 2];
                let (_, r) = self.difference::<N>((c, x, y, mode), refs);
                let mut least = best.0.saturating_sub(cost);
                let mut paid = u32::MAX;
                for skip in [false, true] {
                    let mut flag = 0;
                    let coefficients = if !skip {
                        self.transform::<N, H>(false, &r)
                    } else if N == 4 {
                        r.map(|row| row.map(|v| v << (15 - self.bit_depth - log2)))
                    } else {
                        break;
                    };
                    if N == 4 {
                        flag = costs.bin(ctx::TRANSFORM_SKIP_FLAG_CHROMA, skip);
                    }
                    let (levels, exact) =
                        (&mut levels[..N * N / 16], &mut block.exact[..N * N / 16]);
                    let limit = least.saturating_sub(flag);
                    let chosen = costs.choose(
                        &coefficients,
                        &quantizer,
                        (c, scan, skip),
                        levels,
                        exact,
                        limit,
                    );
                    if let Some(chosen) = chosen {
                        paid = chosen + flag;
                        least = paid;
                        skips[c - 1] = skip;
                    }
                }
                cost = cost.saturating_add(paid);
                if cost >= best.0 {
                    break;
                }
            }
            if cost < best.0 {
                best = (cost, (mode, index, skips));
            }
        }
        best.1
    }

    /// The best mode of a block, by its errors and bits, its cost, and whether it skips the
    /// transform. Decodes it, if its cost is below `limit`; else the cost is `u32::MAX`.
    #[inline(never)]
    fn best<const N: usize, const H: usize>(
        &self,
        x: usize,
        y: usize,
        s: &mut Search<'_>,
        limit: u32,
        // The mode, when it is known and paid for.
        only: Option<u8>,
    ) -> (u32, u8, bool) {
        let log2 = N.ilog2() as u8;
        // Errors count `weight` times: the search below leaves it out of costs and limits.
        let (costs, weight) = s.costs.of(x, y, N);
        let limit = if limit == u32::MAX {
            limit
        } else {
            ((u64::from(limit) << 8) / u64::from(weight)).min(u64::from(u32::MAX - 1)) as u32
        };
        let quantizer = s.quantizers[0][usize::from(log2) - 2];
        let at = (y - s.y0 + 1) * self.width + x;
        let mut sharp = Refs::EMPTY;
        let around = Around::new(x, y, N, self.width);
        sharp.read(&s.decoded[0], self.width, at, N, around, self.bit_depth);
        let mut smoothed = Refs::EMPTY;
        if N < 32 || !sharp.strong(self.bit_depth, &mut smoothed) {
            sharp.smooth(N, &mut smoothed);
        }
        let samples = &self.src[0].samples[self.src[0].at(x, y)..];
        let mut source = [[0i16; N]; N];
        let mut turned = [[0i16; N]; N];
        for j in 0..N {
            for i in 0..N {
                let v = samples[j * self.width + i] as i16;
                (source[j][i], turned[i][j]) = (v, v);
            }
        }
        let max = (1 << self.bit_depth) - 1;
        // Every mode is exact in a flat block with nothing else around it.
        let v = source[0][0];
        let exactly = |r: &[u16; 66]| r[..=2 * N].iter().all(|&r| r as i16 == v);
        let still = exactly(&sharp.top)
            && exactly(&sharp.left)
            && source.as_flattened().iter().all(|&s| s == v);
        let residual = |mode: u8| {
            if still {
                return [[0; N]; N];
            }
            let refs = if smooths(mode, N) { &smoothed } else { &sharp };
            let mut pred = [[0u16; N]; N];
            predict(refs, mode, N < 32, max, &mut pred);
            let mut r = if (2..18).contains(&mode) {
                turned
            } else {
                source
            };
            for (r, &p) in r.as_flattened_mut().iter_mut().zip(pred.as_flattened()) {
                *r -= p as i16;
            }
            r
        };
        let likely = s.modes.likely(x, y);
        let step = (1u32 << (quantizer.shift + FRACTION)) / quantizer.scale;
        let step = step >> (15 - u32::from(self.bit_depth) - u32::from(log2));
        // The best modes by their Hadamard cost.
        let mut ranked = [(u32::MAX, 0u8); FULL];
        let doubtful = N > 4 && s.gain(x, y, log2) > 32;
        let compared = if doubtful {
            self.reach.doubtful
        } else {
            self.reach.modes
        };
        let ranked = &mut ranked[..compared];
        let near = |least: u32| u64::from(least) * u64::from(self.reach.near) / 16;
        let mut seen = 0u64;
        let mut attempt = |mode: u8| {
            if mode > 34 || seen >> mode & 1 != 0 {
                return ranked[0].1;
            }
            seen |= 1 << mode;
            let bits = match likely.iter().position(|&m| m == mode) {
                Some(0) => 2,
                Some(_) => 3,
                None => 6,
            };
            let bits = bits * step * MODE_BIT / 64;
            // From this cost on, the mode is not compared below.
            let last = ranked[ranked.len() - 1].0;
            let enough = near(ranked[0].0).saturating_add(1).min(u64::from(last)) as u32;
            let mut cost = bits;
            if !still {
                cost += hadamard(&residual(mode), self.bit_depth, enough.saturating_sub(bits));
            }
            if cost < enough {
                let mut place = ranked.len() - 1;
                while place > 0 && ranked[place - 1].0 > cost {
                    ranked[place] = ranked[place - 1];
                    place -= 1;
                }
                ranked[place] = (cost, mode);
            }
            ranked[0].1
        };
        let hint = s.hints[y % CTB / 4 * 8 + x % CTB / 4];
        if only.is_none() {
            let angle = direction(&source);
            for mode in [hint, likely[0], 0, 1, angle, 10, 26, likely[1], likely[2]] {
                attempt(mode);
            }
            if let Some(step) = self.reach.step {
                for mode in (2..35).step_by(step) {
                    attempt(mode);
                }
            }
            for step in [2, 1] {
                let best = attempt(0);
                if best > 1 {
                    attempt((best - step).max(2));
                    attempt((best + step).min(34));
                }
            }
        }
        if let Some(mode) = only {
            ranked[0] = (0, mode);
        }
        let mut best = (limit, 0, false);
        let mut found = false;
        // Levels and magnitudes, as 4×4 blocks.
        let mut chosen = ([[0; N]; N], [[0i16; N]; N], [[0u16; N]; N]);
        let (mut levels, mut exact) = ([[0i16; N]; N], [[0u16; N]; N]);
        let levels = levels.as_flattened_mut().as_chunks_mut::<16>().0;
        let exact = exact.as_flattened_mut().as_chunks_mut::<16>().0;
        let far = near(ranked[0].0);
        for &(cost, mode) in &*ranked {
            if cost == u32::MAX || u64::from(cost) > far {
                break;
            }
            let place = likely.iter().position(|&m| m == mode);
            let bits = match place {
                Some(0) => 1,
                Some(_) => 2,
                None => 5,
            };
            let model = ctx::PREV_INTRA_LUMA_PRED_FLAG;
            let header = if only.is_some() {
                0
            } else {
                bits * costs.lambda + costs.bin(model, place.is_some())
            };
            if header >= best.0 {
                continue;
            }
            let r = residual(mode);
            let flip = (2..18).contains(&mode);
            let mut wide = [[0i32; N]; N];
            for j in 0..N {
                for i in 0..N {
                    wide[j][i] = i32::from(if flip { r[i][j] } else { r[j][i] });
                }
            }
            let scan = scan_of(mode, log2);
            for skip in [false, true] {
                if skip && N > 4 {
                    break;
                }
                let c = if skip {
                    wide.map(|row| row.map(|v| v << (15 - self.bit_depth - log2)))
                } else {
                    self.transform::<N, H>(true, &wide)
                };
                let mut header = header;
                if N == 4 {
                    header += costs.bin(ctx::TRANSFORM_SKIP_FLAG_LUMA, skip);
                }
                let limit = best.0.saturating_sub(header);
                let cost = costs.choose(&c, &quantizer, (0, scan, skip), levels, exact, limit);
                if let Some(cost) = cost {
                    let cost = cost + header;
                    found = true;
                    best = (cost, mode, skip);
                    chosen.0 = c;
                    (chosen.1.as_flattened_mut()).copy_from_slice(levels.as_flattened());
                    (chosen.2.as_flattened_mut()).copy_from_slice(exact.as_flattened());
                }
            }
        }
        if !found {
            return (u32::MAX, 0, false);
        }
        let (coefficients, levels, exact) = &mut chosen;
        let levels = levels.as_flattened_mut().as_chunks_mut::<16>().0;
        let exact = exact.as_flattened().as_chunks::<16>().0;
        hide_signs(coefficients, scan_of(best.1, log2), levels, exact);
        // Black and white blocks: a level too many is clipped to the exact value, where one too few
        // leaves an error that the blocks around would copy.
        let v = i32::from(source[0][0]);
        if self.thorough
            && (v == 0 || v == i32::from(max))
            && levels[0][0] != 0
            && source.as_flattened().iter().all(|&s| i32::from(s) == v)
            && levels.as_flattened().iter().filter(|&&l| l != 0).count() == 1
            && quantizer.restore(levels[0][0]).abs() < coefficients[0][0].abs()
        {
            levels[0][0] = levels[0][0].saturating_add(levels[0][0].signum());
        }
        let place = y % CTB / 4 * 8 + x % CTB / 4;
        for (line, coded) in levels.chunks(N / 4).zip(s.coded[place..].chunks_mut(8)) {
            coded[..N / 4].copy_from_slice(line);
        }
        let refs = if smooths(best.1, N) {
            &smoothed
        } else {
            &sharp
        };
        let pred = self.predicted::<N>(0, refs, best.1);
        let r = self.restore::<N, H>(true, best.2, &from_blocks(levels), &quantizer);
        for (j, (r, p)) in r.iter().zip(&pred).enumerate() {
            let row = &mut s.decoded[0][at + j * self.width..][..N];
            for ((d, &r), &p) in row.iter_mut().zip(r).zip(p) {
                *d = (i32::from(p) + r).clamp(0, i32::from(max)) as u16;
            }
        }
        s.modes.set(x, y, N, best.1);
        let cost = (u64::from(best.0) * u64::from(weight)) >> 8;
        (cost.min(u64::from(u32::MAX - 1)) as u32, best.1, best.2)
    }
}

/// The Hadamard cost of a residual, or a part of it that already reaches `limit`.
#[inline(always)]
pub(super) fn hadamard<const N: usize>(r: &[[i16; N]; N], bit_depth: u8, limit: u32) -> u32 {
    let deeper = bit_depth - 8;
    if N == 4 {
        return satd4(r);
    }
    let mut cost = 0;
    let (mut block, mut buffer) = ([0; 64], [0; 64]);
    for rows in r.chunks_exact(8) {
        for i in (0..N).step_by(8) {
            for (b, r) in block.chunks_exact_mut(8).zip(rows) {
                for (b, r) in b.iter_mut().zip(&r[i..i + 8]) {
                    *b = r >> deeper;
                }
            }
            cost += satd8(&mut block, &mut buffer) << deeper;
            if cost >= limit {
                return cost;
            }
        }
    }
    cost
}

/// Sum of absolute Hadamard-transformed differences of a 4×4 block, on the scale of a sum of
/// absolute differences.
#[inline(always)]
fn satd4<const N: usize>(r: &[[i16; N]; N]) -> u32 {
    let mut m = [[0i32; 4]; 4];
    for (m, r) in m.iter_mut().zip(r) {
        for (m, &r) in m.iter_mut().zip(r) {
            *m = i32::from(r);
        }
    }
    let [a, b, c, d] = m;
    for i in 0..4 {
        let (p, q, r, s) = (a[i] + b[i], a[i] - b[i], c[i] + d[i], c[i] - d[i]);
        m[i] = [p + r, q + s, p - r, q - s];
    }
    // The last of the four steps and the sum: |a + b| + |a - b| is twice the larger of |a| and |b|.
    let [a, b, c, d] = m;
    let mut sum = 0;
    for i in 0..4 {
        let (p, q, r, s) = (a[i] + b[i], a[i] - b[i], c[i] + d[i], c[i] - d[i]);
        sum += p.unsigned_abs().max(r.unsigned_abs()) + q.unsigned_abs().max(s.unsigned_abs());
    }
    (sum + 1) >> 1
}

/// Bits of `coeff_abs_level_remaining`.
#[inline(always)]
fn remaining(value: u32, rice: u32) -> u32 {
    let quotient = value >> rice;
    if quotient < 4 {
        quotient + 1 + rice
    } else {
        let extra = (quotient - 2).ilog2();
        4 + 2 * extra + rice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mean of a block counts more than its finest details, in every size.
    #[test]
    fn errors_count_less_in_finer_details() {
        for all in [&LUMA_WEIGHTS, &CHROMA_WEIGHTS] {
            for (size, weights) in all.iter().enumerate() {
                let n = 4 << size;
                let last = weights[n * n / 16 - 1];
                assert_eq!(weights[0][0], 332);
                assert!((51..=100).contains(&last[15]), "{n}: {}", last[15]);
                assert!(last[15] <= last[0] && weights[0][15] <= weights[0][1]);
            }
        }
    }

    /// A limit only stops blocks that would reach it, whatever their size and levels.
    #[test]
    fn a_limit_keeps_the_costs_below_it() {
        let rates = AllRates::new(true);
        let mut seed = 7u32;
        let mut random = |below: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % below
        };
        for round in 0..4000 {
            let models: [u8; 256] = std::array::from_fn(|_| random(124) as u8);
            let mut costs = Costs::EMPTY;
            costs.update(&rates.luma[round % WEIGHTS.len()], &models);
            let log2_blocks = (round % 4) as u8;
            let blocks = 1 << (2 * log2_blocks);
            // From blocks with a level here and there to full ones.
            let (often, high) = (1 + random(40), 40 + random(400));
            let exact: Vec<[u16; 16]> = (0..blocks)
                .map(|_| {
                    std::array::from_fn(|_| {
                        let high = if random(often) == 0 { high } else { 30 };
                        random(high) as u16
                    })
                })
                .collect();
            let (mut all, mut some) = (vec![[0; 16]; blocks], vec![[0; 16]; blocks]);
            let quantize = |levels: &mut Vec<[i16; 16]>, limit| {
                let block = (&exact[..], &LUMA_WEIGHTS[usize::from(log2_blocks)]);
                costs.quantize(block, log2_blocks, true, ScanType::Diagonal, levels, limit)
            };
            let cost = quantize(&mut all, u32::MAX).expect("no limit");
            assert_eq!(quantize(&mut some, cost + 1), Some(cost));
            assert_eq!(some, all);
        }
    }
}
