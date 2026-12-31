//! Inter prediction in 16 bits, for samples of at most 12 bits.
//!
//! The predictions of the spec can go just above what 16 bits hold: they are kept less [`CENTRE`].
//! The taps of a filter have a sum of 64, so that the second filter keeps this as it is.

use crate::inter::{Fraction, Prediction, Weight};
use crate::recon::PlaneSample;

/// What predictions are less than those of the spec, the middle of their 14 bits.
const CENTRE: i32 = 1 << 13;

/// Filters the rows of a block of `W` columns: tap `t` of a value is `t * step` further in `src`.
#[inline(always)]
fn columns<const TAPS: usize, const W: usize, S: Copy>(
    src: &[S],
    stride: usize,
    step: usize,
    out: &mut [i16],
    out_stride: usize,
    h: usize,
    value: &impl Fn([S; TAPS]) -> i16,
) {
    for y in 0..h {
        let taps: [&[S; W]; TAPS] = std::array::from_fn(|t| {
            let row = &src[y * stride + t * step..];
            row.first_chunk().expect("the block has all its samples")
        });
        let out: &mut [i16; W] = out[y * out_stride..]
            .first_chunk_mut()
            .expect("the block has all its values");
        for x in 0..W {
            out[x] = value(std::array::from_fn(|t| taps[t][x]));
        }
    }
}

/// Filters a block, in strips whose width the compiler knows.
#[inline(always)]
fn block<const TAPS: usize, S: Copy>(
    src: &[S],
    stride: usize,
    step: usize,
    out: &mut [i16],
    (w, h): (usize, usize),
    value: impl Fn([S; TAPS]) -> i16,
) {
    let mut x = 0;
    while x < w {
        let (src, out) = (&src[x..], &mut out[x..]);
        x += match w - x {
            16.. => {
                columns::<TAPS, 16, S>(src, stride, step, out, w, h, &value);
                16
            }
            8.. => {
                columns::<TAPS, 8, S>(src, stride, step, out, w, h, &value);
                8
            }
            4.. => {
                columns::<TAPS, 4, S>(src, stride, step, out, w, h, &value);
                4
            }
            _ => {
                columns::<TAPS, 1, S>(src, stride, step, out, w, h, &value);
                1
            }
        };
    }
}

/// Filters samples.
#[inline]
fn samples<const TAPS: usize, T: PlaneSample>(
    src: &[T],
    stride: usize,
    step: usize,
    taps: [i16; TAPS],
    bit_depth: u8,
    out: &mut [i16],
    size: (usize, usize),
) {
    if bit_depth == 8 {
        // The sum fits in 16 bits, whatever its parts do.
        block(src, stride, step, out, size, |s: [T; TAPS]| {
            let mut sum = -CENTRE as i16;
            for t in 0..TAPS {
                sum = sum.wrapping_add(taps[t].wrapping_mul(s[t].to_i32() as i16));
            }
            sum
        });
    } else {
        let shift = bit_depth - 8;
        block(src, stride, step, out, size, |s: [T; TAPS]| {
            let mut sum = 0;
            for t in 0..TAPS {
                sum += i32::from(taps[t]) * i32::from(s[t].to_i32() as i16);
            }
            ((sum >> shift) - CENTRE) as i16
        });
    }
}

impl Prediction for i16 {
    #[inline]
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        src: &[T],
        stride: usize,
        Fraction {
            fx,
            fy,
            w,
            h,
            bit_depth,
        }: Fraction,
        filters: &[[i32; TAPS]],
        rows: &mut [i16],
        out: &mut [i16],
    ) {
        let b = TAPS / 2 - 1;
        let (cx, cy) = (filters[fx].map(|c| c as i16), filters[fy].map(|c| c as i16));
        match (fx, fy) {
            (0, 0) => {
                let shift = 14 - bit_depth;
                block(
                    &src[b * stride + b..],
                    stride,
                    0,
                    out,
                    (w, h),
                    |[v]: [T; 1]| ((v.to_i32() as i16) << shift) - CENTRE as i16,
                );
            }
            (_, 0) => samples(&src[b * stride..], stride, 1, cx, bit_depth, out, (w, h)),
            (0, _) => samples(&src[b..], stride, stride, cy, bit_depth, out, (w, h)),
            _ => {
                // Across the rows that the vertical filter needs, then down.
                samples(src, stride, 1, cx, bit_depth, rows, (w, h + TAPS - 1));
                block(rows, w, w, out, (w, h), |s: [i16; TAPS]| {
                    let mut sum = 0;
                    for t in 0..TAPS {
                        sum += i32::from(cy[t]) * i32::from(s[t]);
                    }
                    (sum >> 6) as i16
                });
            }
        }
    }

    fn weight<T: PlaneSample>(
        dst: &mut [T],
        predictions: [Option<&[i16]>; 2],
        weights: [Option<Weight>; 2],
        bit_depth: u8,
    ) {
        let shift = 14 - i32::from(bit_depth);
        let max = (1i32 << bit_depth) - 1;
        // Sums that go over 16 bits are those of samples over the maximum.
        match (predictions, weights) {
            ([Some(p0), Some(p1)], [Some(w0), Some(w1)]) => {
                let shift = shift + i32::from(w0.log2_denom);
                let offset = (w0.offset + w1.offset + 1) << shift;
                for ((o, &p0), &p1) in dst.iter_mut().zip(p0).zip(p1) {
                    let sum =
                        (i32::from(p0) + CENTRE) * w0.weight + (i32::from(p1) + CENTRE) * w1.weight;
                    *o = T::from_clamped((sum + offset) >> (shift + 1), max);
                }
            }
            ([Some(p0), Some(p1)], _) => {
                let half = (2 * CENTRE + (1 << shift)) as i16;
                for ((o, &p0), &p1) in dst.iter_mut().zip(p0).zip(p1) {
                    let v = p0.saturating_add(p1).saturating_add(half) >> (shift + 1);
                    *o = T::from_u16_sample(v.clamp(0, max as i16) as u16);
                }
            }
            ([Some(p), None], [Some(w), _]) | ([None, Some(p)], [_, Some(w)]) => {
                let shift = shift + i32::from(w.log2_denom);
                for (o, &p) in dst.iter_mut().zip(p) {
                    let v = ((i32::from(p) + CENTRE) * w.weight + (1 << (shift - 1))) >> shift;
                    *o = T::from_clamped(v + w.offset, max);
                }
            }
            ([Some(p), None], _) | ([None, Some(p)], _) => {
                let half = (CENTRE + (1 << (shift - 1))) as i16;
                for (o, &p) in dst.iter_mut().zip(p) {
                    let v = p.saturating_add(half) >> shift;
                    *o = T::from_u16_sample(v.clamp(0, max as i16) as u16);
                }
            }
            ([None, None], _) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inter::{ROWS, predict_from_plane};

    /// Predictions in 16 bits give the samples of those in 32 bits, on random and extreme planes.
    #[test]
    fn predictions_are_those_of_32_bits() {
        const SIZE: (usize, usize) = (80, 72);
        let mut state = 1u64;
        let mut random = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % below
        };
        for round in 0..600 {
            let bit_depth = [8, 9, 10, 12][round % 4];
            let top = (1u64 << bit_depth) - 1;
            let planes: [Vec<u16>; 2] = std::array::from_fn(|_| {
                (0..SIZE.0 * SIZE.1)
                    .map(|_| match round % 3 {
                        0 => random(top + 1) as u16,
                        _ => (random(2) * top) as u16,
                    })
                    .collect()
            });
            let c = round / 4 % 2;
            let (w, h) = [
                (8, 4),
                (16, 16),
                (12, 16),
                (64, 64),
                (8, 8),
                (24, 32),
                (4, 8),
            ][round % 7];
            let sub = if c == 0 { (1, 1) } else { (2, 2) };
            let mv: [[i16; 2]; 2] =
                std::array::from_fn(|_| std::array::from_fn(|_| random(64) as i16 - 24));
            let len = (w / sub.0 * h / sub.1) as usize;
            let (mut rows, mut rows32) = (vec![-1i16; ROWS], vec![-1i32; ROWS]);
            let (mut p, mut p32) = (
                [vec![0i16; len], vec![0; len]],
                [vec![0i32; len], vec![0; len]],
            );
            for l in 0..2 {
                let block = (2, 2, w, h);
                let plane = &&planes[l][..];
                predict_from_plane(
                    plane, SIZE, bit_depth, c, block, mv[l], sub, &mut rows, &mut p[l],
                );
                predict_from_plane(
                    plane,
                    SIZE,
                    bit_depth,
                    c,
                    block,
                    mv[l],
                    sub,
                    &mut rows32,
                    &mut p32[l],
                );
                for (&a, &b) in p[l].iter().zip(&p32[l]) {
                    assert_eq!(i32::from(a) + CENTRE, b, "{bit_depth} bits, {mv:?}");
                }
            }
            let log2_denom = random(8) as u8;
            let mut explicit = || {
                Some(Weight {
                    weight: (1 << log2_denom) + random(256) as i32 - 128,
                    offset: (random(256) as i32 - 128) << (bit_depth - 8),
                    log2_denom,
                })
            };
            for weights in [[None; 2], [explicit(), explicit()]] {
                for (l0, l1) in [(true, true), (true, false), (false, true)] {
                    let (mut found, mut expected) = (vec![0u16; len], vec![0u16; len]);
                    let used = [l0.then_some(&p[0][..]), l1.then_some(&p[1][..])];
                    let used32 = [l0.then_some(&p32[0][..]), l1.then_some(&p32[1][..])];
                    Prediction::weight(&mut found, used, weights, bit_depth);
                    Prediction::weight(&mut expected, used32, weights, bit_depth);
                    assert_eq!(found, expected, "{bit_depth} bits, {l0} {l1}");
                }
            }
        }
    }
}
