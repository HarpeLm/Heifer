//! Coefficient tokens (RFC 6386 §13): their cost in bits, their recording while the picture is
//! analysed, and the choice of the probabilities they are written with.

use std::sync::LazyLock;

use heifer_webp_dec::vp8::tables::{
    COEFF_BANDS, COEFF_UPDATE_PROBS, CoeffProbs, DEFAULT_COEFF_PROBS,
};

use super::bool_enc::BoolEncoder;

/// Kinds of 4×4 block, in the order of the probability tables (§13.3).
pub const Y_AFTER_Y2: usize = 0;
pub const Y2: usize = 1;
pub const CHROMA: usize = 2;
pub const Y_WITH_DC: usize = 3;

/// Largest level a token can carry.
pub const MAX_LEVEL: i32 = 2047;

/// Fixed probabilities of the extra bits of token categories 1 to 6, and their first level.
const CATEGORIES: [(i32, &[u8]); 6] = [
    (5, &[159]),
    (7, &[165, 145]),
    (11, &[173, 148, 140]),
    (19, &[176, 155, 140, 135]),
    (35, &[180, 157, 141, 134, 130]),
    (67, &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129]),
];

/// Cost of a `false` of each probability, in 1/256 bit. The cost of a `true` is that of `256 - p`.
static BIT_COST: LazyLock<[u16; 257]> = LazyLock::new(|| {
    std::array::from_fn(|p| ((256.0 / p.max(1) as f32).log2() * 256.0).round() as u16)
});

/// Cost of `bit` at probability `prob`, in 1/256 bit.
#[inline]
pub fn bit_cost(bit: bool, prob: u8) -> u32 {
    let p = usize::from(prob);
    u32::from(BIT_COST[if bit { 256 - p } else { p }])
}

/// Levels from here on share their token; only their extra bits differ.
const SHARED_LEVEL: usize = 67;
const LEVELS: usize = SHARED_LEVEL + 1;

/// Costs of the levels in one band and context, sign and extra bits included below
/// [`SHARED_LEVEL`]; the levels above add [`extra_cost`].
pub type LevelCosts = [f32; LEVELS];

/// Context index of a coefficient that follows a zero: context 0 without an end-of-block check.
pub const AFTER_ZERO: usize = 3;

/// Costs of the coefficients of one block type, by position then context (0 to 2, or
/// [`AFTER_ZERO`]). Costs are in bits.
pub struct TypeCosts {
    levels: [[LevelCosts; 4]; 8],
    /// Cost of ending the block instead of coding this position.
    end: [[f32; 3]; 8],
}

impl TypeCosts {
    #[inline(always)]
    pub fn at(&self, position: usize) -> (&[LevelCosts; 4], &[f32; 3]) {
        let band = usize::from(COEFF_BANDS[position & 15] & 7);
        (&self.levels[band], &self.end[band])
    }
}

/// Costs of the extra bits and sign of the levels from [`SHARED_LEVEL`] on.
#[inline(always)]
pub fn extra_cost(level: usize) -> f32 {
    if level < SHARED_LEVEL {
        return 0.0;
    }
    extra_cost_slow(level)
}

#[cold]
fn extra_cost_slow(level: usize) -> f32 {
    category_cost(CATEGORIES[5], level as i32)
}

fn category_cost((first, probs): (i32, &[u8]), level: i32) -> f32 {
    let bits = probs.len();
    let sum: u32 = probs
        .iter()
        .enumerate()
        .map(|(i, &p)| bit_cost((level - first) >> (bits - 1 - i) & 1 != 0, p))
        .sum();
    sum as f32 / 256.0
}

/// Token costs for one set of probabilities.
pub struct TokenCosts(pub [TypeCosts; 4]);

impl TokenCosts {
    pub fn new(probs: &CoeffProbs) -> Self {
        Self(std::array::from_fn(|t| TypeCosts {
            levels: std::array::from_fn(|b| {
                std::array::from_fn(|c| {
                    let p = &probs[t][b][if c == AFTER_ZERO { 0 } else { c }];
                    let check = if c == AFTER_ZERO {
                        0
                    } else {
                        bit_cost(true, p[0])
                    };
                    std::array::from_fn(|level| {
                        let (extra, bits) = level_bits(level as i32, p);
                        (check + bits) as f32 / 256.0 + extra
                    })
                })
            }),
            end: std::array::from_fn(|b| {
                std::array::from_fn(|c| bit_cost(false, probs[t][b][c][0]) as f32 / 256.0)
            }),
        }))
    }
}

/// Cost of the tree nodes of `level` after the end-of-block check, and of its sign and extra bits.
fn level_bits(level: i32, p: &[u8; 11]) -> (f32, u32) {
    let mut bits = 0;
    let mut extra = 0.0;
    walk_level(level, |node, bit| bits += bit_cost(bit, p[node]));
    if level > 0 {
        extra += 1.0;
    }
    if level >= 5 && level < SHARED_LEVEL as i32 {
        extra += category_cost(CATEGORIES[category(level)], level);
    }
    if level == SHARED_LEVEL as i32 {
        // The extra bits come from `extra_cost`.
        extra = 1.0;
    }
    (extra, bits)
}

#[inline]
fn category(level: i32) -> usize {
    match level {
        ..=6 => 0,
        7..=10 => 1,
        11..=18 => 2,
        19..=34 => 3,
        35..=66 => 4,
        _ => 5,
    }
}

/// Calls `f` with each tree node (index of its probability) and bit of `level` (§13.2), after the
/// end-of-block check.
#[inline(always)]
fn walk_level(level: i32, mut f: impl FnMut(usize, bool)) {
    f(1, level != 0);
    if level == 0 {
        return;
    }
    f(2, level > 1);
    if level == 1 {
        return;
    }
    f(3, level > 4);
    if level <= 4 {
        f(4, level > 2);
        if level > 2 {
            f(5, level > 3);
        }
        return;
    }
    let category = category(level);
    f(6, category > 1);
    if category <= 1 {
        f(7, category == 1);
    } else {
        f(8, category > 3);
        f(9 + usize::from(category > 3), category & 1 == 1);
    }
}

/// Token codes: twice an index into the 1056 adaptive probabilities, or beyond them a fixed
/// probability, plus the bit.
const FIXED: usize = 4 * 8 * 3 * 11;
const CODES: usize = 4096;

/// Tokens of one macroblock row, in coding order.
#[derive(Default)]
pub struct TokenBuffer(Vec<u16>);

impl TokenBuffer {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Records the levels of a block, in zigzag order from `first`.
    #[inline]
    pub fn block(&mut self, block_type: usize, ctx: usize, first: usize, levels: &[i16; 16]) {
        let end = levels.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
        let base = |position: usize, ctx: usize| {
            ((block_type * 8 + usize::from(COEFF_BANDS[position & 15])) * 3 + ctx) * 11
        };
        let out = &mut self.0;
        let mut push = |index: usize, bit: bool| out.push((index * 2 + usize::from(bit)) as u16);
        let mut node = base(first, ctx);
        if end <= first {
            push(node, false);
            return;
        }
        let mut check_end = true;
        for (position, &value) in levels.iter().enumerate().take(end).skip(first) {
            if check_end {
                push(node, true);
            }
            let level = i32::from(value).abs();
            walk_level(level, |n, bit| push(node + n, bit));
            if level >= 5 {
                let (first, probs) = CATEGORIES[category(level)];
                for (i, &p) in probs.iter().enumerate() {
                    let bit = (level - first) >> (probs.len() - 1 - i) & 1 != 0;
                    push(FIXED + usize::from(p), bit);
                }
            }
            if level != 0 {
                push(FIXED + 128, value < 0);
            }
            check_end = level != 0;
            if position < 15 {
                node = base(position + 1, level.min(2) as usize);
            }
        }
        if end < 16 {
            push(node, false);
        }
    }

    pub fn count(&self, stats: &mut TokenStats) {
        for &token in &self.0 {
            stats.0[usize::from(token) & (CODES - 1)] += 1;
        }
    }

    pub fn write(&self, probs: &[u8; CODES / 2], w: &mut BoolEncoder) {
        for &token in &self.0 {
            w.put(
                token & 1 != 0,
                probs[usize::from(token >> 1) & (CODES / 2 - 1)],
            );
        }
    }
}

/// How many times each token code is used.
pub struct TokenStats([u32; CODES]);

impl TokenStats {
    pub const fn new() -> Self {
        Self([0; CODES])
    }

    /// The probabilities to write these tokens with: the defaults of §13.5, but where an update
    /// costs less than it saves.
    pub fn best_probs(&self) -> CoeffProbs {
        let mut probs = DEFAULT_COEFF_PROBS;
        let updates = flat(&COEFF_UPDATE_PROBS);
        for ((i, p), &update) in flat_mut(&mut probs).iter_mut().enumerate().zip(updates) {
            let [zeros, ones] = [self.0[2 * i], self.0[2 * i + 1]].map(u64::from);
            if zeros + ones == 0 {
                continue;
            }
            let new = ((zeros * 256 + (zeros + ones) / 2) / (zeros + ones)).clamp(1, 255) as u8;
            let cost =
                |p| zeros * u64::from(bit_cost(false, p)) + ones * u64::from(bit_cost(true, p));
            let update_cost =
                8 * 256 + u64::from(bit_cost(true, update)) - u64::from(bit_cost(false, update));
            if cost(new) + update_cost < cost(*p) {
                *p = new;
            }
        }
        probs
    }

    /// Estimates of the probabilities from few tokens: the defaults count for some more.
    pub fn estimated_probs(&self) -> CoeffProbs {
        const WEIGHT: f32 = 20.0;
        let mut probs = DEFAULT_COEFF_PROBS;
        for (i, p) in flat_mut(&mut probs).iter_mut().enumerate() {
            let [zeros, ones] = [self.0[2 * i], self.0[2 * i + 1]].map(|n| n as f32);
            let zeros_and_default = zeros * 256.0 + WEIGHT * f32::from(*p);
            *p = (zeros_and_default / (zeros + ones + WEIGHT))
                .round()
                .clamp(1.0, 255.0) as u8;
        }
        probs
    }
}

/// The probabilities as a list, in the order of the header and of the token codes.
pub fn flat(probs: &CoeffProbs) -> &[u8] {
    probs.as_flattened().as_flattened().as_flattened()
}

fn flat_mut(probs: &mut CoeffProbs) -> &mut [u8] {
    probs
        .as_flattened_mut()
        .as_flattened_mut()
        .as_flattened_mut()
}

/// Probability of each token code's bit, for [`TokenBuffer::write`].
pub fn code_probs(probs: &CoeffProbs) -> [u8; CODES / 2] {
    let adaptive = flat(probs);
    std::array::from_fn(|i| {
        adaptive
            .get(i)
            .copied()
            .unwrap_or(i.wrapping_sub(FIXED).min(255) as u8)
            .max(1)
    })
}
