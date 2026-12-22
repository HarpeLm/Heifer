//! Quantizer steps, forward transforms and rate-distortion optimized quantization.

use heifer_webp_dec::vp8::tables::{AC_QUANT, DC_QUANT, ZIGZAG};

use super::tokens::{AFTER_ZERO, LevelCosts, MAX_LEVEL, TypeCosts, extra_cost};

/// Offsets of the quantizer indices of each kind of coefficient from the picture's (§9.6).
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexDeltas {
    /// Second-order AC.
    pub y2_ac: i32,
    /// Chroma DC. The others are 0: nothing better was found.
    pub uv_dc: i32,
}

/// DC and AC steps of one kind of block.
#[derive(Debug, Clone, Copy)]
pub struct Steps {
    pub step: [i32; 2],
    pub step_f: [f32; 2],
    pub inverse: [f32; 2],
}

impl Steps {
    fn new(dc: i32, ac: i32) -> Self {
        let step = [dc, ac];
        Self {
            step,
            step_f: step.map(|v| v as f32),
            inverse: step.map(|v| 1.0 / v as f32),
        }
    }
}

/// Every step of a quantizer index (§14.1).
#[derive(Debug, Clone, Copy)]
pub struct Quantizer {
    pub y1: Steps,
    pub y2: Steps,
    pub uv: Steps,
}

impl Quantizer {
    pub fn new(index: i32, deltas: &IndexDeltas) -> Self {
        let dc = |delta: i32| i32::from(DC_QUANT[(index + delta).clamp(0, 127) as usize]);
        let ac = |delta: i32| i32::from(AC_QUANT[(index + delta).clamp(0, 127) as usize]);
        Self {
            y1: Steps::new(dc(0), ac(0)),
            y2: Steps::new(dc(0) * 2, (ac(deltas.y2_ac) * 155 / 100).max(8)),
            uv: Steps::new(dc(deltas.uv_dc).min(132), ac(0)),
        }
    }
}

/// `N` blocks side by side: `[k][n]` is value `k`, in raster order, of block `n`.
pub type Lanes<const N: usize> = [[i16; N]; 16];

/// Forward DCT of `N` blocks: the inverse of the decoder's, whose coefficients are twice those of
/// an orthonormal transform. The input must be within ±255.
///
/// The input is transposed: `[4 * x + y]` is the value of column `x` and row `y`.
#[inline(always)]
pub fn fdct<const N: usize>(x: &mut Lanes<N>) {
    // One-dimensional transforms along the first index of `[4][4][N]`, as single loops long
    // enough to be vectorized.
    #[inline(always)]
    fn pass<const N: usize>(x: &mut Lanes<N>, shift_in: u32, round: i16, shift_out: u32) {
        let (low, high) = x.split_at_mut(8);
        let (x0, x1) = low.split_at_mut(4);
        let (x2, x3) = high.split_at_mut(4);
        let rows = x0
            .as_flattened_mut()
            .iter_mut()
            .zip(x1.as_flattened_mut())
            .zip(x2.as_flattened_mut())
            .zip(x3.as_flattened_mut());
        // cos(π/8)·√2 = 1 + 20091/65536 and sin(π/8)·√2 = 1 - 30068/65536.
        let cos = |v: i16| v + ((i32::from(v) * 20091) >> 16) as i16;
        let sin = |v: i16| v + ((i32::from(v) * -30068) >> 16) as i16;
        for (((x0, x1), x2), x3) in rows {
            let [i0, i1, i2, i3] = [*x0, *x1, *x2, *x3].map(|v| v << shift_in);
            let (a, b, c, d) = (i0 + i3, i1 + i2, i1 - i2, i0 - i3);
            *x0 = (a + b + round) >> shift_out;
            *x1 = (cos(d) + sin(c) + round) >> shift_out;
            *x2 = (a - b + round) >> shift_out;
            *x3 = (sin(d) - cos(c) + round) >> shift_out;
        }
    }
    // Three more bits of precision between the passes: 255 * 8 * 16 still fits.
    pass(x, 3, 0, 0);
    *x = std::array::from_fn(|k| x[k % 4 * 4 + k / 4]);
    pass(x, 0, 8, 4);
}

/// Forward Walsh-Hadamard transform of the 16 luma DC coefficients: the inverse of the decoder's.
pub fn fwht(dc: &[i16; 16]) -> [i16; 16] {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let at = |row: usize| i32::from(dc[row * 4 + i]);
        let (a, b) = (at(0) + at(3), at(1) + at(2));
        let (c, d) = (at(1) - at(2), at(0) - at(3));
        tmp[i] = a + b;
        tmp[4 + i] = c + d;
        tmp[8 + i] = a - b;
        tmp[12 + i] = d - c;
    }
    let mut out = [0i16; 16];
    for (row, out) in tmp.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let (a, b) = (row[0] + row[3], row[1] + row[2]);
        let (c, d) = (row[1] - row[2], row[0] - row[3]);
        out[0] = ((a + b + 1) >> 1) as i16;
        out[1] = ((c + d + 1) >> 1) as i16;
        out[2] = ((a - b + 1) >> 1) as i16;
        out[3] = ((d - c + 1) >> 1) as i16;
    }
    out
}

/// A quantized block.
#[derive(Debug, Clone, Copy, Default)]
pub struct Quantized {
    /// Levels in zigzag order.
    pub levels: [i16; 16],
    pub nonzero: bool,
    /// Squared error of the coefficients plus `lambda` times the bits.
    pub cost: f32,
}

/// A level is rounded up from this fraction of a step only: the bits never favour it before.
const UP_FROM: f32 = 0.5;

/// Quantizes a block, whose coefficients `coeffs` gives in zigzag order, to the smallest
/// `error + lambda * bits`: a search over the levels around each coefficient, with the contexts of
/// the tokens.
///
/// The coefficients before `first` are ignored. `ctx` is the context of the first token.
#[inline]
pub fn trellis(
    coeffs: impl Fn(usize) -> i16,
    first: usize,
    ctx: usize,
    steps: &Steps,
    costs: &TypeCosts,
    lambda: f32,
) -> Quantized {
    // Up to there a one costs more than a zero, if only for its sign.
    let zero_below: [f32; 2] =
        std::array::from_fn(|k| 0.5 * (steps.step_f[k] + lambda * steps.inverse[k]));
    let mut value = [0f32; 16];
    let mut energy = 0.0;
    let mut end = first;
    for (n, value) in value.iter_mut().enumerate().skip(first) {
        *value = f32::from(coeffs(n)).abs();
        energy += *value * *value;
        end = if *value > zero_below[usize::from(n > 0)] {
            n + 1
        } else {
            end
        };
    }
    let mut out = Quantized::default();
    if end == first {
        out.cost = energy + lambda * costs.at(first).1[ctx];
        return out;
    }

    // `tail[s]`: the best cost from the next position on, when this one leaves the context `s`.
    // `rest`: the cost of zeros from here on.
    let mut rest = 0.0;
    for v in &value[end..] {
        rest += v * v;
    }
    let mut tail = [f32::INFINITY; 4];
    if end == 16 {
        tail = [0.0; 4];
    } else {
        let stop = costs.at(end).1;
        tail[1] = rest + lambda * stop[1];
        tail[2] = rest + lambda * stop[2];
    }
    const STOP: u16 = u16::MAX;
    let mut choice = [[0u16; 4]; 16];
    for n in (first..end).rev() {
        let k = usize::from(n > 0);
        let v = value[n];
        let (step, scaled) = (steps.step_f[k], v * steps.inverse[k]);
        let (levels, stop) = costs.at(n);
        let zero = v * v + tail[AFTER_ZERO];
        rest += v * v;
        if n > first && v <= zero_below[k] {
            let mut next = [f32::INFINITY; 4];
            next[AFTER_ZERO] = zero + lambda * levels[AFTER_ZERO][0];
            for s in 1..3 {
                let (go, stop) = (zero + lambda * levels[s][0], rest + lambda * stop[s]);
                next[s] = go.min(stop);
                choice[n][s] = if stop < go { STOP } else { 0 };
            }
            tail = next;
            continue;
        }
        let low = (scaled as i32).min(MAX_LEVEL - 1);
        let candidate = |level: i32| {
            let error = v - level as f32 * step;
            let cost = error * error
                + tail[level.min(2) as usize & 3]
                + lambda * extra_cost(level as usize);
            (level as u16, cost)
        };
        // Zero is worth trying against a one only; then the level below, and maybe the one above.
        let up = scaled - low as f32 > UP_FROM;
        let (a, b) = match (low, up) {
            (0, _) => ((0, zero), candidate(1)),
            (1, false) => ((0, zero), candidate(1)),
            (_, false) => (candidate(low), candidate(low)),
            (_, true) => (candidate(low), candidate(low + 1)),
        };
        let mut next = [f32::INFINITY; 4];
        let (from, to) = if n == first {
            (ctx, ctx)
        } else {
            (1, AFTER_ZERO)
        };
        for s in from..=to {
            let level_costs: &LevelCosts = &levels[s & 3];
            let bits = |level: u16| level_costs[usize::from(level).min(level_costs.len() - 1)];
            let (cost_a, cost_b) = (a.1 + lambda * bits(a.0), b.1 + lambda * bits(b.0));
            let (mut best, mut pick) = if cost_b < cost_a {
                (cost_b, b.0)
            } else {
                (cost_a, a.0)
            };
            if s != AFTER_ZERO {
                let cost = rest + lambda * stop[s];
                if cost < best {
                    best = cost;
                    pick = STOP;
                }
            }
            next[s & 3] = best;
            choice[n][s & 3] = pick;
        }
        tail = next;
    }
    out.cost = tail[ctx];
    let mut state = ctx;
    for n in first..end {
        let level = choice[n][state & 3];
        if level == STOP {
            break;
        }
        if level == 0 {
            state = AFTER_ZERO;
            continue;
        }
        state = usize::from(level.min(2));
        out.nonzero = true;
        out.levels[n] = if coeffs(n) < 0 {
            -(level as i16)
        } else {
            level as i16
        };
    }
    out
}

/// Quantizes a block without looking at the bits, for a rough cost of `cost`: levels are rounded
/// down more often than up.
#[inline(always)]
pub fn round(coeffs: impl Fn(usize) -> i16, first: usize, steps: &Steps, cost: f32) -> Quantized {
    const BIAS: f32 = 0.42;
    let mut out = Quantized {
        cost,
        ..Quantized::default()
    };
    let mut any = 0;
    for n in first..16 {
        let c = coeffs(n);
        let v = f32::from(c).abs() * steps.inverse[usize::from(n > 0)];
        let level = ((v + BIAS) as i32).min(MAX_LEVEL) as i16;
        any |= level;
        out.levels[n] = if c < 0 { -level } else { level };
    }
    out.nonzero = any != 0;
    out
}

/// Coefficients, in raster order, that the decoder gets from `levels`.
#[inline]
pub fn dequantize(levels: &[i16; 16], steps: &Steps) -> [i16; 16] {
    let mut out = [0i16; 16];
    for (n, (&level, &at)) in levels.iter().zip(&ZIGZAG).enumerate() {
        out[usize::from(at)] = (i32::from(level) * steps.step[usize::from(n > 0)]) as i16;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_webp_dec::vp8::transform::{idct_add, iwht};

    #[test]
    fn transforms_round_trip() {
        let mut seed = 7u32;
        for round in 0..200 {
            let mut lanes: Lanes<2> = [[0; 2]; 16];
            for row in &mut lanes {
                for v in row {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *v = if round < 4 {
                        [255, -255][(seed >> 31) as usize]
                    } else {
                        (seed >> 24) as i16 - 128
                    };
                }
            }
            let source = lanes;
            lanes = std::array::from_fn(|k| source[k % 4 * 4 + k / 4]);
            fdct(&mut lanes);
            for n in 0..2 {
                let coeffs = std::array::from_fn(|k| lanes[k][n]);
                // Two halves, as a prediction plus a residual cannot span ±255.
                let mut plus = [0u8; 16];
                let mut minus = [255u8; 16];
                idct_add(&coeffs, &mut plus, 0, 4);
                idct_add(&coeffs, &mut minus, 0, 4);
                for k in 0..16 {
                    let v = source[k][n];
                    let got = if v >= 0 {
                        i16::from(plus[k])
                    } else {
                        i16::from(minus[k]) - 255
                    };
                    assert!((got - v).abs() <= 1, "{got} for {v}");
                }
            }
            let dc: [i16; 16] = std::array::from_fn(|k| source[k][0] * 8);
            for (a, b) in iwht(&fwht(&dc)).iter().zip(dc) {
                assert!((a - b).abs() <= 1, "{a} for {b}");
            }
        }
    }
}
