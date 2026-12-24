

/// Magnitudes of the 32-point DCT coefficients, indexed by `a = k(2n+1) mod 128` folded to 0..=32.
const DCT_C: [i32; 33] = [
    64, 90, 90, 90, 89, 88, 87, 85, 83, 82, 80, 78, 75, 73, 70, 67, 64, 61, 57, 54, 50, 46, 43, 38,
    36, 31, 25, 22, 18, 13, 9, 4, 0,
];

/// `transMatrix` coefficient for frequency `k` and position `n` of the 32-point DCT (§8.6.4.2).
const fn dct_coef(k: usize, n: usize) -> i32 {
    if k == 0 {
        return 64;
    }
    let a = (k * (2 * n + 1)) % 128;
    match a {
        0..=32 => DCT_C[a],
        33..=64 => -DCT_C[64 - a],
        65..=96 => -DCT_C[a - 64],
        _ => DCT_C[128 - a],
    }
}

/// The 32-point DCT matrix, `DCT32[k][n]`; smaller sizes use every `32 / size`-th row.
pub const DCT32: [[i32; 32]; 32] = {
    let mut m = [[0; 32]; 32];
    let mut k = 0;
    while k < 32 {
        let mut n = 0;
        while n < 32 {
            m[k][n] = dct_coef(k, n);
            n += 1;
        }
        k += 1;
    }
    m
};

/// 4×4 DST-VII used for intra luma 4×4 blocks (8-317).
pub const DST4: [[i32; 4]; 4] = [
    [29, 55, 74, 84],
    [74, 74, 0, -74],
    [84, -29, -74, 55],
    [55, -84, 74, -29],
];

/// Half of a transform matrix, for its even or its odd frequencies: the other half follows from
/// the symmetry.
type Half = [[i32; 16]; 16];

struct Basis {
    /// Per parity of the frequency: `[frequency / 2][position]`.
    by_frequency: [Half; 2],
    /// The same as `[position][frequency / 2]`.
    by_position: [Half; 2],
}

const fn basis(n: usize) -> Basis {
    let mut b = Basis {
        by_frequency: [[[0; 16]; 16]; 2],
        by_position: [[[0; 16]; 16]; 2],
    };
    let mut k = 0;
    while k < n {
        let mut x = 0;
        while x < n / 2 {
            let v = DCT32[k * (32 / n)][x];
            b.by_frequency[k % 2][k / 2][x] = v;
            b.by_position[k % 2][x][k / 2] = v;
            x += 1;
        }
        k += 1;
    }
    b
}

/// The matrices of 4 to 32 samples.
static BASES: [Basis; 4] = [basis(4), basis(8), basis(16), basis(32)];

/// Samples handled at once: a vector register holds them.
const LANES: usize = 4;

/// The sum of the first `weights.len()` rows, each times its weight.
#[inline(always)]
fn weigh<const N: usize>(rows: &[[i32; N]], weights: &[i32], out: &mut [i32; N], add: i32) {
    for x in (0..N).step_by(LANES) {
        let mut sum = [add; LANES];
        for (row, &w) in rows.iter().zip(weights) {
            let row: &[i32; LANES] = row[x..x + LANES].try_into().expect("four samples");
            for (s, &v) in sum.iter_mut().zip(row) {
                *s += w * v;
            }
        }
        out[x..x + LANES].copy_from_slice(&sum);
    }
}

/// `H` sums over the values, each times its row of weights.
#[inline(always)]
fn combine<const H: usize>(values: &[i32], weights: &Half) -> [i32; H] {
    let mut out = [0; H];
    for l in (0..H).step_by(LANES) {
        let lanes = LANES.min(H - l);
        let mut sum = [0; LANES];
        for (&v, w) in values.iter().zip(weights) {
            let w: &[i32; LANES] = w[l..l + LANES].try_into().expect("four weights");
            for (s, &w) in sum.iter_mut().zip(w) {
                *s += w * v;
            }
        }
        out[l..l + lanes].copy_from_slice(&sum[..lanes]);
    }
    out
}

/// [`combine`] for the weights of even frequencies: those of the second half of the values are the
/// same as in the first one, with the other sign for every other frequency.
#[inline(always)]
fn combine_even<const H: usize>(values: &[i32; H], weights: &Half) -> [i32; H] {
    let mut out = [0; H];
    for l in (0..H).step_by(LANES) {
        let lanes = LANES.min(H - l);
        let mut sum = [0; LANES];
        for (x, w) in weights[..H / 2].iter().enumerate() {
            let (a, b) = (values[x], values[H - 1 - x]);
            let folded = [a + b, a - b, a + b, a - b];
            let w: &[i32; LANES] = w[l..l + LANES].try_into().expect("four weights");
            for k in 0..LANES {
                sum[k] += w[k] * folded[k];
            }
        }
        out[l..l + lanes].copy_from_slice(&sum[..lanes]);
    }
    out
}

/// Forward DCT of a residual; `H` is `N / 2`. Same results as `transform::forward_transform`.
#[inline(always)]
pub fn forward<const N: usize, const H: usize>(
    r: &[[i32; N]; N],
    bit_depth: u8,
) -> [[i32; N]; N] {
    let log2 = N.trailing_zeros() as i32;
    let basis = &BASES[log2 as usize - 2];
    let (shift1, shift2) = (log2 + i32::from(bit_depth) - 9, log2 + 6);
    let mut folded = [[[0; N]; H]; 2];
    for y in 0..H {
        for x in 0..N {
            folded[0][y][x] = r[y][x] + r[N - 1 - y][x];
            folded[1][y][x] = r[y][x] - r[N - 1 - y][x];
        }
    }
    // The rows of the even frequencies have the same symmetry again.
    let quarter = H / 2;
    let mut twice = [[[0; N]; H]; 2];
    for y in 0..quarter {
        for x in 0..N {
            twice[0][y][x] = folded[0][y][x] + folded[0][H - 1 - y][x];
            twice[1][y][x] = folded[0][y][x] - folded[0][H - 1 - y][x];
        }
    }
    let mut out = [[0; N]; N];
    for (k, out) in out.iter_mut().enumerate() {
        let mut row = [0; N];
        let weights = &basis.by_frequency[k % 2][k / 2];
        if k % 2 == 0 {
            let rows = &twice[k / 2 % 2][..quarter];
            weigh(rows, &weights[..quarter], &mut row, 1 << shift1 >> 1);
        } else {
            weigh(&folded[1], &weights[..H], &mut row, 1 << shift1 >> 1);
        }
        let mut half = [[0; H]; 2];
        for x in 0..H {
            let (a, b) = (row[x] >> shift1, row[N - 1 - x] >> shift1);
            half[0][x] = a + b;
            half[1][x] = a - b;
        }
        let even: [i32; H] = combine_even(&half[0], &basis.by_position[0]);
        let odd: [i32; H] = combine(&half[1], &basis.by_position[1]);
        for ((out, e), o) in out.chunks_exact_mut(2).zip(even).zip(odd) {
            out[0] = (e + (1 << (shift2 - 1))) >> shift2;
            out[1] = (o + (1 << (shift2 - 1))) >> shift2;
        }
    }
    out
}

/// `[frequency / 2][position / 2]`, two positions together, per parity of the frequency.
type Pairs = [[[[i16; 2]; 8]; 16]; 2];
/// `[position / 2][frequency]`, two positions together.
type PairsBack = [[[i16; 2]; 32]; 16];
const fn pairs_of(n: usize) -> Pairs {
    let mut p = [[[[0; 2]; 8]; 16]; 2];
    let mut k = 0;
    while k < n {
        let mut x = 0;
        while x < n / 2 { p[k % 2][k / 2][x / 2][x % 2] = DCT32[k * (32 / n)][x] as i16; x += 1; }
        k += 1;
    }
    p
}
const fn back_of(n: usize) -> PairsBack {
    let mut p = [[[0; 2]; 32]; 16];
    let mut k = 0;
    while k < n {
        let mut x = 0;
        while x < n { p[x / 2][k][x % 2] = DCT32[k * (32 / n)][x] as i16; x += 1; }
        k += 1;
    }
    p
}
static PAIRS: [Pairs; 4] = [pairs_of(4), pairs_of(8), pairs_of(16), pairs_of(32)];
static BACK: [PairsBack; 4] = [back_of(4), back_of(8), back_of(16), back_of(32)];

#[inline(always)]
fn madd<const L: usize>(sum: &mut [i32; L], a: &[[i16; 2]; L], w: [i16; 2]) {
    for i in 0..L { sum[i] += i32::from(a[i][0]) * i32::from(w[0]) + i32::from(a[i][1]) * i32::from(w[1]); }
}
#[inline(always)]
fn sums<const L: usize, const N: usize>(rows: &[[[i16; 2]; N]], weights: &[[i16; 2]], out: &mut [i32; N], add: i32) {
    for x in (0..N).step_by(L) {
        let mut sum = [add; L];
        for (row, &w) in rows.iter().zip(weights) { madd(&mut sum, row[x..x + L].try_into().unwrap(), w); }
        out[x..x + L].copy_from_slice(&sum);
    }
}
#[inline(always)]
fn weigh_pairs<const N: usize>(rows: &[[[i16; 2]; N]], weights: &[[i16; 2]], out: &mut [i32; N], add: i32) {
    if N < 8 { sums::<4, N>(rows, weights, out, add) } else { sums::<8, N>(rows, weights, out, add) }
}
#[inline(always)]
pub fn forward_new<const N: usize, const H: usize, const BOTH: bool>(r: &[[i16; N]; N], bit_depth: u8) -> [[i32; N]; N] {
    let log2 = N.trailing_zeros() as i32;
    let at = log2 as usize - 2;
    let (shift1, shift2) = (log2 + i32::from(bit_depth) - 9, log2 + 6);
    let quarter = H / 2;
    let mut odds = [[[0i16; 2]; N]; H];
    let mut evens = [[[[0i16; 2]; N]; H]; 2];
    for y in 0..H { for x in 0..N { odds[y / 2][x][y % 2] = r[y][x] - r[N - 1 - y][x]; } }
    for y in 0..quarter { for x in 0..N {
        let (a, b) = (r[y][x] + r[N - 1 - y][x], r[H - 1 - y][x] + r[H + y][x]);
        evens[0][y / 2][x][y % 2] = a + b;
        evens[1][y / 2][x][y % 2] = a - b;
    } }
    let mut out = [[0; N]; N];
    for (k, out) in out.iter_mut().enumerate() {
        let mut row = [0; N];
        let weights = &PAIRS[at][k % 2][k / 2];
        let add = 1 << shift1 >> 1;
        if k % 2 == 0 { weigh_pairs(&evens[k / 2 % 2][..quarter.div_ceil(2)], &weights[..quarter.div_ceil(2)], &mut row, add); }
        else { weigh_pairs(&odds[..quarter], &weights[..quarter], &mut row, add); }
        if BOTH {
            let mut half = [[0i16; 2]; H];
            for x in 0..H { half[x] = [(row[2 * x] >> shift1) as i16, (row[2 * x + 1] >> shift1) as i16]; }
            // sums of the frequencies: weights in pairs, values repeated
            #[inline(always)]
            fn back<const L: usize, const N: usize, const H: usize>(half: &[[i16; 2]; H], w: &PairsBack, out: &mut [i32; N], shift: i32) {
                for f in (0..N).step_by(L) {
                    let mut sum = [1 << (shift - 1); L];
                    for (&v, w) in half.iter().zip(w) { madd(&mut sum, w[f..f + L].try_into().unwrap(), v); }
                    for i in 0..L { out[f + i] = sum[i] >> shift; }
                }
            }
            if N < 8 { back::<4, N, H>(&half, &BACK[at], out, shift2) } else { back::<8, N, H>(&half, &BACK[at], out, shift2) }
        } else {
            let basis = &BASES[at];
            let mut half = [[0; H]; 2];
            for x in 0..H { let (a, b) = (row[x] >> shift1, row[N - 1 - x] >> shift1); half[0][x] = a + b; half[1][x] = a - b; }
            let even: [i32; H] = combine_even(&half[0], &basis.by_position[0]);
            let odd: [i32; H] = combine(&half[1], &basis.by_position[1]);
            for ((out, e), o) in out.chunks_exact_mut(2).zip(even).zip(odd) {
                out[0] = (e + (1 << (shift2 - 1))) >> shift2;
                out[1] = (o + (1 << (shift2 - 1))) >> shift2;
            }
        }
    }
    out
}
#[inline(never)] pub fn f_old<const N: usize, const H: usize>(r: &[[i16; N]; N]) -> [[i32; N]; N] { let mut w = [[0; N]; N]; for j in 0..N { for i in 0..N { w[j][i] = i32::from(r[j][i]); } } forward::<N, H>(&w, 8) }
#[inline(never)] pub fn f_first<const N: usize, const H: usize>(r: &[[i16; N]; N]) -> [[i32; N]; N] { forward_new::<N, H, false>(r, 8) }
#[inline(never)] pub fn f_both<const N: usize, const H: usize>(r: &[[i16; N]; N]) -> [[i32; N]; N] { forward_new::<N, H, true>(r, 8) }
fn go<const N: usize, const H: usize>() {
    use std::{hint::black_box, time::Instant};
    let mut seed = 3u32;
    let mut next = || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 16) as i32 };
    for m in [255, 20] { let r = [[0i16; N]; N].map(|r| r.map(|_| (next() % (2 * m + 1) - m) as i16)); assert_eq!(f_old::<N, H>(&r), f_first::<N, H>(&r)); assert_eq!(f_old::<N, H>(&r), f_both::<N, H>(&r)); }
    for v in [255, -255] { let r = [[v; N]; N]; assert_eq!(f_old::<N, H>(&r), f_both::<N, H>(&r)); assert_eq!(f_old::<N, H>(&r), f_first::<N, H>(&r)); }
    let r = [[0i16; N]; N].map(|r| r.map(|_| (next() % 511 - 255) as i16));
    let n = 400_000_000 / (N * N * N);
    for (name, f) in [("old", f_old::<N, H> as fn(&_) -> _), ("first", f_first::<N, H>), ("both", f_both::<N, H>)] {
        let mut best = f64::MAX;
        for _ in 0..5 { let t = Instant::now(); for _ in 0..n / 5 { black_box(f(black_box(&r))); } best = best.min(t.elapsed().as_secs_f64() / (n / 5) as f64 * 1e9); }
        print!("{N} {name} {best:.0} ns  ");
    }
    println!();
}
fn main() { go::<4, 2>(); go::<8, 4>(); go::<16, 8>(); go::<32, 16>(); }
