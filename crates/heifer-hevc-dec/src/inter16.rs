//! Inter prediction in 16 bits, for samples of at most 12 bits.
//!
//! The predictions of the spec can go just above what 16 bits hold: they are kept less [`CENTRE`].
//! The taps of a filter have a sum of 64, so that the second filter keeps this as it is.

use std::hint::black_box;

use crate::inter::{Fraction, Goal, Prediction, Weight};
use crate::recon::PlaneSample;

/// What predictions are less than those of the spec, the middle of their 14 bits.
const CENTRE: i32 = 1 << 13;

/// Where a filter reads, in rows of `stride` samples: a value is made of samples that follow each
/// other in a row, or in a column if `down`.
#[derive(Clone, Copy)]
struct Source<'a, S> {
    src: &'a [S],
    stride: usize,
    down: bool,
}

/// Where the values of a block go, in rows of `stride`. Those of `first`, the block of the other
/// prediction, take part in them.
struct Destination<'a, O> {
    out: &'a mut [O],
    stride: usize,
    first: Option<&'a [i16]>,
}

impl<O> Destination<'_, O> {
    /// The values of row `y` from column `at` on, and those of the first prediction, whose rows
    /// have `w` values.
    #[inline(always)]
    fn row<const W: usize>(&mut self, y: usize, at: usize, w: usize) -> (&[i16; W], &mut [O; W]) {
        let first = match self.first {
            Some(first) => chunk(&first[y * w + at..]),
            None => &[0; W],
        };
        let out = self.out[y * self.stride + at..].first_chunk_mut();
        (first, out.expect("the block has all its values"))
    }
}

/// What makes the values that go out of a row of a block, from its own and those of the first
/// prediction. The loops of each step are all apart: the compiler makes them vectors of `W` values.
trait Finish<O>: Copy {
    fn row<const W: usize>(self, values: [i16; W], first: &[i16; W], out: &mut [O; W]);
}

/// The sums of a filter, for a row of `W` values: `[S; W]` holds the samples of one tap.
trait Filter<const TAPS: usize, S>: Copy {
    fn row<const W: usize>(self, taps: [&[S; W]; TAPS]) -> [i16; W];
}

/// Filters the rows of a block from column `at` on, `W` columns of the `w` it has.
///
/// Not inlined: among others in a larger function, its loops are not made vectors as well.
#[inline(never)]
fn columns<const TAPS: usize, const W: usize, S, O>(
    from: Source<'_, S>,
    to: &mut Destination<'_, O>,
    at: usize,
    (w, h): (usize, usize),
    filter: impl Filter<TAPS, S>,
    finish: impl Finish<O>,
) {
    if from.down {
        let row = |y: usize| chunk(&from.src[y * from.stride + at..]);
        let mut taps: [&[S; W]; TAPS] = std::array::from_fn(|t| row(t.saturating_sub(1)));
        for y in 0..h {
            // The rows of the one before but for the first, and a new one.
            let last = row(y + TAPS - 1);
            taps = std::array::from_fn(|t| taps.get(t + 1).copied().unwrap_or(last));
            let (first, out) = to.row(y, at, w);
            finish.row(filter.row(taps), first, out);
        }
    } else {
        for y in 0..h {
            let row = &from.src[y * from.stride + at..][..W + TAPS - 1];
            let taps: [&[S; W]; TAPS] = std::array::from_fn(|t| chunk(&row[t..]));
            let (first, out) = to.row(y, at, w);
            finish.row(filter.row(taps), first, out);
        }
    }
}

/// The first `W` values.
#[inline(always)]
fn chunk<const W: usize, S>(values: &[S]) -> &[S; W] {
    values.first_chunk().expect("the block has all its samples")
}

/// Filters a block, in strips whose width the compiler knows.
#[inline(always)]
fn block<const TAPS: usize, S: Copy, O>(
    from: Source<'_, S>,
    mut to: Destination<'_, O>,
    size: (usize, usize),
    filter: impl Filter<TAPS, S>,
    finish: impl Finish<O>,
) {
    let mut x = 0;
    while x < size.0 {
        x += match size.0 - x {
            16.. => {
                columns::<TAPS, 16, S, O>(from, &mut to, x, size, filter, finish);
                16
            }
            8.. => {
                columns::<TAPS, 8, S, O>(from, &mut to, x, size, filter, finish);
                8
            }
            4.. => {
                columns::<TAPS, 4, S, O>(from, &mut to, x, size, filter, finish);
                4
            }
            // The width of all blocks is even.
            _ => {
                columns::<TAPS, 2, S, O>(from, &mut to, x, size, filter, finish);
                2
            }
        };
    }
}

/// The samples as they are, times 64 for 8 bits.
#[derive(Clone, Copy)]
struct Whole(u8);

impl<S: PlaneSample> Filter<1, S> for Whole {
    #[inline(always)]
    fn row<const W: usize>(self, [taps]: [&[S; W]; 1]) -> [i16; W] {
        taps.map(|v| ((v.to_i32() as i16) << self.0) - CENTRE as i16)
    }
}

/// A filter of samples of 8 bits. The sum fits in 16 bits, whatever its parts do. All filters have
/// the same signs, and processors multiply 8 bits without any faster.
#[derive(Clone, Copy)]
struct Narrow<const TAPS: usize>([u8; TAPS]);

impl<const TAPS: usize, S: PlaneSample> Filter<TAPS, S> for Narrow<TAPS> {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[S; W]; TAPS]) -> [i16; W] {
        let part = |t: usize, x: usize| u16::from(self.0[t]) * u16::from(taps[t][x].to_i32() as u8);
        // The first tap is a negative one.
        let mut sums: [u16; W] = std::array::from_fn(|x| (-CENTRE as u16).wrapping_sub(part(0, x)));
        for t in 1..TAPS {
            for (x, sum) in sums.iter_mut().enumerate() {
                *sum = if is_negative::<TAPS>(t) {
                    sum.wrapping_sub(part(t, x))
                } else {
                    sum.wrapping_add(part(t, x))
                };
            }
        }
        sums.map(|v| v as i16)
    }
}

/// Whether samples of 10 bits have filters of their own: ARM multiplies and adds 32 bits as well.
const IN_16_BITS: bool = !cfg!(target_arch = "aarch64");

/// A filter of 4 taps for samples of 10 bits. The taps are even: these are half of them, whose sums
/// fit in 16 bits.
#[derive(Clone, Copy)]
struct Halves<const TAPS: usize>([i16; TAPS]);

impl<const TAPS: usize, S: PlaneSample> Filter<TAPS, S> for Halves<TAPS> {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[S; W]; TAPS]) -> [i16; W] {
        let mut sums = [-2 * CENTRE as i16; W];
        for (tap, row) in self.0.iter().zip(taps) {
            for (sum, v) in sums.iter_mut().zip(row) {
                *sum += tap * v.to_i32() as i16;
            }
        }
        for sum in &mut sums {
            *sum >>= 1;
        }
        sums
    }
}

/// The filter of 8 taps between two samples, for samples of 10 bits. The sums, shifted by 2, do not
/// fit in 16 bits before that: multiples of 4 are left out of the shift, and the rest fits.
#[derive(Clone, Copy)]
struct Middle;

impl<S: PlaneSample> Filter<8, S> for Middle {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[S; W]; 8]) -> [i16; W] {
        let mut out = [0; W];
        for x in 0..W {
            // -1, 4, -11, 40, 40, -11, 4, -1
            let at = |t: usize| (taps[t][x].to_i32() + taps[7 - t][x].to_i32()) as i16;
            out[x] = at(1) + 10 * at(3) - CENTRE as i16 + ((-11 * at(2) - at(0)) >> 2);
        }
        out
    }
}

/// Like [`Middle`], for a quarter of a sample, or for three when `TURNED`.
#[derive(Clone, Copy)]
struct Quarter<const TURNED: bool>;

impl<const TURNED: bool, S: PlaneSample> Filter<8, S> for Quarter<TURNED> {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[S; W]; 8]) -> [i16; W] {
        let mut out = [0; W];
        for x in 0..W {
            // -1, 4, -10, 58, 17, -5, 1, 0
            let at = |t: usize| taps[if TURNED { 7 - t } else { t }][x].to_i32() as i16;
            let rest = 2 * at(3) + 17 * at(4) - 10 * at(2) - 5 * at(5) + at(6) - at(0);
            out[x] = at(1) + 14 * at(3) - CENTRE as i16 + (rest >> 2);
        }
        out
    }
}

/// A filter of 16 bits, whose sums are shifted, and less than those of the spec by `centre`.
#[derive(Clone, Copy)]
struct Deep<const TAPS: usize, F> {
    taps: [i16; TAPS],
    shift: u8,
    centre: i32,
    /// The value of a sample.
    value: F,
}

impl<const TAPS: usize, S: Copy, F: Fn(S) -> i16 + Copy> Filter<TAPS, S> for Deep<TAPS, F> {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[S; W]; TAPS]) -> [i16; W] {
        let part =
            |t: usize, x: usize| i32::from(self.taps[t]) * i32::from((self.value)(taps[t][x]));
        let mut sums: [i32; W] = std::array::from_fn(|x| part(0, x));
        for t in 1..TAPS {
            for (x, sum) in sums.iter_mut().enumerate() {
                *sum += part(t, x);
            }
        }
        sums.map(|v| ((v >> self.shift) - self.centre) as i16)
    }
}

/// A filter for SSE2, whose only fast multiplication, `pmaddwd`, makes two products and their sum.
struct Pairs<const TAPS: usize, F> {
    filter: Deep<TAPS, F>,
    /// Each two taps, four times.
    taps: [[i16; 8]; 4],
    /// What LLVM does not know to be 0: it would add the products one by one.
    zero: [i32; 4],
}

impl<const TAPS: usize, S: Copy, F: Fn(S) -> i16 + Copy> Filter<TAPS, S> for &Pairs<TAPS, F> {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[S; W]; TAPS]) -> [i16; W] {
        let Deep {
            shift,
            centre,
            value,
            ..
        } = self.filter;
        // They all fit: with `clamp`, it is one instruction.
        let narrow = |v: i32| ((v >> shift) - centre).clamp(-32768, 32767) as i16;
        let mut out = [0; W];
        for n in 0..W.div_ceil(8) {
            let mut sums = [self.zero; 2];
            for (pair, factors) in taps.as_chunks().0.iter().zip(&self.taps) {
                let [a, b] = pair.map(|tap| eight(tap, 8 * n, value));
                for (sums, v) in sums.iter_mut().zip(in_turns(&a, &b)) {
                    let products = add_pairs(&v, factors);
                    *sums = std::array::from_fn(|i| sums[i] + products[i]);
                }
            }
            if W < 8 {
                sums[0] = black_box(sums[0]);
            }
            for i in 0..W.min(8) {
                out[8 * n + i] = narrow(sums[i / 4][i % 4]);
            }
        }
        out
    }
}

/// The eight values from `at` on, 0 after the last.
#[inline(always)]
fn eight<S: Copy, const W: usize>(row: &[S; W], at: usize, value: impl Fn(S) -> i16) -> [i16; 8] {
    std::array::from_fn(|i| row.get(at + i).map_or(0, |&v| value(v)))
}

/// The values of `a` and `b` in turns.
#[inline(always)]
fn in_turns(a: &[i16; 8], b: &[i16; 8]) -> [[i16; 8]; 2] {
    let half = |h: usize| {
        std::array::from_fn(|i| {
            if i % 2 == 0 {
                a[h + i / 2]
            } else {
                b[h + i / 2]
            }
        })
    };
    [half(0), half(4)]
}

/// The products of `v` and `factors`, each two of them added.
#[inline(always)]
fn add_pairs(v: &[i16; 8], factors: &[i16; 8]) -> [i32; 4] {
    std::array::from_fn(|i| {
        i32::from(v[2 * i]) * i32::from(factors[2 * i])
            + i32::from(v[2 * i + 1]) * i32::from(factors[2 * i + 1])
    })
}

/// `v` times `by`, over 65536.
#[inline(always)]
fn high(v: i16, by: i16) -> i16 {
    ((i32::from(v) * i32::from(by)) >> 16) as i16
}

/// The sum of a filter over 64, from its low 16 bits and what it is `near` to: only what is left
/// between them has to fit in 16 bits.
#[inline(always)]
fn over_64(low: i16, near: i16) -> i16 {
    near + (low.wrapping_sub(near << 6) >> 6)
}

/// The filter of 8 taps between two samples, for predictions, of at most 14 336 in absolute value.
#[derive(Clone, Copy)]
struct DownMiddle;

impl Filter<8, i16> for DownMiddle {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[i16; W]; 8]) -> [i16; W] {
        let mut out = [0; W];
        for x in 0..W {
            // -1, 4, -11, 40, 40, -11, 4, -1
            let both = |t: usize| taps[t][x].wrapping_add(taps[7 - t][x]);
            let (a, b, c, d) = (both(0), both(1), both(2), both(3));
            let low = d.wrapping_mul(40).wrapping_sub(c.wrapping_mul(11));
            let low = low.wrapping_add(b << 2).wrapping_sub(a);
            let near = (d >> 1) + (d >> 3) + (b >> 4) - high(c, 11 << 10);
            out[x] = over_64(low, near);
        }
        out
    }
}

/// Like [`DownMiddle`], for a quarter of a sample, or for three when `TURNED`.
#[derive(Clone, Copy)]
struct DownQuarter<const TURNED: bool>;

impl<const TURNED: bool> Filter<8, i16> for DownQuarter<TURNED> {
    #[inline(always)]
    fn row<const W: usize>(self, taps: [&[i16; W]; 8]) -> [i16; W] {
        let mut out = [0; W];
        for x in 0..W {
            // -1, 4, -10, 58, 17, -5, 1, 0
            let at = |t: usize| taps[if TURNED { 7 - t } else { t }][x];
            let part = |t: usize, tap: i16| at(t).wrapping_mul(tap);
            let low = (at(1) << 2)
                .wrapping_sub(part(2, 10))
                .wrapping_add(part(3, 58))
                .wrapping_add(part(4, 17))
                .wrapping_sub(part(5, 5))
                .wrapping_add(at(6).wrapping_sub(at(0)));
            let near = at(3) - high(at(3), 6 << 10) + (at(1) >> 4) + high(at(4), 17 << 10)
                - high(at(2), 10 << 10)
                - high(at(5), 5 << 10);
            out[x] = over_64(low, near);
        }
        out
    }
}

/// Whether the only fast multiplication is `pmaddwd`.
const IN_PAIRS: bool = cfg!(all(target_arch = "x86_64", not(target_feature = "avx2")));

/// `filter` in the form of [`Pairs`].
#[inline(always)]
fn pairs<const TAPS: usize, F>(filter: Deep<TAPS, F>) -> Pairs<TAPS, F> {
    let taps = |p: usize| std::array::from_fn(|i| filter.taps[(2 * p + i % 2) % TAPS]);
    Pairs {
        taps: std::array::from_fn(taps),
        filter,
        zero: [0; 4],
    }
}

/// Filters a block with a [`Deep`] filter, in the form that suits the processor.
#[inline(always)]
fn deep<const TAPS: usize, S: Copy, O>(
    from: Source<'_, S>,
    to: Destination<'_, O>,
    size: (usize, usize),
    filter: Deep<TAPS, impl Fn(S) -> i16 + Copy>,
    finish: impl Finish<O>,
) {
    if IN_PAIRS {
        block(from, to, size, &pairs(filter), finish);
    } else {
        block(from, to, size, filter, finish);
    }
}

/// Filters rows of predictions down. Their taps have a sum of 64: [`CENTRE`] stays as it is.
#[inline(always)]
fn predictions<const TAPS: usize, O>(
    from: Source<'_, i16>,
    taps: [i16; TAPS],
    to: Destination<'_, O>,
    size: (usize, usize),
    finish: impl Finish<O>,
) {
    if IN_PAIRS && TAPS == 8 {
        match taps[3] {
            58 => block::<8, _, _>(from, to, size, DownQuarter::<false>, finish),
            40 => block::<8, _, _>(from, to, size, DownMiddle, finish),
            _ => block::<8, _, _>(from, to, size, DownQuarter::<true>, finish),
        }
    } else {
        let filter = Deep {
            taps,
            shift: 6,
            centre: 0,
            value: |v: i16| v,
        };
        deep(from, to, size, filter, finish);
    }
}

/// Filters samples.
#[inline]
fn samples<const TAPS: usize, T: PlaneSample, O>(
    from: Source<'_, T>,
    taps: [i16; TAPS],
    bit_depth: u8,
    to: Destination<'_, O>,
    size: (usize, usize),
    finish: impl Finish<O>,
) {
    if size_of::<T>() == 1 || bit_depth == 8 {
        let filter = Narrow(taps.map(|tap| tap.unsigned_abs() as u8));
        block(from, to, size, filter, finish);
    } else if IN_16_BITS && bit_depth == 10 && TAPS == 4 {
        block(from, to, size, Halves(taps.map(|tap| tap / 2)), finish);
    } else if IN_16_BITS && bit_depth == 10 {
        match taps[3] {
            58 => block::<8, _, _>(from, to, size, Quarter::<false>, finish),
            40 => block::<8, _, _>(from, to, size, Middle, finish),
            _ => block::<8, _, _>(from, to, size, Quarter::<true>, finish),
        }
    } else {
        let filter = Deep {
            taps,
            shift: bit_depth - 8,
            centre: CENTRE,
            value: |v: T| v.to_i32() as i16,
        };
        deep(from, to, size, filter, finish);
    }
}

/// Whether tap `t` of the filters (tables 8-11 and 8-12) is negative, or 0.
#[inline(always)]
const fn is_negative<const TAPS: usize>(t: usize) -> bool {
    if TAPS == 8 {
        matches!(t, 0 | 2 | 5 | 7)
    } else {
        matches!(t, 0 | 3)
    }
}

/// Interpolates a block, as [`Prediction::interpolate`].
#[inline]
fn interpolate<const TAPS: usize, T: PlaneSample, O>(
    src: &[T],
    stride: usize,
    fraction: Fraction,
    filters: &[[i32; TAPS]],
    rows: &mut [i16],
    to: Destination<'_, O>,
    finish: impl Finish<O>,
) {
    let Fraction {
        fx,
        fy,
        w,
        h,
        bit_depth,
    } = fraction;
    let b = TAPS / 2 - 1;
    let (cx, cy) = (filters[fx].map(|c| c as i16), filters[fy].map(|c| c as i16));
    let from = |first: usize, down| Source {
        src: &src[first..],
        stride,
        down,
    };
    match (fx, fy) {
        (0, 0) => {
            let from = from(b * stride + b, false);
            block(from, to, (w, h), Whole(14 - bit_depth), finish);
        }
        (_, 0) => samples(from(b * stride, false), cx, bit_depth, to, (w, h), finish),
        (0, _) => samples(from(b, true), cy, bit_depth, to, (w, h), finish),
        _ => {
            // Across the rows that the vertical filter needs, then down.
            let across = Destination {
                out: &mut *rows,
                stride: w,
                first: None,
            };
            let size = (w, h + TAPS - 1);
            samples(from(0, false), cx, bit_depth, across, size, Same);
            let from = Source {
                src: &*rows,
                stride: w,
                down: true,
            };
            predictions(from, cy, to, (w, h), finish);
        }
    }
}

/// The values themselves.
#[derive(Clone, Copy)]
struct Same;

impl Finish<i16> for Same {
    #[inline(always)]
    fn row<const W: usize>(self, values: [i16; W], _first: &[i16; W], out: &mut [i16; W]) {
        *out = values;
    }
}

/// The samples of a prediction.
#[derive(Clone, Copy)]
struct Alone {
    shift: u8,
    max: i16,
}

impl<T: PlaneSample> Finish<T> for Alone {
    #[inline(always)]
    fn row<const W: usize>(self, values: [i16; W], _first: &[i16; W], out: &mut [T; W]) {
        for (out, v) in out.iter_mut().zip(values) {
            *out = alone(v, self.shift, self.max);
        }
    }
}

/// The samples of two predictions.
#[derive(Clone, Copy)]
struct Average {
    shift: u8,
    max: i16,
}

impl<T: PlaneSample> Finish<T> for Average {
    #[inline(always)]
    fn row<const W: usize>(self, values: [i16; W], first: &[i16; W], out: &mut [T; W]) {
        for x in 0..W {
            out[x] = average(first[x], values[x], self.shift, self.max);
        }
    }
}

/// The shift of a prediction and the maximum of its samples, which the compiler knows for 8 bits.
#[inline(always)]
fn known<T>(shift: u8, max: i16) -> (u8, i16) {
    if size_of::<T>() == 1 {
        (6, 255)
    } else {
        (shift, max)
    }
}

/// The sample of a prediction (8-262).
#[inline(always)]
fn alone<T: PlaneSample>(v: i16, shift: u8, max: i16) -> T {
    let (shift, max) = known::<T>(shift, max);
    let half = (CENTRE + (1 << (shift - 1))) as i16;
    // Sums that go over 16 bits are those of samples over the maximum.
    T::from_u16_sample((v.saturating_add(half) >> shift).clamp(0, max) as u16)
}

/// The sample of two predictions, their average (8-264).
#[inline(always)]
fn average<T: PlaneSample>(p0: i16, p1: i16, shift: u8, max: i16) -> T {
    let (shift, max) = known::<T>(shift, max);
    let half = (2 * CENTRE + (1 << shift)) as i16;
    let v = p0.saturating_add(p1).saturating_add(half) >> (shift + 1);
    T::from_u16_sample(v.clamp(0, max) as u16)
}

/// The sample of a prediction with an explicit weight (8-265).
#[inline(always)]
fn weighted<T: PlaneSample>(v: i16, w: Weight, shift: u8, max: i16) -> T {
    let shift = shift + w.log2_denom;
    let v = ((i32::from(v) + CENTRE) * w.weight + (1 << (shift - 1))) >> shift;
    T::from_clamped(v + w.offset, max.into())
}

/// The sample of two predictions with explicit weights (8-266).
#[inline(always)]
fn weighted_pair<T: PlaneSample>(p: [i16; 2], [w0, w1]: [Weight; 2], shift: u8, max: i16) -> T {
    let shift = shift + w0.log2_denom;
    let [p0, p1] = p.map(|p| i32::from(p) + CENTRE);
    let sum = p0 * w0.weight + p1 * w1.weight + ((w0.offset + w1.offset + 1) << shift);
    T::from_clamped(sum >> (shift + 1), max.into())
}

/// The samples of a prediction with an explicit weight.
#[derive(Clone, Copy)]
struct Weighted(Alone, Weight);

impl<T: PlaneSample> Finish<T> for Weighted {
    #[inline(always)]
    fn row<const W: usize>(self, values: [i16; W], _first: &[i16; W], out: &mut [T; W]) {
        let Self(Alone { shift, max }, weight) = self;
        for (out, v) in out.iter_mut().zip(values) {
            *out = weighted(v, weight, shift, max);
        }
    }
}

/// The samples of two predictions with explicit weights.
#[derive(Clone, Copy)]
struct WeightedPair(Average, [Weight; 2]);

impl<T: PlaneSample> Finish<T> for WeightedPair {
    #[inline(always)]
    fn row<const W: usize>(self, values: [i16; W], first: &[i16; W], out: &mut [T; W]) {
        let Self(Average { shift, max }, weights) = self;
        for x in 0..W {
            out[x] = weighted_pair([first[x], values[x]], weights, shift, max);
        }
    }
}

/// The block goes in the picture, with `first` when it is the second one, whose explicit weight
/// comes first too.
pub(crate) struct Drawn<'a, D> {
    pub rows: &'a mut [i16],
    pub first: Option<&'a [i16]>,
    pub weights: [Option<Weight>; 2],
    pub out: &'a mut [D],
    pub stride: usize,
    pub bit_depth: u8,
}

impl<D: PlaneSample> Goal for Drawn<'_, D> {
    #[inline]
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        &mut self,
        src: &[T],
        stride: usize,
        fraction: Fraction,
        filters: &[[i32; TAPS]],
    ) {
        let (shift, max) = (14 - self.bit_depth, ((1 << self.bit_depth) - 1) as i16);
        let to = Destination {
            out: self.out,
            stride: self.stride,
            first: self.first,
        };
        let (alone, average) = (Alone { shift, max }, Average { shift, max });
        match (self.first, self.weights) {
            (None, [_, None]) => interpolate(src, stride, fraction, filters, self.rows, to, alone),
            (None, [_, Some(weight)]) => {
                let finish = Weighted(alone, weight);
                interpolate(src, stride, fraction, filters, self.rows, to, finish);
            }
            (Some(_), [Some(first), Some(second)]) => {
                let finish = WeightedPair(average, [first, second]);
                interpolate(src, stride, fraction, filters, self.rows, to, finish);
            }
            (Some(_), _) => interpolate(src, stride, fraction, filters, self.rows, to, average),
        }
    }

    #[inline]
    fn skip(&mut self, count: usize, w: usize) {
        self.out = &mut std::mem::take(&mut self.out)[count * self.stride..];
        self.first = self.first.map(|first| &first[count * w..]);
    }
}

impl Prediction for i16 {
    #[inline]
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        src: &[T],
        stride: usize,
        fraction: Fraction,
        filters: &[[i32; TAPS]],
        rows: &mut [i16],
        out: &mut [i16],
    ) {
        let to = Destination {
            out,
            stride: fraction.w,
            first: None,
        };
        interpolate(src, stride, fraction, filters, rows, to, Same);
    }

    fn weight<T: PlaneSample>(
        dst: &mut [T],
        predictions: [Option<&[i16]>; 2],
        weights: [Option<Weight>; 2],
        bit_depth: u8,
    ) {
        let (shift, max) = (14 - bit_depth, ((1 << bit_depth) - 1) as i16);
        match (predictions, weights) {
            ([Some(p0), Some(p1)], [Some(w0), Some(w1)]) => {
                for ((o, &p0), &p1) in dst.iter_mut().zip(p0).zip(p1) {
                    *o = weighted_pair([p0, p1], [w0, w1], shift, max);
                }
            }
            ([Some(p0), Some(p1)], _) => {
                for ((o, &p0), &p1) in dst.iter_mut().zip(p0).zip(p1) {
                    *o = average(p0, p1, shift, max);
                }
            }
            ([Some(p), None], [Some(w), _]) | ([None, Some(p)], [_, Some(w)]) => {
                for (o, &p) in dst.iter_mut().zip(p) {
                    *o = weighted(p, w, shift, max);
                }
            }
            ([Some(p), None], _) | ([None, Some(p)], _) => {
                for (o, &p) in dst.iter_mut().zip(p) {
                    *o = alone(p, shift, max);
                }
            }
            ([None, None], _) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inter::{Kept, ROWS, predict_from_plane};

    /// The filters of 10 bits give the sums of the spec, on extreme samples.
    #[test]
    fn filters_of_10_bits_are_those_of_32_bits() {
        fn check<const TAPS: usize>(taps: [i32; TAPS], filter: impl Filter<TAPS, u16>) {
            let taps = taps.map(|tap| tap as i16);
            let deep = Deep {
                taps,
                shift: 2,
                centre: CENTRE,
                value: |v: u16| v as i16,
            };
            for bits in 0..1usize << TAPS {
                let ends: [_; TAPS] = std::array::from_fn(|t| (bits >> t & 1) as u16 * 1023);
                let rows = ends.map(|end| std::array::from_fn(|x: usize| end ^ x as u16));
                let rows: [&[u16; 8]; TAPS] = std::array::from_fn(|t| &rows[t]);
                assert_eq!(filter.row(rows), deep.row(rows), "{taps:?} {bits:b}");
            }
        }
        for taps in &crate::inter::CHROMA_FILTER[1..] {
            check(*taps, Halves(taps.map(|tap| tap as i16 / 2)));
        }
        let [_, one, two, three] = crate::inter::LUMA_FILTER;
        check(one, Quarter::<false>);
        check(two, Middle);
        check(three, Quarter::<true>);
    }

    /// The filters of predictions give the sums of the spec, on extreme predictions.
    #[test]
    fn filters_of_predictions_are_those_of_32_bits() {
        fn check(taps: [i32; 8], filter: impl Filter<8, i16>) {
            let deep = Deep {
                taps: taps.map(|tap| tap as i16),
                shift: 6,
                centre: 0,
                value: |v: i16| v,
            };
            for bits in 0..256usize {
                for less in 0..8 {
                    let ends: [i16; 8] = std::array::from_fn(|t| {
                        let end = 14336 - less * (t as i16 * 5 % 7);
                        if bits >> t & 1 == 0 { end } else { -end }
                    });
                    let rows = ends.map(|end| std::array::from_fn(|x: usize| end / (x as i16 + 1)));
                    let rows: [&[i16; 8]; 8] = std::array::from_fn(|t| &rows[t]);
                    assert_eq!(filter.row(rows), deep.row(rows), "{taps:?} {bits:b}");
                }
            }
        }
        let [_, one, two, three] = crate::inter::LUMA_FILTER;
        check(one, DownQuarter::<false>);
        check(two, DownMiddle);
        check(three, DownQuarter::<true>);
    }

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
            let block = (2, 2, w, h);
            for l in 0..2 {
                let plane = &&planes[l][..];
                let goal = Kept {
                    rows: &mut rows[..],
                    out: &mut p[l][..],
                };
                predict_from_plane(plane, SIZE, bit_depth, c, block, mv[l], sub, goal);
                let goal = Kept {
                    rows: &mut rows32[..],
                    out: &mut p32[l][..],
                };
                predict_from_plane(plane, SIZE, bit_depth, c, block, mv[l], sub, goal);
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
                    let l = usize::from(l1);
                    let goal = Drawn {
                        rows: &mut rows[..],
                        first: (l0 && l1).then_some(&p[0][..]),
                        weights: [weights[0], weights[l]],
                        out: &mut found[..],
                        stride: (w / sub.0) as usize,
                        bit_depth,
                    };
                    let plane = &&planes[l][..];
                    predict_from_plane(plane, SIZE, bit_depth, c, block, mv[l], sub, goal);
                    assert_eq!(found, expected, "drawn, {bit_depth} bits, {l0} {l1}");
                }
            }
        }
    }
}
