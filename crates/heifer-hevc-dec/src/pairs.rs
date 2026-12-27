//! The inverse DCT on x86-64, written so that LLVM makes `pmaddwd` of it: two products and their
//! sum, the only fast multiplication of SSE2. It gives the same integers as the one of `recon`.
//!
//! The functions out of line give their results through memory: inlined together, LLVM mixes the
//! vectors of one with those of the next.

use std::array::from_fn;
use std::hint::black_box;

use crate::recon::{DCT32, DST4};

/// Two coefficients of four columns, one after the other.
type Pair = [i16; 8];
/// Their factors, the second first: LLVM exchanges the operands, and would the factors too.
type Taps = [i16; 8];
type V4 = [i32; 4];

/// Eight coefficients of four columns: 0 and 2, 1 and 3, 4 and 6, 5 and 7.
type Eight = [[Pair; 2]; 2];
/// The factors of eight coefficients for four outputs.
type Factors = [[[Taps; 2]; 2]; 4];

/// The factors of a transform of size `n`: for each four of its first half of outputs, those of
/// each eight coefficients.
const fn factors(n: usize) -> [[Factors; 4]; 4] {
    let mut t = [[[[[[0; 8]; 2]; 2]; 4]; 4]; 4];
    let mut i = 0;
    while i < 4 * 4 * 4 * 2 * 2 * 8 {
        let (q, b, j) = (i / 512, i / 128 % 4, i / 32 % 4);
        let (p, odd, k) = (i / 16 % 2, i / 8 % 2, i % 8);
        let row = 8 * b + 4 * p + 2 - k % 2 * 2 + odd;
        if row < n && 4 * q < n / 2 {
            t[q][b][j][p][odd][k] = DCT32[row * (32 / n)][4 * q + j] as i16;
        }
        i += 1;
    }
    t
}

static FACTORS8: [[Factors; 4]; 4] = factors(8);
static FACTORS16: [[Factors; 4]; 4] = factors(16);
static FACTORS32: [[Factors; 4]; 4] = factors(32);

/// The factors of a transform of four coefficients, 0 and 2 then 1 and 3, for each output.
const fn factors4(dst: bool) -> [[Taps; 2]; 4] {
    let mut t = [[[0; 8]; 2]; 4];
    let mut i = 0;
    while i < 4 * 2 * 8 {
        let (j, odd, k) = (i / 16, i / 8 % 2, i % 8);
        let row = k % 2 * 2 + odd;
        let factor = if dst { DST4[row][j] } else { DCT32[8 * row][j] };
        t[j][odd][k] = factor as i16;
        i += 1;
    }
    t
}

static FACTORS4: [[[Taps; 2]; 4]; 2] = [factors4(false), factors4(true)];

/// The products of the four even or odd coefficients of `v`, added to `zero`.
///
/// Out of `black_box`, `zero` and -1 in `all` keep LLVM from adding the products one by one.
#[inline(always)]
fn sums(v: &Eight, factors: &[[Taps; 2]; 2], odd: usize, zero: V4, all: V4) -> V4 {
    let mut acc = zero;
    for (v, taps) in v.iter().zip(factors) {
        let (v, taps) = (&v[odd], &taps[odd]);
        let p: V4 = from_fn(|i| {
            i32::from(v[i]) * i32::from(taps[2 * i + 1])
                + i32::from(v[4 + i]) * i32::from(taps[2 * i])
        });
        acc = from_fn(|i| acc[i] + (p[i] & all[i]));
    }
    acc
}

/// Adds the products of eight coefficients to four outputs of four transforms, and to those as far
/// from the end, `high`.
///
/// The factors of the even coefficients are the same for both, and those of the odd ones are
/// opposite.
#[inline(never)]
fn add_products(v: &Eight, factors: &Factors, low: &mut [V4; 4], high: &mut [V4; 4]) {
    let ([f0, f1, f2, f3], [zero, all]) = (black_box(factors), black_box([[0; 4], [-1; 4]]));
    let both = |factors| {
        [
            sums(v, factors, 0, zero, all),
            sums(v, factors, 1, zero, all),
        ]
    };
    // All of them before the first is written: LLVM then reads `v` once.
    let sums = [both(f0), both(f1), both(f2), both(f3)];
    for (j, [even, odd]) in sums.iter().enumerate() {
        low[j] = from_fn(|i| low[j][i] + even[i] + odd[i]);
        high[3 - j] = from_fn(|i| high[3 - j][i] + even[i] - odd[i]);
    }
}

/// Four transforms of size `N`, plus `round`, of the first `terms` rows of four columns, when the
/// others are zero.
#[inline(always)]
fn idct<const N: usize>(
    terms: usize,
    row: impl Fn(usize) -> [i16; 4],
    round: i32,
    out: &mut [V4; 32],
) {
    let factors = match N {
        8 => &FACTORS8,
        16 => &FACTORS16,
        _ => &FACTORS32,
    };
    let out = &mut out[..N];
    out.fill([round; 4]);
    for b in 0..terms.div_ceil(8).min(N / 8) {
        let mut v = [[[0; 8]; 2]; 2];
        for (i, v) in v.as_flattened_mut().iter_mut().enumerate() {
            let at = 8 * b + i / 2 * 4 + i % 2;
            let (first, second) = v.split_at_mut(4);
            first.copy_from_slice(&row(at));
            second.copy_from_slice(&row(at + 2));
        }
        let mut out = out.as_chunks_mut().0.iter_mut();
        for factors in &factors[..N / 8] {
            if let (Some(low), Some(high)) = (out.next(), out.next_back()) {
                add_products(&v, &factors[b], low, high);
            }
        }
    }
}

/// Eight rows of four columns after a pass, over 2^`SHIFT`, transposed.
///
/// Out of `black_box`, LLVM does not know that all of `e` can be read, and reads what it needs: or it
/// reads four values from the second of a row, which waits for the writes of two rows.
#[inline(never)]
fn store_columns<const SHIFT: i32>(
    e: &[V4; 8],
    g0: &mut [i16; 8],
    g1: &mut [i16; 8],
    g2: &mut [i16; 8],
    g3: &mut [i16; 8],
) {
    let e = black_box(e);
    let (g0, g1) = (g0.as_chunks_mut::<4>().0, g1.as_chunks_mut::<4>().0);
    let (g2, g3) = (g2.as_chunks_mut::<4>().0, g3.as_chunks_mut::<4>().0);
    for (y, e) in e.as_chunks::<4>().0.iter().enumerate() {
        let v: [i16; 16] = from_fn(|k| (e[k / 4][k % 4] >> SHIFT).clamp(-32768, 32767) as i16);
        g0[y] = [v[0], v[4], v[8], v[12]];
        g1[y] = [v[1], v[5], v[9], v[13]];
        g2[y] = [v[2], v[6], v[10], v[14]];
        g3[y] = [v[3], v[7], v[11], v[15]];
    }
}

/// A residual: exact, or in 16 bits for what only adds it to samples of 10 bits at most.
pub(crate) trait Residual: Copy + Into<i32> {
    fn new(v: i32) -> Self;
    /// Four rows after the second pass, transposed.
    fn store_rows<const N: usize>(e: &[V4; 32], bd_shift: i32, out: &mut [[Self; N]; 4]);
}

impl Residual for i32 {
    #[inline(always)]
    fn new(v: i32) -> Self {
        v
    }

    #[inline(never)]
    fn store_rows<const N: usize>(e: &[V4; 32], bd_shift: i32, out: &mut [[Self; N]; 4]) {
        for (x, e) in e[..N].as_chunks::<4>().0.iter().enumerate() {
            for (l, out) in out.iter_mut().enumerate() {
                out.as_chunks_mut::<4>().0[x] = from_fn(|k| e[k][l] >> bd_shift);
            }
        }
    }
}

impl Residual for i16 {
    #[inline(always)]
    fn new(v: i32) -> Self {
        v.clamp(-32768, 32767) as Self
    }

    #[inline(always)]
    fn store_rows<const N: usize>(e: &[V4; 32], bd_shift: i32, out: &mut [[Self; N]; 4]) {
        // A shift that LLVM knows makes better vectors. From 8 to 10 bits.
        match bd_shift {
            12 => store_eights::<N, 12>(e, out),
            11 => store_eights::<N, 11>(e, out),
            _ => store_eights::<N, 10>(e, out),
        }
    }
}

/// The first `N` rows of four columns after a pass, over 2^`SHIFT`, transposed.
#[inline(always)]
fn store_eights<const N: usize, const SHIFT: i32>(e: &[V4; 32], out: &mut [[i16; N]; 4]) {
    let [g0, g1, g2, g3] = out;
    for y in 0..N / 8 {
        store_columns::<SHIFT>(
            &e.as_chunks().0[y],
            &mut g0.as_chunks_mut().0[y],
            &mut g1.as_chunks_mut().0[y],
            &mut g2.as_chunks_mut().0[y],
            &mut g3.as_chunks_mut().0[y],
        );
    }
}

/// Coefficients in 16 bits, which all of them have: with `clamp`, it is one instruction.
#[inline(never)]
fn narrow(row: &[[i32; 8]], out: &mut [[i16; 8]]) {
    for (row, out) in row.iter().zip(out) {
        *out = from_fn(|x| row[x].clamp(-32768, 32767) as i16);
    }
}

/// The values of `a` and `b` in turns.
#[inline(always)]
fn zip(a: [i16; 8], b: [i16; 8]) -> [[i16; 8]; 2] {
    let half = |h: usize| {
        from_fn(|i| {
            if i % 2 == 0 {
                a[h + i / 2]
            } else {
                b[h + i / 2]
            }
        })
    };
    [half(0), half(4)]
}

/// The even values, then the odd ones.
#[inline(always)]
fn unzip(e: &[[i16; 8]; 2]) -> [[i16; 8]; 2] {
    let half = |odd: usize| from_fn(|i| e[i / 4][i % 4 * 2 + odd]);
    [half(0), half(1)]
}

/// Four transforms of four coefficients, 0 and 2 of each then 1 and 3 in `v`, plus `round`, over
/// 2^`shift`: the first two outputs of the four, then the others.
#[inline(never)]
fn square_pass(
    v: &[[i16; 8]; 2],
    factors: &[[Taps; 2]; 4],
    round: V4,
    shift: i32,
) -> [[i16; 8]; 2] {
    let ([f0, f1, f2, f3], [round, all]) = (black_box(factors), black_box([round, [-1; 4]]));
    let output = |[even, odd]: &[Taps; 2]| -> V4 {
        let mut acc = round;
        for (v, taps) in v.iter().zip([even, odd]) {
            let p: V4 = from_fn(|i| {
                i32::from(v[2 * i]) * i32::from(taps[2 * i])
                    + i32::from(v[2 * i + 1]) * i32::from(taps[2 * i + 1])
            });
            acc = from_fn(|i| acc[i] + (p[i] & all[i]));
        }
        acc.map(|v| v >> shift)
    };
    let (a, b, c, d) = (output(f0), output(f1), output(f2), output(f3));
    let clamp = |v: i32| v.clamp(-32768, 32767) as i16;
    [
        from_fn(|i| clamp(if i < 4 { a[i] } else { b[i - 4] })),
        from_fn(|i| clamp(if i < 4 { c[i] } else { d[i - 4] })),
    ]
}

/// The inverse transform of a block of 4×4, a DST or a DCT: its residual, two rows after the other.
pub(crate) fn inverse_square(b: &[i32; 16], dst: bool, bd_shift: i32) -> [[i16; 8]; 2] {
    let factors = &FACTORS4[usize::from(dst)];
    let rows = |y: usize| from_fn(|i| b[4 * y + i].clamp(-32768, 32767) as i16);
    let e = square_pass(&zip(rows(0), rows(2)), factors, [64; 4], 7);
    // The next coefficients are the columns.
    let e = square_pass(&unzip(&e), factors, [1 << (bd_shift - 1); 4], bd_shift);
    // Transposed in two steps: LLVM makes worse shuffles of both together.
    unzip(&black_box(unzip(&e)))
}

/// The two passes, columns then rows, over the `rows`×`cols` coefficients of `b` that may be
/// non-zero. Those up to the next multiple of four columns are zero, the others are not used.
pub(crate) fn inverse_2d<const N: usize, R: Residual>(
    b: &[i32],
    rows: usize,
    cols: usize,
    bd_shift: i32,
    out: &mut [R],
) {
    // The coefficients, then the columns after the first pass, one after the other.
    let (mut c, mut g) = ([[0i16; N]; N], [[0i16; N]; N]);
    let mut e = [[0; 4]; 32];
    for (b, c) in b.as_chunks::<N>().0.iter().zip(&mut c).take(rows) {
        let width = cols.div_ceil(8);
        narrow(&b.as_chunks().0[..width], &mut c.as_chunks_mut().0[..width]);
    }
    let tiles = g.as_chunks_mut::<4>().0.iter_mut();
    for (x, g) in tiles.enumerate().take(cols.div_ceil(4)) {
        idct::<N>(rows, |i| c[i].as_chunks().0[x], 64, &mut e);
        store_eights::<N, 7>(&e, g);
    }
    let out = out.as_chunks_mut::<N>().0;
    for (y, out) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        idct::<N>(cols, |i| g[i].as_chunks().0[y], 1 << (bd_shift - 1), &mut e);
        R::store_rows(&e, bd_shift, out);
    }
}
