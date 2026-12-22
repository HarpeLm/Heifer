//! The normal loop filter of the decoder (RFC 6386 §15), run on the reconstruction to choose its
//! levels.

use std::sync::Mutex;

use super::convert::{Planes, visible};
use super::macroblock::{Luma, MbInfo};
use super::threads::for_each_item;

/// Limits of one level (§15.2 to §15.4).
#[derive(Clone, Copy)]
struct Limits {
    macroblock_edge: i16,
    inner_edge: i16,
    interior: i16,
    high_variance: i16,
}

impl Limits {
    fn new(level: u8) -> Self {
        let level = i16::from(level);
        // With a sharpness of 0.
        let interior = level.max(1);
        Self {
            macroblock_edge: (level + 2) * 2 + interior,
            inner_edge: level * 2 + interior,
            interior,
            high_variance: match level {
                40.. => 2,
                15..40 => 1,
                _ => 0,
            },
        }
    }
}

/// `N` lines of the 8 pixels across an edge, from `p3` to `q3`.
type Lines<const N: usize> = [[i16; N]; 8];

/// Filters the lines across the edge between two macroblocks, or between two blocks of one.
#[inline(always)]
fn filter<const N: usize>(lines: &mut Lines<N>, edge: i16, limits: &Limits, macroblock: bool) {
    let c = |v: i16| v.clamp(-128, 127);
    let [p3, p2, p1, p0, q0, q1, q2, q3] = lines;
    for n in 0..N {
        let d = |a: i16, b: i16| (a - b).abs();
        let inside = d(p3[n], p2[n])
            .max(d(p2[n], p1[n]))
            .max(d(q2[n], q1[n]))
            .max(d(q3[n], q2[n]));
        let near = d(p1[n], p0[n]).max(d(q1[n], q0[n]));
        let on = (d(p0[n], q0[n]) * 2 + d(p1[n], q1[n]) / 2 <= edge)
            & (inside.max(near) <= limits.interior);
        let high = near > limits.high_variance;
        let pixels = [p2[n], p1[n], p0[n], q0[n], q1[n], q2[n]].map(|v| v - 128);
        let [a2, a1, a0, b0, b1, b2] = pixels;
        let outer = c(a1 - b1);
        let step = 3 * (b0 - a0);

        // High variance: only the two pixels at the edge change.
        let sharp = c(outer + step);
        let sharp_q = c(sharp + 4) >> 3;
        let sharp_p = c(sharp + 3) >> 3;
        let (soft_p, soft_q) = if macroblock {
            let w = i32::from(sharp);
            let t = |k: i32| c(((k * w + 63) >> 7) as i16);
            let (x, y, z) = (t(27), t(18), t(9));
            ([z, y, x], [x, y, z])
        } else {
            let w = c(step);
            let q = c(w + 4) >> 3;
            let half = (q + 1) >> 1;
            ([0, half, c(w + 3) >> 3], [q, half, 0])
        };
        let pick = |soft: i16, sharp: i16| {
            let v = if high { sharp } else { soft };
            if on { v } else { 0 }
        };
        p2[n] = c(a2 + pick(soft_p[0], 0)) + 128;
        p1[n] = c(a1 + pick(soft_p[1], 0)) + 128;
        p0[n] = c(a0 + pick(soft_p[2], sharp_p)) + 128;
        q0[n] = c(b0 - pick(soft_q[0], sharp_q)) + 128;
        q1[n] = c(b1 - pick(soft_q[1], 0)) + 128;
        q2[n] = c(b2 - pick(soft_q[2], 0)) + 128;
    }
}

/// Filters the vertical edge left of `pos`, `N` pixels high.
#[inline(always)]
fn vertical<const N: usize>(
    buf: &mut [u8],
    pos: usize,
    stride: usize,
    edge: i16,
    limits: &Limits,
    macroblock: bool,
) {
    let mut lines: Lines<N> = [[0; N]; 8];
    for n in 0..N {
        let row = &buf[pos + n * stride - 4..][..8];
        for (line, &v) in lines.iter_mut().zip(row) {
            line[n] = i16::from(v);
        }
    }
    filter(&mut lines, edge, limits, macroblock);
    for n in 0..N {
        let row = &mut buf[pos + n * stride - 4..][..8];
        for (line, v) in lines.iter().zip(row) {
            *v = line[n] as u8;
        }
    }
}

/// Filters the horizontal edge above `pos`, `N` pixels wide.
#[inline(always)]
fn horizontal<const N: usize>(
    buf: &mut [u8],
    pos: usize,
    stride: usize,
    edge: i16,
    limits: &Limits,
    macroblock: bool,
) {
    let mut lines: Lines<N> = [[0; N]; 8];
    for (i, line) in lines.iter_mut().enumerate() {
        for (v, &px) in line
            .iter_mut()
            .zip(&buf[pos + i * stride - 4 * stride..][..N])
        {
            *v = i16::from(px);
        }
    }
    filter(&mut lines, edge, limits, macroblock);
    for (i, line) in lines.iter().enumerate().take(7).skip(1) {
        for (&v, px) in line
            .iter()
            .zip(&mut buf[pos + i * stride - 4 * stride..][..N])
        {
            *px = v as u8;
        }
    }
}

/// Filters rows of macroblocks in place, each macroblock with the level `level` gives for it.
pub fn filter_rows(
    planes: [&mut [u8]; 3],
    mb_w: usize,
    infos: &[MbInfo],
    level: impl Fn(&MbInfo) -> u8,
) {
    let [y, u, v] = planes;
    let (stride, half) = (mb_w * 16, mb_w * 8);
    for (mb, info) in infos.iter().enumerate() {
        let level = level(info);
        if level == 0 {
            continue;
        }
        let (mb_x, mb_y) = (mb % mb_w, mb / mb_w);
        let limits = Limits::new(level);
        let inner = !info.skip || matches!(info.luma, Luma::Split(_));
        let (outside, inside) = (limits.macroblock_edge, limits.inner_edge);
        let pos = mb_y * 16 * stride + mb_x * 16;
        let half_pos = mb_y * 8 * half + mb_x * 8;
        if mb_x > 0 {
            vertical::<16>(y, pos, stride, outside, &limits, true);
            vertical::<8>(u, half_pos, half, outside, &limits, true);
            vertical::<8>(v, half_pos, half, outside, &limits, true);
        }
        if inner {
            for x in [4, 8, 12] {
                vertical::<16>(y, pos + x, stride, inside, &limits, false);
            }
            vertical::<8>(u, half_pos + 4, half, inside, &limits, false);
            vertical::<8>(v, half_pos + 4, half, inside, &limits, false);
        }
        if mb_y > 0 {
            horizontal::<16>(y, pos, stride, outside, &limits, true);
            horizontal::<8>(u, half_pos, half, outside, &limits, true);
            horizontal::<8>(v, half_pos, half, outside, &limits, true);
        }
        if inner {
            for i in [4, 8, 12] {
                horizontal::<16>(y, pos + i * stride, stride, inside, &limits, false);
            }
            horizontal::<8>(u, half_pos + 4 * half, half, inside, &limits, false);
            horizontal::<8>(v, half_pos + 4 * half, half, inside, &limits, false);
        }
    }
}

/// What the choice of the levels looks at.
pub struct Search<'a> {
    pub source: &'a Planes,
    /// Reconstruction before the filter.
    pub planes: &'a [Vec<u8>; 3],
    pub infos: &'a [MbInfo],
    /// Weight of the error of each macroblock.
    pub weights: &'a [f32],
    /// See [`Pass`](super::macroblock::Pass).
    pub chroma_weight: f32,
    /// AC step of each segment.
    pub steps: [f32; 4],
    /// Two rows of macroblocks in this many are looked at: those with the most coefficients.
    pub sampling: usize,
}

impl Search<'_> {
    /// The level of each segment with the least error, among `ratios` times its step and 0.
    pub fn levels(&self, ratios: &[f32], threads: usize) -> [u8; 4] {
        let mb_w = self.source.mb_w;
        let candidates: Vec<[u8; 4]> = std::iter::once(0.0)
            .chain(ratios.iter().copied())
            .map(|r| self.steps.map(|s| (r * s).round().min(63.0) as u8))
            .collect();
        let errors = Mutex::new(vec![[0u64; 4]; candidates.len()]);
        let mb_h = self.source.mb_h;
        let coded = |first: &usize| {
            let rows = first * mb_w..(first + 2).min(mb_h) * mb_w;
            self.infos[rows].iter().filter(|i| !i.skip).count()
        };
        let starts = (0..mb_h).step_by(self.sampling).filter_map(|group| {
            let rows = group..(group + self.sampling).min(mb_h);
            rows.step_by(2).max_by_key(coded)
        });
        for_each_item(starts, threads, |first| {
            let rows = first..(first + 2).min(mb_h);
            let cut = |plane: &[u8], size: usize| {
                plane[rows.start * mb_w * size..rows.end * mb_w * size].to_vec()
            };
            let mbs = rows.start * mb_w..rows.end * mb_w;
            let infos = &self.infos[mbs.clone()];
            let weights = &self.weights[mbs.clone()];
            let source = [&self.source.y, &self.source.uv[0], &self.source.uv[1]];
            let source = [cut(source[0], 256), cut(source[1], 64), cut(source[2], 64)];
            for (i, levels) in candidates.iter().enumerate() {
                let mut y = cut(&self.planes[0], 256);
                let mut u = cut(&self.planes[1], 64);
                let mut v = cut(&self.planes[2], 64);
                filter_rows([&mut y, &mut u, &mut v], mb_w, infos, |info| {
                    levels[usize::from(info.segment & 3)]
                });
                // Integers, so that the order of the sum does not matter.
                let mut sums = [0u64; 4];
                for (mb, (info, &w)) in infos.iter().zip(weights).enumerate() {
                    let chroma = squared_error::<8, false>(&u, &source[1], mb, mb_w)
                        + squared_error::<8, false>(&v, &source[2], mb, mb_w);
                    let error = squared_error::<16, true>(&y, &source[0], mb, mb_w) as f32
                        + self.chroma_weight * chroma as f32;
                    sums[usize::from(info.segment & 3)] += (error * w) as u64;
                }
                let mut errors = errors.lock().unwrap_or_else(|e| e.into_inner());
                for (e, s) in errors[i].iter_mut().zip(sums) {
                    *e += s;
                }
            }
        });
        let errors = errors.into_inner().unwrap_or_else(|e| e.into_inner());
        std::array::from_fn(|s| {
            let mut best = 0;
            for (i, e) in errors.iter().enumerate() {
                if e[s] < errors[best][s] {
                    best = i;
                }
            }
            candidates[best][s]
        })
    }
}

/// Squared error of the `N`×`N` pixels `a` of macroblock `mb`, against `b` or pixels that look the
/// same.
#[inline(always)]
fn squared_error<const N: usize, const LUMA: bool>(
    a: &[u8],
    b: &[u8],
    mb: usize,
    mb_w: usize,
) -> u32 {
    let stride = mb_w * N;
    let pos = mb / mb_w * N * stride + mb % mb_w * N;
    let mut sum = 0;
    for y in 0..N {
        let (a, b) = (&a[pos + y * stride..][..N], &b[pos + y * stride..][..N]);
        for (&a, &b) in a.iter().zip(b) {
            let (a, b) = (i16::from(a), i16::from(b));
            let d = if LUMA { visible(b, b - a) } else { b - a };
            let d = d.unsigned_abs();
            sum += u32::from(d) * u32::from(d);
        }
    }
    sum
}
