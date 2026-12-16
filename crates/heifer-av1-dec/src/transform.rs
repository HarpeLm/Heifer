//! Inverse transforms (AV1 §7.13): DCT, ADST, identity and Walsh-Hadamard, in rows then
//! columns.
//!
//! Four rows or columns go through at once. Arithmetic wraps, so a stream outside the ranges the
//! specification requires gives wrong pixels instead of an overflow panic.

use crate::spec_tables::COS128_LOOKUP;

/// `DCT_DCT`.
pub const DCT_DCT: u8 = 0;
/// `IDTX`.
pub const IDTX: u8 = 9;

fn round2(x: i32, n: u32) -> i32 {
    x.wrapping_add((1 << n) >> 1) >> n
}

fn brev(bits: u32, x: usize) -> usize {
    x.reverse_bits() >> (usize::BITS - bits)
}

const COS256: [i32; 256] = {
    let mut t = [0i32; 256];
    let mut a = 0usize;
    while a < 256 {
        t[a] = match a {
            0..=64 => COS128_LOOKUP[a] as i32,
            65..=128 => -(COS128_LOOKUP[128 - a] as i32),
            129..=192 => -(COS128_LOOKUP[a - 128] as i32),
            _ => COS128_LOOKUP[256 - a] as i32,
        };
        a += 1;
    }
    t
};

#[inline(always)]
fn cos128(angle: i32) -> i32 {
    COS256[(angle & 255) as usize]
}

#[inline(always)]
fn sin128(angle: i32) -> i32 {
    COS256[((angle - 64) & 255) as usize]
}

/// Four rows or four columns.
type V4 = [i32; 4];

/// `Round2( a * c + b * s, 12 )`. The 20-bit rows of 12-bit pictures are `WIDE`: their products
/// need 64 bits.
#[inline(always)]
fn mul<const WIDE: bool>(a: V4, c: i32, b: V4, s: i32) -> V4 {
    std::array::from_fn(|k| {
        if WIDE {
            let sum = i64::from(a[k]) * i64::from(c) + i64::from(b[k]) * i64::from(s);
            ((sum + 2048) >> 12) as i32
        } else {
            round2(a[k].wrapping_mul(c).wrapping_add(b[k].wrapping_mul(s)), 12)
        }
    })
}

/// The butterfly rotation `B( a, b, angle, flip )`.
#[inline(always)]
fn bf<const WIDE: bool>(t: &mut [V4], a: usize, b: usize, angle: i32, flip: bool) {
    let (c, s) = (cos128(angle), sin128(angle));
    let (ta, tb) = (t[a], t[b]);
    let (a, b) = if flip { (b, a) } else { (a, b) };
    t[a] = mul::<WIDE>(ta, c, tb, -s);
    t[b] = mul::<WIDE>(ta, s, tb, c);
}

/// The Hadamard rotation `H( a, b, flip, r )`.
#[inline(always)]
fn hd(t: &mut [V4], a: usize, b: usize, flip: bool, r: u32) {
    let (a, b) = if flip { (b, a) } else { (a, b) };
    let (lo, hi) = (-(1 << (r - 1)), (1 << (r - 1)) - 1);
    let (ta, tb) = (t[a], t[b]);
    t[a] = std::array::from_fn(|k| ta[k].wrapping_add(tb[k]).max(lo).min(hi));
    t[b] = std::array::from_fn(|k| ta[k].wrapping_sub(tb[k]).max(lo).min(hi));
}

/// The inverse DCT process on the first `LEN` values of `t`.
fn dct<const LEN: usize, const WIDE: bool>(t: &mut [V4], r: u32) {
    let n = LEN.ilog2();
    let t: &mut [V4; LEN] = t.first_chunk_mut().expect("LEN samples");
    let copy = *t;
    for (i, v) in t.iter_mut().enumerate() {
        *v = copy[brev(n, i)];
    }
    let b = |t: &mut [V4], a: usize, b: usize, angle: usize, flip: bool| {
        bf::<WIDE>(t, a, b, angle as i32, flip)
    };
    if n == 6 {
        for i in 0..16 {
            b(t, 32 + i, 63 - i, 63 - 4 * brev(4, i), false);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            b(t, 16 + i, 31 - i, 6 + (brev(3, 7 - i) << 3), false);
        }
    }
    if n == 6 {
        for i in 0..16 {
            hd(t, 32 + i * 2, 33 + i * 2, i & 1 == 1, r);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            b(t, 8 + i, 15 - i, 12 + (brev(2, 3 - i) << 4), false);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            hd(t, 16 + 2 * i, 17 + 2 * i, i & 1 == 1, r);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..2 {
                b(
                    t,
                    62 - i * 4 - j,
                    33 + i * 4 + j,
                    60 - 16 * brev(2, i) + 64 * j,
                    true,
                );
            }
        }
    }
    if n >= 3 {
        for i in 0..2 {
            b(t, 4 + i, 7 - i, 56 - 32 * i, false);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            hd(t, 8 + 2 * i, 9 + 2 * i, i & 1 == 1, r);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..2 {
                b(
                    t,
                    30 - 4 * i - j,
                    17 + 4 * i + j,
                    24 + (j << 6) + ((1 - i) << 5),
                    true,
                );
            }
        }
    }
    if n == 6 {
        for i in 0..8 {
            for j in 0..2 {
                hd(t, 32 + i * 4 + j, 35 + i * 4 - j, i & 1 == 1, r);
            }
        }
    }
    for i in 0..2 {
        b(t, 2 * i, 2 * i + 1, 32 + 16 * i, i == 0);
    }
    if n >= 3 {
        for i in 0..2 {
            hd(t, 4 + 2 * i, 5 + 2 * i, i == 1, r);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            b(t, 14 - i, 9 + i, 48 + 64 * i, true);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            for j in 0..2 {
                hd(t, 16 + 4 * i + j, 19 + 4 * i - j, i & 1 == 1, r);
            }
        }
    }
    if n == 6 {
        for i in 0..2 {
            for j in 0..4 {
                b(
                    t,
                    61 - i * 8 - j,
                    34 + i * 8 + j,
                    56 - i * 32 + (j >> 1) * 64,
                    true,
                );
            }
        }
    }
    for i in 0..2 {
        hd(t, i, 3 - i, false, r);
    }
    if n >= 3 {
        b(t, 6, 5, 32, true);
    }
    if n >= 4 {
        for i in 0..2 {
            for j in 0..2 {
                hd(t, 8 + 4 * i + j, 11 + 4 * i - j, i == 1, r);
            }
        }
    }
    if n >= 5 {
        for i in 0..4 {
            b(t, 29 - i, 18 + i, 48 + (i >> 1) * 64, true);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..4 {
                hd(t, 32 + 8 * i + j, 39 + 8 * i - j, i & 1 == 1, r);
            }
        }
    }
    if n >= 3 {
        for i in 0..4 {
            hd(t, i, 7 - i, false, r);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            b(t, 13 - i, 10 + i, 32, true);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..4 {
                hd(t, 16 + i * 8 + j, 23 + i * 8 - j, i == 1, r);
            }
        }
    }
    if n == 6 {
        for i in 0..8 {
            b(t, 59 - i, 36 + i, if i < 4 { 48 } else { 112 }, true);
        }
    }
    if n >= 4 {
        for i in 0..8 {
            hd(t, i, 15 - i, false, r);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            b(t, 27 - i, 20 + i, 32, true);
        }
    }
    if n == 6 {
        for i in 0..8 {
            hd(t, 32 + i, 47 - i, false, r);
            hd(t, 48 + i, 63 - i, true, r);
        }
    }
    if n >= 5 {
        for i in 0..16 {
            hd(t, i, 31 - i, false, r);
        }
    }
    if n == 6 {
        for i in 0..8 {
            b(t, 55 - i, 40 + i, 32, true);
        }
    }
    if n == 6 {
        for i in 0..32 {
            hd(t, i, 63 - i, false, r);
        }
    }
}

fn adst_in_permute(t: &mut [V4]) {
    let n0 = t.len();
    let mut copy = [[0; 4]; 16];
    copy[..n0].copy_from_slice(t);
    for (i, v) in t.iter_mut().enumerate() {
        *v = copy[if i & 1 == 1 { i - 1 } else { n0 - i - 1 }];
    }
}

fn adst_out_permute(t: &mut [V4], n: u32) {
    let mut copy = [[0; 4]; 16];
    copy[..t.len()].copy_from_slice(t);
    for (i, v) in t.iter_mut().enumerate() {
        let a = (i >> 3) & 1;
        let b = ((i >> 2) & 1) ^ ((i >> 3) & 1);
        let c = ((i >> 1) & 1) ^ ((i >> 2) & 1);
        let d = (i & 1) ^ ((i >> 1) & 1);
        let idx = ((d << 3) | (c << 2) | (b << 1) | a) >> (4 - n);
        *v = if i & 1 == 1 {
            copy[idx].map(i32::wrapping_neg)
        } else {
            copy[idx]
        };
    }
}

fn adst4<const WIDE: bool>(t: &mut [V4]) {
    // From SINPI_1_9..SINPI_4_9: 1321, 2482, 3344, 3803.
    const MATRIX: [[i32; 4]; 4] = [
        [1321, 3344, 3803, 2482],
        [2482, 3344, -1321, -3803],
        [3344, 0, -3344, 3344],
        [3803, -3344, 2482, -1321],
    ];
    let [a, b, c, d] = [t[0], t[1], t[2], t[3]];
    for (v, m) in t.iter_mut().zip(MATRIX) {
        for k in 0..4 {
            let products = [(a[k], m[0]), (b[k], m[1]), (c[k], m[2]), (d[k], m[3])];
            v[k] = if WIDE {
                let sum: i64 = products
                    .iter()
                    .map(|&(v, m)| i64::from(v) * i64::from(m))
                    .sum();
                ((sum + 2048) >> 12) as i32
            } else {
                let add = |sum: i32, (v, m): (i32, i32)| sum.wrapping_add(v.wrapping_mul(m));
                round2(products.into_iter().fold(0, add), 12)
            };
        }
    }
}

fn adst8<const WIDE: bool>(t: &mut [V4], r: u32) {
    adst_in_permute(t);
    for i in 0..4 {
        bf::<WIDE>(t, 2 * i, 2 * i + 1, 60 - 16 * i as i32, true);
    }
    for i in 0..4 {
        hd(t, i, 4 + i, false, r);
    }
    for i in 0..2 {
        bf::<WIDE>(t, 4 + 3 * i, 5 + i, 48 - 32 * i as i32, true);
    }
    for i in 0..2 {
        for j in 0..2 {
            hd(t, 4 * j + i, 2 + 4 * j + i, false, r);
        }
    }
    for i in 0..2 {
        bf::<WIDE>(t, 2 + 4 * i, 3 + 4 * i, 32, true);
    }
    adst_out_permute(t, 3);
}

fn adst16<const WIDE: bool>(t: &mut [V4], r: u32) {
    adst_in_permute(t);
    for i in 0..8 {
        bf::<WIDE>(t, 2 * i, 2 * i + 1, 62 - 8 * i as i32, true);
    }
    for i in 0..8 {
        hd(t, i, 8 + i, false, r);
    }
    for i in 0..2 {
        bf::<WIDE>(t, 8 + 2 * i, 9 + 2 * i, 56 - 32 * i as i32, true);
        bf::<WIDE>(t, 13 + 2 * i, 12 + 2 * i, 8 + 32 * i as i32, true);
    }
    for i in 0..4 {
        for j in 0..2 {
            hd(t, 8 * j + i, 4 + 8 * j + i, false, r);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            bf::<WIDE>(
                t,
                4 + 8 * j + 3 * i,
                5 + 8 * j + i,
                48 - 32 * i as i32,
                true,
            );
        }
    }
    for i in 0..2 {
        for j in 0..4 {
            hd(t, 4 * j + i, 2 + 4 * j + i, false, r);
        }
    }
    for i in 0..4 {
        bf::<WIDE>(t, 2 + 4 * i, 3 + 4 * i, 32, true);
    }
    adst_out_permute(t, 4);
}

fn identity<const WIDE: bool>(t: &mut [V4], n: u32) {
    for v in t.iter_mut() {
        *v = match n {
            2 => mul::<WIDE>(*v, 5793, [0; 4], 0),
            3 => v.map(|v| v.wrapping_mul(2)),
            4 => mul::<WIDE>(*v, 11586, [0; 4], 0),
            _ => v.map(|v| v.wrapping_mul(4)),
        };
    }
}

fn wht(t: &mut [i32], shift: u32) {
    let mut a = t[0] >> shift;
    let mut c = t[1] >> shift;
    let mut d = t[2] >> shift;
    let mut b = t[3] >> shift;
    a = a.wrapping_add(c);
    d = d.wrapping_sub(b);
    let e = (a.wrapping_sub(d)) >> 1;
    b = e.wrapping_sub(b);
    c = e.wrapping_sub(c);
    a = a.wrapping_sub(b);
    d = d.wrapping_add(c);
    t[..4].copy_from_slice(&[a, b, c, d]);
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Dct,
    Adst,
    Identity,
}

fn transform_1d<const WIDE: bool>(t: &mut [V4], kind: Kind, n: u32, r: u32) {
    match (kind, n) {
        (Kind::Dct, 2) => dct::<4, WIDE>(t, r),
        (Kind::Dct, 3) => dct::<8, WIDE>(t, r),
        (Kind::Dct, 4) => dct::<16, WIDE>(t, r),
        (Kind::Dct, 5) => dct::<32, WIDE>(t, r),
        (Kind::Dct, _) => dct::<64, WIDE>(t, r),
        (Kind::Adst, 2) => adst4::<WIDE>(t),
        (Kind::Adst, 3) => adst8::<WIDE>(t, r),
        (Kind::Adst, _) => adst16::<WIDE>(t, r),
        (Kind::Identity, _) => identity::<WIDE>(t, n),
    }
}

#[inline(always)]
fn transpose(m: [V4; 4]) -> [V4; 4] {
    std::array::from_fn(|i| std::array::from_fn(|j| m[j][i]))
}

/// The 2D inverse transform process: `dequant` holds the `min(32, w)` by `min(32, h)` dequantized
/// coefficients row by row, zero from row `rows` on, the result is the `w` by `h` residual.
#[allow(clippy::too_many_arguments)]
pub fn inverse_2d_into(
    dequant: &[i32],
    rows: usize,
    log2w: u32,
    log2h: u32,
    tx_type: u8,
    lossless: bool,
    row_shift: u32,
    bit_depth: u32,
    residual: &mut [i32],
) {
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let tw = w.min(32);
    let row_range = bit_depth + 8;
    let col_range = (bit_depth + 6).max(16);
    let row_kind = match tx_type {
        0 | 1 | 4 | 11 => Kind::Dct,
        2 | 3 | 5..=8 | 13 | 15 => Kind::Adst,
        _ => Kind::Identity,
    };
    let col_kind = match tx_type {
        0 | 2 | 5 | 10 => Kind::Dct,
        1 | 3 | 4 | 6..=8 | 12 | 14 => Kind::Adst,
        _ => Kind::Identity,
    };
    let residual = &mut residual[..w * h];
    if lossless {
        let mut t: [i32; 16] = dequant[..16].try_into().unwrap();
        for row in t.chunks_exact_mut(4) {
            wht(row, 2);
        }
        for j in 0..4 {
            let mut col = [t[j], t[4 + j], t[8 + j], t[12 + j]];
            wht(&mut col, 0);
            for (i, v) in col.into_iter().enumerate() {
                residual[i * 4 + j] = v;
            }
        }
        return;
    }
    // Small blocks, the most common, do not pay for zeroing 64 rows.
    let (mut tiny, mut small, mut large);
    let t = if w.max(h) <= 8 {
        tiny = [[0; 4]; 8];
        &mut tiny[..]
    } else if w.max(h) <= 16 {
        small = [[0; 4]; 16];
        &mut small[..]
    } else {
        large = [[0; 4]; 64];
        &mut large[..]
    };
    let (lo, hi) = (-(1i32 << (col_range - 1)), (1i32 << (col_range - 1)) - 1);
    let rows = rows.next_multiple_of(4);
    for i in (0..rows).step_by(4) {
        for j in (0..tw).step_by(4) {
            let m = std::array::from_fn(|k| dequant[(i + k) * tw + j..][..4].try_into().unwrap());
            t[j..j + 4].copy_from_slice(&transpose(m));
        }
        t[tw..w].fill([0; 4]);
        if log2w.abs_diff(log2h) == 1 {
            for v in &mut t[..tw] {
                *v = mul::<true>(*v, 2896, [0; 4], 0);
            }
        }
        if bit_depth > 10 {
            transform_1d::<true>(&mut t[..w], row_kind, log2w, row_range);
        } else {
            transform_1d::<false>(&mut t[..w], row_kind, log2w, row_range);
        }
        for j in (0..w).step_by(4) {
            let m = transpose([t[j], t[j + 1], t[j + 2], t[j + 3]]);
            for (k, row) in m.into_iter().enumerate() {
                let row = row.map(|v| round2(v, row_shift).max(lo).min(hi));
                residual[(i + k) * w + j..][..4].copy_from_slice(&row);
            }
        }
    }
    for j in (0..w).step_by(4) {
        let col = &mut t[..h];
        let (top, rest) = col.split_at_mut(rows);
        for (v, row) in top.iter_mut().zip(residual.chunks_exact(w)) {
            *v = row[j..j + 4].try_into().unwrap();
        }
        rest.fill([0; 4]);
        transform_1d::<false>(col, col_kind, log2h, col_range);
        for (v, row) in col.iter().zip(residual.chunks_exact_mut(w)) {
            row[j..j + 4].copy_from_slice(&v.map(|v| round2(v, 4)));
        }
    }
}

#[cfg(test)]
pub fn inverse_2d(
    dequant: &[i32],
    log2w: u32,
    log2h: u32,
    tx_type: u8,
    lossless: bool,
    row_shift: u32,
    bit_depth: u32,
) -> Vec<i32> {
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let mut residual = vec![0i32; w * h];
    inverse_2d_into(
        dequant,
        h.min(32),
        log2w,
        log2h,
        tx_type,
        lossless,
        row_shift,
        bit_depth,
        &mut residual,
    );
    residual
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Floating-point inverse DCT-II, scaled as AV1's: `X[0]` weight 1/√2.
    fn reference_idct(input: &[f64]) -> Vec<f64> {
        let n = input.len();
        (0..n)
            .map(|x| {
                input
                    .iter()
                    .enumerate()
                    .map(|(k, &c)| {
                        let scale = if k == 0 {
                            std::f64::consts::FRAC_1_SQRT_2
                        } else {
                            1.0
                        };
                        scale
                            * c
                            * (std::f64::consts::PI * (2 * x + 1) as f64 * k as f64
                                / (2 * n) as f64)
                                .cos()
                    })
                    .sum::<f64>()
            })
            .collect()
    }

    #[test]
    fn dct_matches_the_continuous_transform() {
        for n in 2..=6 {
            let len = 1usize << n;
            let input: Vec<i32> = (0..len)
                .map(|i| ((i * 37 + 11) % 200) as i32 * 8 - 800)
                .collect();
            let mut t: Vec<V4> = input.iter().map(|&v| [v; 4]).collect();
            transform_1d::<true>(&mut t, Kind::Dct, n, 24);
            let expected = reference_idct(&input.iter().map(|&v| f64::from(v)).collect::<Vec<_>>());
            for (i, (&[got, ..], want)) in t.iter().zip(expected).enumerate() {
                // Each of the n stages rounds once.
                assert!(
                    (f64::from(got) - want).abs() <= f64::from(n),
                    "n={n} i={i}: {got} vs {want}"
                );
            }
        }
    }

    #[test]
    fn adst4_matches_the_continuous_transform() {
        // AV1's ADST4 is the DST-VII: out[x] = Σ in[k]·sin(π(2x+1)(k+1)/9)·√(4/9)·√2 / √2.
        let input = [400, -300, 200, -100];
        let mut t = input.map(|v| [v; 4]);
        adst4::<false>(&mut t);
        for (x, &[got, ..]) in t.iter().enumerate() {
            let want: f64 = input
                .iter()
                .enumerate()
                .map(|(k, &c)| {
                    f64::from(c)
                        * (std::f64::consts::PI * ((x + 1) * (2 * k + 1)) as f64 / 9.0).sin()
                        * (8.0f64 / 9.0).sqrt()
                        * std::f64::consts::FRAC_1_SQRT_2
                        * 2.0f64.sqrt()
                })
                .sum();
            assert!(
                (f64::from(got) - want).abs() < 2.0,
                "x={x}: {got} vs {want}"
            );
        }
    }

    #[test]
    fn adst_is_orthogonal() {
        // Energy is kept up to the transform's scale: √(N/2) for AV1's integer ADSTs.
        for n in 3..=4u32 {
            let len = 1usize << n;
            for k in 0..len {
                let mut t = vec![[0; 4]; len];
                t[k] = [4096; 4];
                transform_1d::<true>(&mut t, Kind::Adst, n, 24);
                let energy: f64 = t.iter().map(|v| f64::from(v[0]).powi(2)).sum();
                let want = 4096f64.powi(2) * len as f64 / 2.0;
                assert!(
                    (energy / want - 1.0).abs() < 0.01,
                    "n={n} k={k}: {energy} vs {want}"
                );
            }
        }
    }

    #[test]
    fn dc_only_blocks_are_flat() {
        for (log2w, log2h, shift) in [
            (2, 2, 0),
            (3, 3, 1),
            (4, 4, 2),
            (5, 5, 2),
            (6, 6, 2),
            (3, 4, 1),
        ] {
            let tw = 1usize << log2w.min(5);
            let th = 1usize << log2h.min(5);
            let mut dequant = vec![0; tw * th];
            dequant[0] = 1024;
            let res = inverse_2d(&dequant, log2w, log2h, DCT_DCT, false, shift, 8);
            assert!(res.iter().all(|&v| v == res[0]), "{log2w}x{log2h}: {res:?}");
            assert!(res[0] > 0);
        }
    }

    #[test]
    fn walsh_hadamard_round_trips() {
        // Lossless: forward WHT (libaom's av1_fwht4x4) of a residual, then the inverse.
        let block = [[3, -1, 0, 2], [0, 5, -4, 1], [7, 0, 0, -2], [1, 1, 1, 1]];
        let coeffs = fwht4x4(&block);
        let res = inverse_2d(&coeffs, 2, 2, DCT_DCT, true, 0, 8);
        for i in 0..4 {
            for j in 0..4 {
                assert_eq!(res[i * 4 + j], block[i][j], "({i}, {j})");
            }
        }
    }

    /// libaom's `av1_fwht4x4_c` with the AV1 `UNIT_QUANT_SHIFT` of 2.
    fn fwht4x4(input: &[[i32; 4]; 4]) -> Vec<i32> {
        let mut tmp = [[0i32; 4]; 4];
        let mut out = vec![0i32; 16];
        for i in 0..4 {
            let (mut a1, mut b1, mut c1, mut d1) =
                (input[0][i], input[1][i], input[2][i], input[3][i]);
            a1 += b1;
            d1 -= c1;
            let e1 = (a1 - d1) >> 1;
            b1 = e1 - b1;
            c1 = e1 - c1;
            a1 -= c1;
            d1 += b1;
            tmp[0][i] = a1;
            tmp[1][i] = c1;
            tmp[2][i] = d1;
            tmp[3][i] = b1;
        }
        for i in 0..4 {
            let (mut a1, mut b1, mut c1, mut d1) = (tmp[i][0], tmp[i][1], tmp[i][2], tmp[i][3]);
            a1 += b1;
            d1 -= c1;
            let e1 = (a1 - d1) >> 1;
            b1 = e1 - b1;
            c1 = e1 - c1;
            a1 -= c1;
            d1 += b1;
            out[i * 4] = a1 * 4;
            out[i * 4 + 1] = c1 * 4;
            out[i * 4 + 2] = d1 * 4;
            out[i * 4 + 3] = b1 * 4;
        }
        out
    }
}
