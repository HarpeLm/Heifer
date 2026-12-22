//! Adaptive quantization: how much the error of each macroblock matters, and the segments that
//! follow from it.

use super::convert::Planes;
use super::macroblock::Planned;
use super::threads::for_each_item;

/// How much the error of each macroblock matters.
pub struct Weights {
    /// Weight of the squared error of each macroblock, 1 on average among the visible ones, and 0
    /// for those nobody sees.
    pub error: Vec<f32>,
    /// The visible macroblocks that are not flat: those that take the bits.
    pub textured: Vec<bool>,
    /// From 0, the same quantizer everywhere, to 1.
    pub strength: f32,
}

impl Weights {
    pub fn new(source: &Planes, threads: usize) -> Self {
        let mb_w = source.mb_w;
        let mut windows = vec![(0f32, 0f32); mb_w * source.mb_h];
        let rows = windows
            .chunks_exact_mut(mb_w)
            .zip(source.y.chunks_exact(mb_w * 256));
        for_each_item(rows, threads, |(out, luma)| {
            for (mb_x, out) in out.iter_mut().enumerate() {
                *out = window_weights(&luma[mb_x * 16..], mb_w * 16);
            }
        });
        let visible = || {
            windows
                .iter()
                .zip(&source.coverage)
                .filter(|(_, c)| **c > 0.0)
        };
        let count = visible().count().max(1) as f64;
        let textured = visible().filter(|((_, v), _)| *v > FLAT).count();
        let hard = visible().filter(|((_, v), _)| *v > HARD).count();
        let hard = (2.0 * hard as f32 / textured.max(1) as f32).min(1.0);
        let strength = STRENGTH + (HARD_STRENGTH - STRENGTH) * hard;

        let mean = visible().map(|((w, _), _)| f64::from(*w)).sum::<f64>() / count;
        let weight = |w: f32| (w / mean as f32).powf(strength);
        let mean = visible()
            .map(|((w, _), _)| f64::from(weight(*w)))
            .sum::<f64>()
            / count;
        let error = windows
            .iter()
            .zip(&source.coverage)
            .map(|((w, _), c)| weight(*w) * c / mean as f32)
            .collect();
        Self {
            error,
            textured: windows
                .iter()
                .zip(&source.coverage)
                .map(|((_, v), c)| *c > 0.0 && *v > FLAT)
                .collect(),
            strength,
        }
    }
}

/// Largest variance in a window of a flat macroblock.
const FLAT: f32 = 2.0;

/// Variance of the edges of text and line art. Those hide less than texture, and take most of the
/// bits: with coarser steps there, the squared error grows more than SSIM gains.
const HARD: f32 = 2500.0;
/// [`Weights::strength`] where at least half of the macroblocks are so.
const HARD_STRENGTH: f32 = 0.3;

/// How much SSIM loses per squared error in the nine 8×8 windows of a macroblock: the same error
/// shows less over texture, and more in the dark. Then the largest variance of a window.
#[inline(always)]
fn window_weights(luma: &[u8], stride: usize) -> (f32, f32) {
    // Of each 4×4 block.
    let mut sums = [0u32; 16];
    let mut squares = [0u32; 16];
    let rows = sums.chunks_exact_mut(4).zip(squares.chunks_exact_mut(4));
    for ((sums, squares), lines) in rows.zip(luma.chunks(stride * 4)) {
        // By columns first, for vector instructions.
        let mut columns = ([0u16; 16], [0u32; 16]);
        for line in lines.chunks(stride) {
            for ((sum, square), &v) in columns.0.iter_mut().zip(&mut columns.1).zip(&line[..16]) {
                *sum += u16::from(v);
                *square += u32::from(u16::from(v) * u16::from(v));
            }
        }
        for x in 0..16 {
            sums[x / 4] += u32::from(columns.0[x]);
            squares[x / 4] += columns.1[x];
        }
    }
    let (mut weight, mut largest) = (0.0, 0f32);
    for i in 0..9 {
        let n = i / 3 * 4 + i % 3;
        let window = |b: &[u32; 16]| (b[n] + b[n + 1] + b[n + 4] + b[n + 5]) as f32;
        let (sum, square) = (window(&sums), window(&squares));
        let variance = ((square - sum * sum / 64.0) / 63.0).max(0.0);
        let mean = (sum / 64.0 - 16.0).max(0.0);
        weight += 1.0 / (2.0 * variance + MASKING) + 0.5 / (2.0 * mean * mean + MASKING);
        largest = largest.max(variance);
    }
    (weight, largest)
}

/// Variance, or squared brightness, under which nothing changes any more. SSIM has 58.5 and 6.5; the
/// balance between it and the squared error is better with more.
const MASKING: f32 = 400.0;

/// [`Weights::strength`] of pictures without hard edges. Less than what SSIM asks for: the squared
/// error matters too.
const STRENGTH: f32 = 0.65;

/// The second segment is close when it is less than this many times further than the first.
const CLOSE: f32 = 4.0;

/// Splits the macroblocks into at most four segments of close `targets` (k-means). Returns the
/// two nearest ones of each and the centres, in increasing order. Those with no `coverage` do not count,
/// and get the segment that costs the fewest bits.
pub fn segments(targets: &[f32], coverage: &[f32]) -> (Vec<Planned>, [f32; 4]) {
    const BINS: usize = 256;
    let visible = || {
        targets
            .iter()
            .zip(coverage)
            .filter(|&(_, &c)| c > 0.0)
            .map(|(&t, _)| t)
    };
    let (low, high) = visible().fold((f32::MAX, f32::MIN), |(l, h), t| (l.min(t), h.max(t)));
    let scale = (BINS - 1) as f32 / (high - low).max(1e-6);
    let bin = |t: f32| ((t - low) * scale) as usize;
    let mut histogram = [0u32; BINS];
    for t in visible() {
        histogram[bin(t).min(BINS - 1)] += 1;
    }
    let mut centres: [f32; 4] = std::array::from_fn(|i| (i as f32 + 0.5) * BINS as f32 / 4.0);
    let nearest = |centres: &[f32; 4], v: f32| {
        let mut best = 0;
        for i in 1..4 {
            if (centres[i] - v).abs() < (centres[best] - v).abs() {
                best = i;
            }
        }
        best
    };
    for _ in 0..12 {
        let mut sums = [(0f32, 0f32); 4];
        for (i, &n) in histogram.iter().enumerate() {
            let s = &mut sums[nearest(&centres, i as f32)];
            s.0 += n as f32 * i as f32;
            s.1 += n as f32;
        }
        for (c, (sum, n)) in centres.iter_mut().zip(sums) {
            if n > 0.0 {
                *c = sum / n;
            }
        }
    }
    let lookup: [Planned; BINS] = std::array::from_fn(|i| {
        let first = nearest(&centres, i as f32);
        let mut others = centres;
        others[first] = f32::INFINITY;
        let second = nearest(&others, i as f32);
        let distance = |s: usize| (centres[s] - i as f32).abs();
        Planned {
            segment: first as u8,
            second: second as u8,
            close: distance(second) < CLOSE * distance(first),
        }
    });
    let mut counts = [0; 4];
    for (n, planned) in histogram.iter().zip(&lookup) {
        counts[usize::from(planned.segment)] += n;
    }
    let most = (0..4).max_by_key(|&s| counts[s]).unwrap_or(0) as u8;
    let hidden = Planned {
        segment: most,
        second: most,
        close: false,
    };
    let map = targets
        .iter()
        .zip(coverage)
        .map(|(&t, &c)| {
            if c > 0.0 {
                lookup[bin(t).min(BINS - 1)]
            } else {
                hidden
            }
        })
        .collect();
    (map, centres.map(|c| low + c / scale))
}
