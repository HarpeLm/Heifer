//! Sample kernels of inter prediction (§7.11.3.4, §7.11.3.5, §7.11.3.14): sub-pixel filters of
//! unscaled references, warps, and the blending of two predictions.
//!
//! A block predicted from one reference is written straight as samples (`Pixels`). A block of a
//! compound is kept as 16-bit intermediates (`Raw`), less [`Lanes::BIAS`] so that every value
//! fits. The filter taps are all even, so half of each is enough and 8-bit samples are filtered in
//! 16 bits.

use crate::predict::Sample;
use crate::spec_tables::{SUBPEL_FILTERS, WARPED_FILTERS};

/// What a filter reads: the arithmetic wide enough for its sums.
pub trait Lanes: Copy {
    type Acc: Copy + Default;
    /// What `Raw` predictions made of these samples are less by.
    const BIAS: i32;
    fn mla(acc: Self::Acc, v: Self, tap: i16) -> Self::Acc;
    /// `(acc + round) >> shift`.
    fn shift(acc: Self::Acc, round: i16, shift: u32) -> i16;
}

impl Lanes for u8 {
    type Acc = i16;
    const BIAS: i32 = 0;
    #[inline(always)]
    fn mla(acc: i16, v: Self, tap: i16) -> i16 {
        // With half taps, sums are at most 255 * 92.
        acc.wrapping_add(i16::from(v).wrapping_mul(tap))
    }
    #[inline(always)]
    fn shift(acc: i16, round: i16, shift: u32) -> i16 {
        acc.wrapping_add(round) >> shift
    }
}

macro_rules! wide_lanes {
    ($t:ty, $bias:expr) => {
        impl Lanes for $t {
            type Acc = i32;
            const BIAS: i32 = $bias;
            #[inline(always)]
            fn mla(acc: i32, v: Self, tap: i16) -> i32 {
                acc + i32::from(v as i16) * i32::from(tap)
            }
            #[inline(always)]
            fn shift(acc: i32, round: i16, shift: u32) -> i16 {
                ((acc + i32::from(round)) >> shift) as i16
            }
        }
    };
}
// Compounds of 10 and 12 bits reach 36956 and -20588.
wide_lanes!(u16, 1 << 13);
wide_lanes!(i16, 0);

/// `Warped_Filters`, longer so that an index on 8 bits needs no check.
static WARP_TAPS: [[i8; 8]; 256] = {
    let mut taps = [[0; 8]; 256];
    let mut i = 0;
    while i < WARPED_FILTERS.len() {
        taps[i] = WARPED_FILTERS[i];
        i += 1;
    }
    taps
};

/// Half of the products of an 8-tap warp filter in each lane.
#[inline(always)]
fn warp_products(v: &[i16; 8], index: i32) -> [i32; 4] {
    let taps = &WARP_TAPS[(index & 255) as usize];
    let mut sums = [0; 4];
    for t in 0..4 {
        sums[t] =
            i32::from(v[t]) * i32::from(taps[t]) + i32::from(v[t + 4]) * i32::from(taps[t + 4]);
    }
    sums
}

/// The horizontal filters of a warp over 15 rows (the last of `rows` is not used), column by
/// column as the vertical filters read them. `s` is the position of the first filter, in the first
/// row; `alpha` and `beta` its steps by column and by row.
///
/// Compilers vectorize it, and [`warp_vertical`], only out of line and when the eight filters read
/// values that do not overlap.
#[inline(never)]
fn warp_horizontal(
    rows: &[[i16; 16]; 16],
    s: i32,
    alpha: i32,
    beta: i32,
    shift: u32,
    columns: &mut [[i16; 16]; 8],
) {
    let round = 1 << (shift - 1);
    for (k, column) in columns.iter_mut().enumerate() {
        for half in 0..2 {
            let s = s + beta * (8 * half as i32) + alpha * k as i32;
            let products: [[i32; 4]; 8] = std::array::from_fn(|r| {
                let v = rows[8 * half + r][k..k + 8].try_into().expect("8 values");
                warp_products(v, ((s + beta * r as i32 + 512) >> 10) + 64)
            });
            let sums = products.map(|p| p[0] + p[1] + p[2] + p[3]);
            for r in 0..8 {
                column[8 * half + r] = ((sums[r] + round) >> shift) as i16;
            }
        }
    }
}

/// The vertical filters of a warp, to 8 rows.
#[inline(never)]
fn warp_vertical(
    columns: &[[i16; 16]; 8],
    s: i32,
    gamma: i32,
    delta: i32,
    shift: u32,
    out: &mut [[i16; 8]; 8],
) {
    let round = 1 << (shift - 1);
    for (r, out) in out.iter_mut().enumerate() {
        let s = s + delta * r as i32;
        let products: [[i32; 4]; 8] = std::array::from_fn(|k| {
            let v = columns[k][r..r + 8].try_into().expect("8 values");
            warp_products(v, ((s + gamma * k as i32 + 512) >> 10) + 64)
        });
        let sums = products.map(|p| p[0] + p[1] + p[2] + p[3]);
        for k in 0..8 {
            out[k] = ((sums[k] + round) >> shift) as i16;
        }
    }
}

/// A plane of a reference frame and its last valid coordinates.
#[derive(Clone, Copy)]
pub(crate) struct RefPlane<'a, S> {
    pub data: &'a [S],
    pub stride: usize,
    pub last_x: i32,
    pub last_y: i32,
}

impl<S: Sample> RefPlane<'_, S> {
    /// The `w`×`h` samples at `x`, `y` and their stride: in place, or in `buf` when some are
    /// outside of the plane, whose edges are repeated.
    #[inline]
    fn window<'b>(
        &'b self,
        x: i32,
        y: i32,
        w: usize,
        h: usize,
        buf: &'b mut Vec<S>,
    ) -> (&'b [S], usize) {
        let (right, bottom) = (x + w as i32 - 1, y + h as i32 - 1);
        if x >= 0 && y >= 0 && right <= self.last_x && bottom <= self.last_y {
            return (
                &self.data[y as usize * self.stride + x as usize..],
                self.stride,
            );
        }
        self.pad(x, y, w, h, buf);
        (buf, w)
    }

    #[cold]
    #[inline(never)]
    fn pad(&self, x: i32, y: i32, w: usize, h: usize, buf: &mut Vec<S>) {
        buf.clear();
        let left = (-x).clamp(0, w as i32) as usize;
        let inside = (self.last_x + 1 - x).clamp(0, w as i32) as usize;
        for r in 0..h as i32 {
            let row = (y + r).clamp(0, self.last_y) as usize * self.stride;
            let row = &self.data[row..=row + self.last_x as usize];
            let start = buf.len();
            buf.resize(start + left, row[0]);
            if left < inside {
                let from = (x + left as i32) as usize;
                buf.extend_from_slice(&row[from..from + inside - left]);
            }
            buf.resize(start + w, row[row.len() - 1]);
        }
    }
}

/// Memory reused from block to block.
#[derive(Default)]
pub(crate) struct Scratch<S> {
    window: Vec<S>,
    rows: Vec<i16>,
}

/// The rounding of a sequence's bit depth: `InterRound0`, and the bits that are left after both
/// rounds of a compound (`InterPostRound`).
#[derive(Clone, Copy)]
pub(crate) struct Depth {
    pub round0: u32,
    pub post: u32,
    /// The largest sample.
    pub max: i16,
}

impl Depth {
    pub fn new(bit_depth: u32) -> Self {
        let (round0, post) = if bit_depth == 12 { (5, 2) } else { (3, 4) };
        Self {
            round0,
            post,
            max: ((1 << bit_depth) - 1) as i16,
        }
    }
}

/// How predicted samples are kept.
pub(crate) trait Kind<S: Sample> {
    type Out: Copy;
    /// The second round of a block filtered in both directions, on half taps: its rounding term
    /// and shift, then the end result.
    fn second(d: Depth) -> (i16, u32);
    /// The rounding term and shift of a block filtered in one direction, on half taps.
    fn vertical(d: Depth) -> (i16, u32);
    fn horizontal(d: Depth) -> (i16, u32);
    fn copy(v: S, d: Depth) -> Self::Out;
    fn end(v: i16, max: i16) -> Self::Out;
    /// `InterRound1`.
    fn round1(d: Depth) -> u32;
    /// From a value after both rounds.
    fn rounded(v: i32, max: i16) -> Self::Out;
}

pub(crate) enum Pixels {}
pub(crate) enum Raw {}

impl<S: Sample> Kind<S> for Pixels {
    type Out = S;
    #[inline(always)]
    fn second(d: Depth) -> (i16, u32) {
        (1 << (12 - d.round0), 13 - d.round0)
    }
    #[inline(always)]
    fn vertical(_: Depth) -> (i16, u32) {
        (32, 6)
    }
    #[inline(always)]
    fn horizontal(d: Depth) -> (i16, u32) {
        // Rounded by `InterRound0`, then by the bits left.
        (32 + (1 << (d.round0 - 2)), 6)
    }
    #[inline(always)]
    fn copy(v: S, _: Depth) -> S {
        v
    }
    #[inline(always)]
    fn end(v: i16, max: i16) -> S {
        S::from_i16(v.max(0).min(max))
    }
    fn round1(d: Depth) -> u32 {
        14 - d.round0
    }
    #[inline(always)]
    fn rounded(v: i32, max: i16) -> S {
        S::from_i32_clamped(v, i32::from(max))
    }
}

impl<S: Sample> Kind<S> for Raw {
    type Out = i16;
    #[inline(always)]
    fn second(_: Depth) -> (i16, u32) {
        (32, 6)
    }
    #[inline(always)]
    fn vertical(d: Depth) -> (i16, u32) {
        (1 << (d.round0 - 2), d.round0 - 1)
    }
    #[inline(always)]
    fn horizontal(d: Depth) -> (i16, u32) {
        <Self as Kind<S>>::vertical(d)
    }
    #[inline(always)]
    fn copy(v: S, d: Depth) -> i16 {
        (v.to_i16() << d.post).wrapping_sub(S::BIAS as i16)
    }
    #[inline(always)]
    fn end(v: i16, _: i16) -> i16 {
        // The shifted sum may have wrapped past 16 bits: subtracting the bias wraps it back.
        v.wrapping_sub(S::BIAS as i16)
    }
    fn round1(_: Depth) -> u32 {
        7
    }
    #[inline(always)]
    fn rounded(v: i32, _: i16) -> i16 {
        (v - S::BIAS) as i16
    }
}

/// A filter of `T` taps, `step` samples apart, over `w`×`h` samples, `N` at a time.
#[inline(always)]
#[allow(clippy::too_many_arguments)] // Blocks, their strides, and the filter.
fn fir<L: Lanes, O: Copy, const N: usize, const T: usize>(
    src: &[L],
    (src_stride, step): (usize, usize),
    (w, h): (usize, usize),
    taps: &[i16; T],
    (round, shift): (i16, u32),
    out: &mut [O],
    out_stride: usize,
    end: impl Fn(i16) -> O,
) {
    let n = w / N;
    for (r, out) in out.chunks_mut(out_stride).take(h).enumerate() {
        let rows: [&[[L; N]]; T] =
            std::array::from_fn(|t| &src[r * src_stride + t * step..][..w].as_chunks().0[..n]);
        for (k, out) in out[..w].as_chunks_mut::<N>().0[..n].iter_mut().enumerate() {
            let mut acc = [L::Acc::default(); N];
            for t in 0..T {
                let v = &rows[t][k];
                for i in 0..N {
                    acc[i] = L::mla(acc[i], v[i], taps[t]);
                }
            }
            for i in 0..N {
                out[i] = end(L::shift(acc[i], round, shift));
            }
        }
    }
}

/// The taps `from..from + T`, halved.
#[inline(always)]
fn half<const T: usize>(taps: &[i16; 8], from: usize) -> [i16; T] {
    std::array::from_fn(|t| taps[from + t] >> 1)
}

/// The block inter prediction process (§7.11.3.4) from a reference of the frame's size: `w`×`h`
/// samples at `x`, `y` in 1/1024 samples, with the `InterpFilters` `filters` (vertical first).
#[allow(clippy::too_many_arguments)] // The block, its source, its destination.
pub(crate) fn translate<S: Sample, K: Kind<S>>(
    src: &RefPlane<'_, S>,
    (x, y): (i32, i32),
    (w, h): (usize, usize),
    filters: [u8; 2],
    d: Depth,
    out: &mut [K::Out],
    out_stride: usize,
    scratch: &mut Scratch<S>,
) {
    match w {
        2 => translate_n::<S, K, 2>(src, (x, y), (w, h), filters, d, out, out_stride, scratch),
        4 => translate_n::<S, K, 4>(src, (x, y), (w, h), filters, d, out, out_stride, scratch),
        8 => translate_n::<S, K, 8>(src, (x, y), (w, h), filters, d, out, out_stride, scratch),
        _ => translate_n::<S, K, 16>(src, (x, y), (w, h), filters, d, out, out_stride, scratch),
    }
}

#[allow(clippy::too_many_arguments)] // As `translate()`.
fn translate_n<S: Sample, K: Kind<S>, const N: usize>(
    src: &RefPlane<'_, S>,
    (x, y): (i32, i32),
    (w, h): (usize, usize),
    filters: [u8; 2],
    d: Depth,
    out: &mut [K::Out],
    out_stride: usize,
    scratch: &mut Scratch<S>,
) {
    // 4-tap variants for small blocks: EIGHTTAP and EIGHTTAP_SHARP use set 4, EIGHTTAP_SMOOTH 5.
    let narrow = |filter: u8, size: usize| match (filter, size <= 4) {
        (0 | 2, true) => 4,
        (1, true) => 5,
        _ => usize::from(filter),
    };
    let (fx, fy) = ((x >> 6 & 15) as usize, (y >> 6 & 15) as usize);
    let (x, y) = (x >> 10, y >> 10);
    let taps_h = &SUBPEL_FILTERS[narrow(filters[1], w)][fx];
    let taps_v = &SUBPEL_FILTERS[narrow(filters[0], h)][fy];
    let eight = |taps: &[i16; 8]| taps[0] != 0 || taps[7] != 0;
    let end = |v| K::end(v, d.max);
    match (fx != 0, fy != 0) {
        (false, false) => {
            let (src, stride) = src.window(x, y, w, h, &mut scratch.window);
            for (out, row) in out.chunks_mut(out_stride).zip(src.chunks(stride)).take(h) {
                for (out, &v) in out[..w].iter_mut().zip(&row[..w]) {
                    *out = K::copy(v, d);
                }
            }
        }
        (true, false) => {
            let (src, stride) = src.window(x - 3, y, w + 7, h, &mut scratch.window);
            let round = K::horizontal(d);
            if eight(taps_h) {
                let taps = half::<8>(taps_h, 0);
                fir::<_, _, N, 8>(src, (stride, 1), (w, h), &taps, round, out, out_stride, end);
            } else {
                let (src, taps) = (&src[1..], half::<6>(taps_h, 1));
                fir::<_, _, N, 6>(src, (stride, 1), (w, h), &taps, round, out, out_stride, end);
            }
        }
        (false, true) => {
            let (src, stride) = src.window(x, y - 3, w, h + 7, &mut scratch.window);
            let (step, round) = ((stride, stride), K::vertical(d));
            if eight(taps_v) {
                let taps = half::<8>(taps_v, 0);
                fir::<_, _, N, 8>(src, step, (w, h), &taps, round, out, out_stride, end);
            } else {
                let (src, taps) = (&src[stride..], half::<6>(taps_v, 1));
                fir::<_, _, N, 6>(src, step, (w, h), &taps, round, out, out_stride, end);
            }
        }
        (true, true) => {
            let (src, stride) = src.window(x - 3, y - 3, w + 7, h + 7, &mut scratch.window);
            if scratch.rows.len() < w * (h + 7) {
                scratch.rows.resize(w * (h + 7), 0);
            }
            let rows = &mut scratch.rows[..w * (h + 7)];
            let first = (1 << (d.round0 - 2), d.round0 - 1);
            // Rows only an 8-tap vertical filter reads are left out with 6 taps.
            let (skip, extra) = if eight(taps_v) { (0, 7) } else { (1, 5) };
            let src = &src[skip * stride..];
            let size = (w, h + extra);
            if eight(taps_h) {
                let taps = half::<8>(taps_h, 0);
                fir::<_, _, N, 8>(src, (stride, 1), size, &taps, first, rows, w, |v| v);
            } else {
                let (src, taps) = (&src[1..], half::<6>(taps_h, 1));
                fir::<_, _, N, 6>(src, (stride, 1), size, &taps, first, rows, w, |v| v);
            }
            let round = K::second(d);
            if eight(taps_v) {
                let taps = half::<8>(taps_v, 0);
                fir::<_, _, N, 8>(rows, (w, w), (w, h), &taps, round, out, out_stride, end);
            } else {
                let taps = half::<6>(taps_v, 1);
                fir::<_, _, N, 6>(rows, (w, w), (w, h), &taps, round, out, out_stride, end);
            }
        }
    }
}

/// The block warp process (§7.11.3.5) over a whole `w`×`h` block, 8×8 samples at a time.
/// `shear` are the parameters of the setup shear process for the warp `p`.
#[allow(clippy::too_many_arguments)] // The block, its source, its destination, the warp.
pub(crate) fn warp<S: Sample, K: Kind<S>>(
    src: &RefPlane<'_, S>,
    (sx, sy): (usize, usize),
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    p: &[i32; 6],
    [alpha, beta, gamma, delta]: [i32; 4],
    d: Depth,
    out: &mut [K::Out],
    out_stride: usize,
    scratch: &mut Scratch<S>,
) {
    // 15 rows, and a last one that nothing uses.
    let mut wide = [[0i16; 16]; 16];
    let mut columns = [[0i16; 16]; 8];
    let mut rows = [[0; 8]; 8];
    for y8 in (0..h).step_by(8) {
        for x8 in (0..w).step_by(8) {
            let src_x = ((x + x8 + 4) << sx) as i64;
            let src_y = ((y + y8 + 4) << sy) as i64;
            let at =
                |a: i32, b: i32, c: i32| i64::from(a) * src_x + i64::from(b) * src_y + i64::from(c);
            let (x4, y4) = (at(p[2], p[3], p[0]) >> sx, at(p[4], p[5], p[1]) >> sy);
            // Further out, all samples are those of the edge.
            let near = |v: i64, last: i32| (v >> 16).clamp(-16, i64::from(last) + 16) as i32;
            let (ix4, sx4) = (near(x4, src.last_x), (x4 & 0xffff) as i32);
            let (iy4, sy4) = (near(y4, src.last_y), (y4 & 0xffff) as i32);
            let (samples, stride) = src.window(ix4 - 7, iy4 - 7, 15, 15, &mut scratch.window);
            for (wide, row) in wide.iter_mut().zip(samples.chunks(stride)).take(15) {
                let row: &[S; 15] = row.first_chunk().expect("15 samples");
                for (wide, v) in wide.iter_mut().zip(row) {
                    *wide = v.to_i16();
                }
            }
            let s = sx4 - 7 * beta - 4 * alpha;
            warp_horizontal(&wide, s, alpha, beta, d.round0, &mut columns);
            let s = sy4 - 4 * delta - 4 * gamma;
            warp_vertical(&columns, s, gamma, delta, K::round1(d), &mut rows);
            let out = out[y8 * out_stride + x8..].chunks_mut(out_stride);
            for (out, row) in out.zip(&rows) {
                let out: &mut [K::Out; 8] = out.first_chunk_mut().expect("8 samples");
                *out = row.map(|v| K::end(v, d.max));
            }
        }
    }
}

/// The average of two `Raw` predictions, `w` values per row.
pub(crate) fn average<S: Sample>(
    a: &[i16],
    b: &[i16],
    w: usize,
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    let round = (S::BIAS + (1 << (d.post - 1))) as i16;
    let end = |a: i16, b: i16| {
        // The two rounds of a halving sum give those of the whole; what saturates is over `max`.
        let half = ((i32::from(a) + i32::from(b)) >> 1) as i16;
        let v = half.saturating_add(round) >> d.post;
        S::from_i16(v.max(0).min(d.max))
    };
    rows(a, b, w, out, out_stride, |_, a, b, out| {
        for ((out, &a), &b) in out.iter_mut().zip(a).zip(b) {
            *out = end(a, b);
        }
    });
}

/// `COMPOUND_DISTANCE`: two `Raw` predictions with weights that add up to 16.
pub(crate) fn weighted<S: Sample>(
    (a, b): (&[i16], &[i16]),
    (fwd, bck): (i32, i32),
    w: usize,
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    let (fwd, bck, shift) = (fwd as i16, bck as i16, d.post + 4);
    let round = 16 * S::BIAS + (1 << (shift - 1));
    rows(a, b, w, out, out_stride, |_, a, b, out| {
        for ((out, &a), &b) in out.iter_mut().zip(a).zip(b) {
            let v = i32::from(a) * i32::from(fwd) + i32::from(b) * i32::from(bck);
            *out = S::from_i32_clamped((v + round) >> shift, i32::from(d.max));
        }
    });
}

/// The mask blend process (§7.11.3.14) of two `Raw` predictions, with a row of mask per row.
pub(crate) fn masked<S: Sample>(
    (a, b): (&[i16], &[i16]),
    mask: &[u8],
    w: usize,
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    let shift = d.post + 6;
    let round = 64 * S::BIAS + (1 << (shift - 1));
    rows(a, b, w, out, out_stride, |r, a, b, out| {
        let mask = &mask[r * w..][..w];
        for (((out, &a), &b), &m) in out.iter_mut().zip(a).zip(b).zip(mask) {
            let m = i16::from(m);
            let v = i32::from(a) * i32::from(m) + i32::from(b) * i32::from(64 - m);
            *out = S::from_i32_clamped((v + round) >> shift, i32::from(d.max));
        }
    });
}

#[inline(always)]
fn rows<S>(
    a: &[i16],
    b: &[i16],
    w: usize,
    out: &mut [S],
    out_stride: usize,
    f: impl Fn(usize, &[i16], &[i16], &mut [S]),
) {
    let ab = a.chunks_exact(w).zip(b.chunks_exact(w));
    for (r, (out, (a, b))) in out.chunks_mut(out_stride).zip(ab).enumerate() {
        f(r, a, b, &mut out[..w]);
    }
}

/// `(m * out + (64 - m) * pred + 32) >> 6`, the blend of inter-intra and overlapped prediction.
#[inline(always)]
pub(crate) fn blend<S: Sample>(out: &mut [S], pred: &[S], mask: impl Iterator<Item = u8>) {
    for ((out, &p), m) in out.iter_mut().zip(pred).zip(mask) {
        // 64 * 4095 fits in the 16 bits of 10-bit samples only: 12-bit ones need 18.
        let v = i32::from(m) * out.to_i32() + i32::from(64 - m) * p.to_i32();
        *out = S::from_i32((v + 32) >> 6);
    }
}

/// The difference weight mask process (§7.11.3.12) of two `Raw` predictions.
pub(crate) fn difference_mask(
    a: &[i16],
    b: &[i16],
    bit_depth: u32,
    post: u32,
    inverse: bool,
    mask: &mut Vec<u8>,
) {
    // `Round2( diff, BitDepth - 8 + InterPostRound ) / 16`: the bias cancels out.
    let shift = bit_depth - 8 + post;
    mask.clear();
    mask.extend(a.iter().zip(b).map(|(a, b)| {
        let diff = a.abs_diff(*b).saturating_add(1 << (shift - 1)) >> (shift + 4);
        let m = (38 + diff).min(64) as u8;
        if inverse { 64 - m } else { m }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::predict::block_inter_into;

    fn random(seed: &mut u32, n: u32) -> u32 {
        *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (*seed >> 8) % n
    }

    /// Planes that push the filters to their limits: noise, extremes in every pattern the taps
    /// can meet, and flat ones.
    fn plane<S: Sample>(seed: &mut u32, kind: u32, len: usize, max: i32) -> Vec<S> {
        let pattern = random(seed, 1 << 16);
        (0..len)
            .map(|i| {
                S::from_i32(match kind {
                    0 => random(seed, max as u32 + 1) as i32,
                    1 => max * random(seed, 2) as i32,
                    // Columns, then rows: 71 samples per row.
                    2 => max * (pattern >> (i % 71 % 8) & 1) as i32,
                    3 => max * (pattern >> (i / 71 % 8) & 1) as i32,
                    4 => max * ((pattern >> (i % 71 % 8) ^ pattern >> (8 + i / 71 % 8)) & 1) as i32,
                    _ => max,
                })
            })
            .collect()
    }

    fn check_translate<S: Sample + std::fmt::Debug>(bit_depth: u32) {
        let mut seed = 9u32;
        let d = Depth::new(bit_depth);
        let max = i32::from(d.max);
        let (mut scratch, mut tmp, mut want) = (Scratch::default(), Vec::new(), Vec::new());
        for round in 0..12_000 {
            let data = plane::<S>(&mut seed, round % 6, 71 * 50, max);
            let src = RefPlane {
                data: &data,
                stride: 71,
                last_x: 70,
                last_y: 49,
            };
            let (w, h) = (2 << random(&mut seed, 5), 2 << random(&mut seed, 5));
            let mut at = |last: i32| {
                let whole = random(&mut seed, last as u32 + 120) as i32 - 60;
                let part = random(&mut seed, 16) as i32 * i32::from(random(&mut seed, 3) > 0);
                (whole << 10) + (part << 6) + 32
            };
            let (x, y) = (at(70), at(49));
            let filters = [random(&mut seed, 4) as u8, random(&mut seed, 4) as u8];
            let mut spec = |round1: u32| {
                block_inter_into(
                    &data,
                    71,
                    70,
                    49,
                    x,
                    y,
                    1024,
                    1024,
                    w,
                    h,
                    filters.map(usize::from),
                    [d.round0, round1],
                    &mut tmp,
                    &mut want,
                );
                want[..w * h].to_vec()
            };
            let case = format!("{w}x{h} at {x},{y} filters {filters:?} round {round}");
            let mut pixels = vec![S::ZERO; w * h];
            translate::<S, Pixels>(
                &src,
                (x, y),
                (w, h),
                filters,
                d,
                &mut pixels,
                w,
                &mut scratch,
            );
            let want: Vec<i32> = spec(14 - d.round0)
                .iter()
                .map(|v| *v.clamp(&0, &max))
                .collect();
            let got: Vec<i32> = pixels.iter().map(|v| v.to_i32()).collect();
            assert_eq!(got, want, "pixels {case}");
            let mut raw = vec![0; w * h];
            translate::<S, Raw>(&src, (x, y), (w, h), filters, d, &mut raw, w, &mut scratch);
            let got: Vec<i32> = raw.iter().map(|&v| i32::from(v) + S::BIAS).collect();
            assert_eq!(got, spec(7), "raw {case}");
        }
    }

    #[test]
    fn translate_matches_the_spec() {
        std::thread::scope(|s| {
            s.spawn(|| check_translate::<u8>(8));
            s.spawn(|| check_translate::<u16>(10));
            s.spawn(|| check_translate::<u16>(12));
        });
    }

    /// The block warp process as §7.11.3.5 writes it, for one 8×8 block.
    fn spec_warp<S: Sample>(
        src: &RefPlane<'_, S>,
        (x, y): (usize, usize),
        p: &[i32; 6],
        [alpha, beta, gamma, delta]: [i32; 4],
        rounds: [u32; 2],
    ) -> Vec<i32> {
        let round2 = |v: i32, n: u32| (v + (1 << (n - 1))) >> n;
        let (src_x, src_y) = (x as i64 + 4, y as i64 + 4);
        let at =
            |a: i32, b: i32, c: i32| i64::from(a) * src_x + i64::from(b) * src_y + i64::from(c);
        let (x4, y4) = (at(p[2], p[3], p[0]), at(p[4], p[5], p[1]));
        let filter = |s: i32| WARPED_FILTERS[(round2(s, 10) + 64) as usize].map(i32::from);
        let mut inter = [[0i32; 8]; 15];
        for i1 in -7i32..8 {
            for i2 in -4i32..4 {
                let taps = filter((x4 & 0xffff) as i32 + alpha * i2 + beta * i1);
                let row = ((y4 >> 16) + i64::from(i1)).clamp(0, i64::from(src.last_y)) as usize;
                let sum = (0..8)
                    .map(|t| {
                        let column = (x4 >> 16) + i64::from(i2) - 3 + t as i64;
                        let column = column.clamp(0, i64::from(src.last_x)) as usize;
                        taps[t] * src.data[row * src.stride + column].to_i32()
                    })
                    .sum();
                inter[(i1 + 7) as usize][(i2 + 4) as usize] = round2(sum, rounds[0]);
            }
        }
        let mut out = Vec::new();
        for i1 in -4i32..4 {
            for i2 in -4i32..4 {
                let taps = filter((y4 & 0xffff) as i32 + gamma * i2 + delta * i1);
                let sum = (0..8)
                    .map(|t| taps[t] * inter[(i1 + 4) as usize + t][(i2 + 4) as usize])
                    .sum();
                out.push(round2(sum, rounds[1]));
            }
        }
        out
    }

    fn check_warp<S: Sample>(bit_depth: u32) {
        let mut seed = 5u32;
        let d = Depth::new(bit_depth);
        let max = i32::from(d.max);
        let mut scratch = Scratch::default();
        for round in 0..6_000 {
            let data = plane::<S>(&mut seed, round % 6, 71 * 50, max);
            let src = RefPlane {
                data: &data,
                stride: 71,
                last_x: 70,
                last_y: 49,
            };
            // Shears the setup process accepts.
            let mut within = |n: i32| random(&mut seed, 2 * n as u32 + 1) as i32 - n;
            let shear = [within(127), within(64), within(127), within(127)].map(|v| v * 64);
            let p = [
                within(1 << 22),
                within(1 << 22),
                (1 << 16) + within(1 << 13),
                within(1 << 13),
                within(1 << 13),
                (1 << 16) + within(1 << 13),
            ];
            let at = (8 * (round as usize % 8), 8 * (round as usize / 8 % 5));
            let mut pixels = [S::ZERO; 64];
            warp::<S, Pixels>(
                &src,
                (0, 0),
                at,
                (8, 8),
                &p,
                shear,
                d,
                &mut pixels,
                8,
                &mut scratch,
            );
            let want = spec_warp(&src, at, &p, shear, [d.round0, 14 - d.round0]);
            let want: Vec<i32> = want.iter().map(|v| *v.clamp(&0, &max)).collect();
            assert_eq!(pixels.map(|v| v.to_i32())[..], want[..], "round {round}");
            let mut raw = [0; 64];
            warp::<S, Raw>(
                &src,
                (0, 0),
                at,
                (8, 8),
                &p,
                shear,
                d,
                &mut raw,
                8,
                &mut scratch,
            );
            let want = spec_warp(&src, at, &p, shear, [d.round0, 7]);
            let got = raw.map(|v| i32::from(v) + S::BIAS);
            assert_eq!(got[..], want[..], "raw, round {round}");
        }
    }

    #[test]
    fn warp_matches_the_spec() {
        check_warp::<u8>(8);
        check_warp::<u16>(10);
        check_warp::<u16>(12);
    }

    /// The blends against their formulas, over the whole range two filters can give.
    #[test]
    fn blends_match_the_spec() {
        fn check<S: Sample>(bit_depth: u32) {
            let mut seed = 3u32;
            let d = Depth::new(bit_depth);
            let max = i32::from(d.max);
            let round2 = |v: i32, n: u32| (v + (1 << (n - 1))) >> n;
            // -20588 to 36956 for deep samples, less for 8 bits.
            let (low, high) = if bit_depth == 8 {
                (-5200, 9300)
            } else {
                (-20588, 36956)
            };
            for round in 0..500 {
                let mut value = || match (round % 3, random(&mut seed, 2)) {
                    (0, 0) => low,
                    (0, _) => high,
                    _ => low + random(&mut seed, (high - low + 1) as u32) as i32,
                };
                let (a, b): (Vec<i32>, Vec<i32>) = (0..256).map(|_| (value(), value())).unzip();
                let raw = |v: &[i32]| -> Vec<i16> {
                    v.iter()
                        .map(|v| i16::try_from(v - S::BIAS).expect("fits"))
                        .collect()
                };
                let (ra, rb) = (raw(&a), raw(&b));
                let check = |out: &[S], f: &dyn Fn(usize, i32, i32) -> i32| {
                    for (i, out) in out.iter().enumerate() {
                        assert_eq!(out.to_i32(), f(i, a[i], b[i]).clamp(0, max));
                    }
                };
                let mut out = vec![S::ZERO; 256];
                average(&ra, &rb, 16, d, &mut out, 16);
                check(&out, &|_, a, b| round2(a + b, d.post + 1));
                for (fwd, bck) in [(9, 7), (13, 3), (4, 12)] {
                    weighted((&ra, &rb), (fwd, bck), 16, d, &mut out, 16);
                    check(&out, &|_, a, b| round2(fwd * a + bck * b, d.post + 4));
                }
                let mask: Vec<u8> = (0..256).map(|i| (i % 65) as u8).collect();
                masked((&ra, &rb), &mask, 16, d, &mut out, 16);
                check(&out, &|i, a, b| {
                    let m = i32::from(mask[i]);
                    round2(m * a + (64 - m) * b, 6 + d.post)
                });
                let mut got = Vec::new();
                for inverse in [false, true] {
                    difference_mask(&ra, &rb, bit_depth, d.post, inverse, &mut got);
                    for (i, &m) in got.iter().enumerate() {
                        let diff = round2((a[i] - b[i]).abs(), bit_depth - 8 + d.post);
                        let want = (38 + diff / 16).clamp(0, 64);
                        assert_eq!(i32::from(m), if inverse { 64 - want } else { want });
                    }
                }
            }
        }
        check::<u8>(8);
        check::<u16>(10);
        check::<u16>(12);
    }
}
