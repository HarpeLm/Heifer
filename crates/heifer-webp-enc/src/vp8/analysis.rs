//! Adaptive quantization: how much the error of each macroblock matters, and the segments that
//! follow from it.

use super::convert::Planes;
use super::macroblock::Planned;
use super::threads::for_each_item;

/// Weight of the squared error of each macroblock, 1 on average.
pub fn error_weights(source: &Planes, threads: usize) -> Vec<f32> {
    let mb_w = source.mb_w;
    let mut weights = vec![0f32; mb_w * source.mb_h];
    let rows = weights
        .chunks_exact_mut(mb_w)
        .zip(source.y.chunks_exact(mb_w * 256));
    for_each_item(rows, threads, |(weights, luma)| {
        for (mb_x, weight) in weights.iter_mut().enumerate() {
            *weight = window_weights(&luma[mb_x * 16..], mb_w * 16).iter().sum();
        }
    });
    let mean = weights.iter().map(|&w| f64::from(w)).sum::<f64>() / weights.len() as f64;
    // Less than what SSIM asks for: the squared error matters too.
    let mut sum = 0.0;
    for w in &mut weights {
        *w = (*w / mean as f32).powf(STRENGTH);
        sum += f64::from(*w);
    }
    let mean = sum / weights.len() as f64;
    for w in &mut weights {
        *w /= mean as f32;
    }
    weights
}

/// How much SSIM loses per squared error in each of the nine 8×8 windows of a macroblock: the
/// same error shows less over texture.
#[inline(always)]
fn window_weights(luma: &[u8], stride: usize) -> [f32; 9] {
    let mut sums = [0u32; 16];
    let mut squares = [0u32; 16];
    for (y, row) in luma.chunks(stride).take(16).enumerate() {
        for (x, px) in row[..16].chunks_exact(4).enumerate() {
            for &v in px {
                sums[y / 4 * 4 + x] += u32::from(v);
                squares[y / 4 * 4 + x] += u32::from(v) * u32::from(v);
            }
        }
    }
    std::array::from_fn(|i| {
        let n = i / 3 * 4 + i % 3;
        let window = |b: &[u32; 16]| (b[n] + b[n + 1] + b[n + 4] + b[n + 5]) as f32;
        let (sum, square) = (window(&sums), window(&squares));
        let variance = (square - sum * sum / 64.0) / 63.0;
        1.0 / (2.0 * variance.max(0.0) + MASKING)
    })
}

/// Variance under which texture hides nothing more. SSIM has 58.5; the balance between it and the
/// squared error is better with more.
const MASKING: f32 = 400.0;

/// From 0, the same quantizer everywhere, to 1.
const STRENGTH: f32 = 0.65;

/// The second segment is close when it is less than this many times further than the first.
const CLOSE: f32 = 4.0;

/// Splits the macroblocks into at most four segments of close `targets` (k-means). Returns the
/// two nearest ones of each and the centres, in increasing order.
pub fn segments(targets: &[f32]) -> (Vec<Planned>, [f32; 4]) {
    const BINS: usize = 256;
    let (low, high) = targets
        .iter()
        .fold((f32::MAX, f32::MIN), |(l, h), &t| (l.min(t), h.max(t)));
    let scale = (BINS - 1) as f32 / (high - low).max(1e-6);
    let bin = |t: f32| ((t - low) * scale) as usize;
    let mut histogram = [0u32; BINS];
    for &t in targets {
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
    let map = targets
        .iter()
        .map(|&t| lookup[bin(t).min(BINS - 1)])
        .collect();
    (map, centres.map(|c| low + c / scale))
}
