//! Transforms of the fast engine (H.265 §8.6.4), written for vector registers: the first pass
//! works on whole rows, the second one adds rows of the basis weighted by each sample, so that
//! nothing is transposed.

use heifer_hevc_dec::recon::{DCT32, DST4};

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

/// The sum of the rows, each times its weight.
#[inline(always)]
fn weigh<const N: usize>(rows: &[[i32; N]], weights: &[i32], out: &mut [i32; N], add: i32) {
    if N == 32 || cfg!(target_arch = "x86_64") && N == 16 {
        // Whole rows, for registers of any width; four at once, to read and write `out` less.
        // NEON is slower with whole rows of 16.
        *out = [add; N];
        let (fours, rest) = rows.as_chunks::<4>();
        let (weights, last) = weights[..rows.len()].as_chunks::<4>();
        for ([a, b, c, d], w) in fours.iter().zip(weights) {
            for x in 0..N {
                out[x] += w[0] * a[x] + w[1] * b[x] + w[2] * c[x] + w[3] * d[x];
            }
        }
        for (row, w) in rest.iter().zip(last) {
            for (o, &v) in out.iter_mut().zip(row) {
                *o += w * v;
            }
        }
        return;
    }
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
pub(crate) fn forward<const N: usize, const H: usize>(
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

/// Inverse DCT of coefficients that are zero from column `width` and row `height` on.
#[inline(always)]
pub(crate) fn inverse<const N: usize, const H: usize>(
    c: &[[i32; N]; N],
    (width, height): (usize, usize),
    bit_depth: u8,
) -> [[i32; N]; N] {
    let basis = &BASES[N.trailing_zeros() as usize - 2];
    let shift2 = 20 - i32::from(bit_depth);
    let mut rows = [[[0; N]; H]; 2];
    for (k, row) in c[..height].iter().enumerate() {
        rows[k % 2][k / 2] = *row;
    }
    let (evens, odds) = (height.div_ceil(2), height / 2);
    let (left, right) = (width.div_ceil(2), width / 2);
    let mut out = [[0; N]; N];
    for y in 0..H {
        let (mut even, mut odd) = ([0; N], [0; N]);
        weigh(&rows[0][..evens], &basis.by_position[0][y], &mut even, 64);
        weigh(&rows[1][..odds], &basis.by_position[1][y], &mut odd, 0);
        let mut both = [[0; N]; 2];
        for x in 0..N {
            both[0][x] = ((even[x] + odd[x]) >> 7).clamp(-32768, 32767);
            both[1][x] = ((even[x] - odd[x]) >> 7).clamp(-32768, 32767);
        }
        for (row, y) in both.iter().zip([y, N - 1 - y]) {
            let mut half = [[0; H]; 2];
            for x in 0..H {
                half[0][x] = row[2 * x];
                half[1][x] = row[2 * x + 1];
            }
            let even: [i32; H] = combine(&half[0][..left], &basis.by_frequency[0]);
            let odd: [i32; H] = combine(&half[1][..right], &basis.by_frequency[1]);
            for x in 0..H {
                let (e, o) = (even[x] + (1 << (shift2 - 1)), odd[x]);
                out[y][x] = (e + o) >> shift2;
                out[y][N - 1 - x] = (e - o) >> shift2;
            }
        }
    }
    out
}

/// [`DST4`] as `[position][frequency]`.
static DST4_BY_POSITION: [[i32; 4]; 4] = {
    let mut t = [[0; 4]; 4];
    let mut i = 0;
    while i < 16 {
        t[i % 4][i / 4] = DST4[i / 4][i % 4];
        i += 1;
    }
    t
};

/// The sum of four rows of weights, each times a value.
#[inline(always)]
fn weigh4(values: [i32; 4], weights: &[[i32; 4]; 4]) -> [i32; 4] {
    let mut sum = [0; 4];
    for (v, w) in values.into_iter().zip(weights) {
        for (s, w) in sum.iter_mut().zip(w) {
            *s += v * w;
        }
    }
    sum
}

/// Forward DST of 4×4 intra luma blocks.
#[inline(always)]
pub(crate) fn forward_dst(r: &[[i32; 4]; 4], bit_depth: u8) -> [[i32; 4]; 4] {
    let shift1 = i32::from(bit_depth) - 7;
    let mut out = [[0; 4]; 4];
    for (out, basis) in out.iter_mut().zip(&DST4) {
        let mut row = [0; 4];
        weigh(r, basis, &mut row, 1 << shift1 >> 1);
        let row = row.map(|v| v >> shift1);
        *out = weigh4(row, &DST4_BY_POSITION).map(|v| (v + 128) >> 8);
    }
    out
}

/// Inverse DST of 4×4 intra luma blocks.
#[inline(always)]
pub(crate) fn inverse_dst(c: &[[i32; 4]; 4], bit_depth: u8) -> [[i32; 4]; 4] {
    let shift2 = 20 - i32::from(bit_depth);
    let mut out = [[0; 4]; 4];
    for (y, out) in out.iter_mut().enumerate() {
        let mut row = [0; 4];
        weigh(c, &DST4.map(|b| b[y]), &mut row, 64);
        let row = row.map(|v| (v >> 7).clamp(-32768, 32767));
        *out = weigh4(row, &DST4).map(|v| (v + (1 << (shift2 - 1))) >> shift2);
    }
    out
}

/// Sum of absolute Hadamard-transformed differences of an 8×8 block of up to 8 bits, on the scale
/// of a sum of absolute differences. `block` is lost.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[inline(never)]
pub(crate) fn satd8(block: &mut [i16; 64], buffer: &mut [i16; 64]) -> u32 {
    /// One of the six steps of the Hadamard transform of 8×8 samples, which is that of 64 samples
    /// in a row: sums and differences of neighbours, put in the two halves, or of the halves, put
    /// next to each other. SSE2 has no instruction to take neighbours apart, others do it faster.
    ///
    /// Not inlined: next to the other steps, the compiler takes the buffers apart into single
    /// samples and loses the vector loop.
    #[cfg_attr(target_arch = "x86_64", multiversion::inherit_target)]
    #[inline(never)]
    fn step(from: &[i16; 64], to: &mut [i16; 64]) {
        for i in 0..32 {
            if HALVES {
                let (a, b) = (from[i], from[i + 32]);
                (to[2 * i], to[2 * i + 1]) = (a + b, a - b);
            } else {
                let (a, b) = (from[2 * i], from[2 * i + 1]);
                (to[i], to[i + 32]) = (a + b, a - b);
            }
        }
    }
    const HALVES: bool = cfg!(target_arch = "x86_64");

    for _ in 0..2 {
        step(block, buffer);
        step(buffer, block);
    }
    step(block, buffer);
    // The sixth step and the sum: |a + b| + |a - b| is twice the larger of |a| and |b|.
    let larger = |a: i16, b: i16| u32::from(a.unsigned_abs().max(b.unsigned_abs()));
    let sum: u32 = if HALVES {
        let (a, b) = buffer.split_at(32);
        a.iter().zip(b).map(|(&a, &b)| larger(a, b)).sum()
    } else {
        let pairs = buffer.as_chunks::<2>().0;
        pairs.iter().map(|&[a, b]| larger(a, b)).sum()
    };
    (sum + 2) >> 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::forward_transform;

    /// A residual with all frequencies.
    fn residual<const N: usize>(max: i32) -> [[i32; N]; N] {
        let mut seed = 3u32;
        [[0; N]; N].map(|row| {
            row.map(|_: i32| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as i32 % (2 * max + 1) - max
            })
        })
    }

    fn check<const N: usize, const H: usize>() {
        for depth in [8, 10] {
            let r = residual::<N>((1 << depth) - 1);
            let c = forward::<N, H>(&r, depth);
            let mut expected = vec![0; N * N];
            let log2 = N.trailing_zeros() as u8;
            forward_transform(r.as_flattened(), log2, false, depth, &mut expected);
            assert_eq!(c.as_flattened(), expected);
            // The way back only loses the rounding.
            let back = inverse::<N, H>(&c, (N, N), depth);
            for (a, b) in back.as_flattened().iter().zip(r.as_flattened()) {
                assert!(a.abs_diff(*b) <= 16, "{N} {depth}: {a} {b}");
            }
        }
    }

    #[test]
    fn forward_matches_the_other_engine() {
        check::<4, 2>();
        check::<8, 4>();
        check::<16, 8>();
        check::<32, 16>();
        let r = residual::<4>(255);
        let mut expected = [0; 16];
        forward_transform(r.as_flattened(), 2, true, 8, &mut expected);
        assert_eq!(forward_dst(&r, 8).as_flattened(), expected);
    }

    /// The six steps, sample by sample.
    #[test]
    fn satd_matches_all_the_steps() {
        let r = residual::<8>(255);
        let mut block: [i16; 64] = std::array::from_fn(|i| r[i / 8][i % 8] as i16);
        let mut all = block.map(i32::from);
        for bit in 0..6 {
            for i in (0..64).filter(|i| i >> bit & 1 == 0) {
                let (a, b) = (all[i], all[i | 1 << bit]);
                (all[i], all[i | 1 << bit]) = (a + b, a - b);
            }
        }
        let sum: u32 = all.iter().map(|v| v.unsigned_abs()).sum();
        assert_eq!(satd8(&mut block, &mut [0; 64]), (sum + 4) >> 3);
    }

    #[test]
    fn satd_of_a_flat_block_is_its_sum() {
        assert_eq!(satd8(&mut [4; 64], &mut [0; 64]), 64 * 4 / 8);
    }
}
