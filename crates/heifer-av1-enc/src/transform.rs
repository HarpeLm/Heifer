//! Fast integer forward transforms (AV1 §7.13 adjoint butterflies) and Walsh-Hadamard.

use heifer_av1_dec::spec_tables::{
    COS128_LOOKUP, TRANSFORM_ROW_SHIFT, TX_HEIGHT_LOG2, TX_WIDTH_LOG2,
};

/// Number of transform sizes (`TX_SIZES_ALL`).
#[cfg(test)]
pub(crate) const TX_SIZES: usize = 19;

/// Exact integer forward 4×4 Walsh-Hadamard transform (matching AV1 lossless `WHT_WHT`).
///
/// The returned values equal `av1_fwht4x4 / 4`, because `base_q_idx = 0` dequantizes each level by
/// multiplying by `DC_QLOOKUP[table][0] = AC_QLOOKUP[table][0] = 4`.
pub(crate) fn fwht4x4(residual: &[i32]) -> [i32; 16] {
    let mut tmp = [[0i32; 4]; 4];
    for i in 0..4 {
        let (mut a1, mut b1, mut c1, mut d1) = (
            residual[i],
            residual[4 + i],
            residual[8 + i],
            residual[12 + i],
        );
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
    let mut out = [0i32; 16];
    for i in 0..4 {
        let (mut a1, mut b1, mut c1, mut d1) = (tmp[i][0], tmp[i][1], tmp[i][2], tmp[i][3]);
        a1 += b1;
        d1 -= c1;
        let e1 = (a1 - d1) >> 1;
        b1 = e1 - b1;
        c1 = e1 - c1;
        a1 -= c1;
        d1 += b1;
        out[i * 4] = a1;
        out[i * 4 + 1] = c1;
        out[i * 4 + 2] = d1;
        out[i * 4 + 3] = b1;
    }
    out
}

#[inline(always)]
fn cos128(angle: i32) -> i64 {
    let a = (angle & 255) as usize;
    let c = |i: usize| i64::from(COS128_LOOKUP[i]);
    match a {
        0..=64 => c(a),
        65..=128 => -c(128 - a),
        129..=192 => -c(a - 128),
        _ => c(256 - a),
    }
}

#[inline(always)]
fn sin128(angle: i32) -> i64 {
    cos128(angle - 64)
}

#[inline(always)]
fn brev(bits: u32, x: usize) -> usize {
    x.reverse_bits() >> (usize::BITS - bits)
}

#[inline(always)]
fn round2_i64(x: i64, n: u32) -> i64 {
    if n == 0 {
        x
    } else if x >= 0 {
        (x + (1i64 << (n - 1))) >> n
    } else {
        -((-x + (1i64 << (n - 1))) >> n)
    }
}

/// Forward adjoint of decoder's `bf`: inverts 2×2 rotation `angle` (with optional pre-read swap).
#[inline(always)]
fn fbf(t: &mut [i64], a: usize, b: usize, angle: i32, flip: bool) {
    let (c, s) = (cos128(angle), sin128(angle));
    let (u, v) = if flip { (t[b], t[a]) } else { (t[a], t[b]) };
    t[a] = round2_i64(u * c + v * s, 12);
    t[b] = round2_i64(-u * s + v * c, 12);
}

/// Forward adjoint of decoder's `hd`.
#[inline(always)]
fn fhd(t: &mut [i64], a: usize, b: usize, flip: bool) {
    let (a, b) = if flip { (b, a) } else { (a, b) };
    let (u, v) = (t[a], t[b]);
    t[a] = u + v;
    t[b] = u - v;
}

/// Forward 1D DCT butterfly (adjoint of `heifer_av1_dec::transform::dct`, stages 30..=1).
fn fdct<const LEN: usize>(t: &mut [i64]) {
    let n = LEN.ilog2();
    let t: &mut [i64; LEN] = t.first_chunk_mut().expect("LEN samples");
    let b = |t: &mut [i64], a: usize, b: usize, angle: usize, flip: bool| {
        fbf(t, a, b, angle as i32, flip)
    };

    if n == 6 {
        for i in 0..32 {
            fhd(t, i, 63 - i, false);
        }
        for i in 0..8 {
            b(t, 55 - i, 40 + i, 32, true);
        }
    }
    if n >= 5 {
        for i in 0..16 {
            fhd(t, i, 31 - i, false);
        }
    }
    if n == 6 {
        for i in 0..8 {
            fhd(t, 48 + i, 63 - i, true);
            fhd(t, 32 + i, 47 - i, false);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            b(t, 27 - i, 20 + i, 32, true);
        }
    }
    if n >= 4 {
        for i in 0..8 {
            fhd(t, i, 15 - i, false);
        }
    }
    if n == 6 {
        for i in 0..8 {
            b(t, 59 - i, 36 + i, if i < 4 { 48 } else { 112 }, true);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..4 {
                fhd(t, 16 + i * 8 + j, 23 + i * 8 - j, i == 1);
            }
        }
    }
    if n >= 4 {
        for i in 0..2 {
            b(t, 13 - i, 10 + i, 32, true);
        }
    }
    if n >= 3 {
        for i in 0..4 {
            fhd(t, i, 7 - i, false);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..4 {
                fhd(t, 32 + 8 * i + j, 39 + 8 * i - j, i & 1 == 1);
            }
        }
    }
    if n >= 5 {
        for i in 0..4 {
            b(t, 29 - i, 18 + i, 48 + (i >> 1) * 64, true);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            for j in 0..2 {
                fhd(t, 8 + 4 * i + j, 11 + 4 * i - j, i == 1);
            }
        }
    }
    if n >= 3 {
        b(t, 6, 5, 32, true);
    }
    for i in 0..2 {
        fhd(t, i, 3 - i, false);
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
    if n >= 5 {
        for i in 0..4 {
            for j in 0..2 {
                fhd(t, 16 + 4 * i + j, 19 + 4 * i - j, i & 1 == 1);
            }
        }
    }
    if n >= 4 {
        for i in 0..2 {
            b(t, 14 - i, 9 + i, 48 + 64 * i, true);
        }
    }
    if n >= 3 {
        for i in 0..2 {
            fhd(t, 4 + 2 * i, 5 + 2 * i, i == 1);
        }
    }
    for i in 0..2 {
        b(t, 2 * i, 2 * i + 1, 32 + 16 * i, i == 0);
    }
    if n == 6 {
        for i in 0..8 {
            for j in 0..2 {
                fhd(t, 32 + i * 4 + j, 35 + i * 4 - j, i & 1 == 1);
            }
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
    if n >= 4 {
        for i in 0..4 {
            fhd(t, 8 + 2 * i, 9 + 2 * i, i & 1 == 1);
        }
    }
    if n >= 3 {
        for i in 0..2 {
            b(t, 4 + i, 7 - i, 56 - 32 * i, false);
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
    if n >= 5 {
        for i in 0..8 {
            fhd(t, 16 + 2 * i, 17 + 2 * i, i & 1 == 1);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            b(t, 8 + i, 15 - i, 12 + (brev(2, 3 - i) << 4), false);
        }
    }
    if n == 6 {
        for i in 0..16 {
            fhd(t, 32 + i * 2, 33 + i * 2, i & 1 == 1);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            b(t, 16 + i, 31 - i, 6 + (brev(3, 7 - i) << 3), false);
        }
    }
    if n == 6 {
        for i in 0..16 {
            b(t, 32 + i, 63 - i, 63 - 4 * brev(4, i), false);
        }
    }

    let copy = *t;
    for (i, v) in t.iter_mut().enumerate() {
        *v = copy[brev(n, i)];
    }
}

fn fadst_out_unpermute(t: &mut [i64], n: u32) {
    let mut copy = [0i64; 16];
    let len = t.len();
    copy[..len].copy_from_slice(t);
    for (i, &c) in copy[..len].iter().enumerate() {
        let a = (i >> 3) & 1;
        let b = ((i >> 2) & 1) ^ ((i >> 3) & 1);
        let cbit = ((i >> 1) & 1) ^ ((i >> 2) & 1);
        let d = (i & 1) ^ ((i >> 1) & 1);
        let idx = ((d << 3) | (cbit << 2) | (b << 1) | a) >> (4 - n);
        t[idx] = if i & 1 == 1 { -c } else { c };
    }
}

fn fadst_in_unpermute(t: &mut [i64]) {
    let n0 = t.len();
    let mut copy = [0i64; 16];
    copy[..n0].copy_from_slice(t);
    for (i, &c) in copy[..n0].iter().enumerate() {
        let orig = if i & 1 == 1 { i - 1 } else { n0 - i - 1 };
        t[orig] = c;
    }
}

fn fadst4(t: &mut [i64]) {
    let [x0, x1, x2, x3] = [t[0], t[1], t[2], t[3]];
    t[0] = round2_i64(1321 * x0 + 2482 * x1 + 3344 * x2 + 3803 * x3, 12);
    t[1] = round2_i64(3344 * x0 + 3344 * x1 - 3344 * x3, 12);
    t[2] = round2_i64(3803 * x0 - 1321 * x1 - 3344 * x2 + 2482 * x3, 12);
    t[3] = round2_i64(2482 * x0 - 3803 * x1 + 3344 * x2 - 1321 * x3, 12);
}

fn fadst8(t: &mut [i64]) {
    fadst_out_unpermute(t, 3);
    for i in 0..2 {
        fbf(t, 2 + 4 * i, 3 + 4 * i, 32, true);
    }
    for i in 0..2 {
        for j in 0..2 {
            fhd(t, 4 * j + i, 2 + 4 * j + i, false);
        }
    }
    for i in 0..2 {
        fbf(t, 4 + 3 * i, 5 + i, 48 - 32 * i as i32, true);
    }
    for i in 0..4 {
        fhd(t, i, 4 + i, false);
    }
    for i in 0..4 {
        fbf(t, 2 * i, 2 * i + 1, 60 - 16 * i as i32, true);
    }
    fadst_in_unpermute(t);
}

fn fadst16(t: &mut [i64]) {
    fadst_out_unpermute(t, 4);
    for i in 0..4 {
        fbf(t, 2 + 4 * i, 3 + 4 * i, 32, true);
    }
    for i in 0..2 {
        for j in 0..4 {
            fhd(t, 4 * j + i, 2 + 4 * j + i, false);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            fbf(
                t,
                4 + 8 * j + 3 * i,
                5 + 8 * j + i,
                48 - 32 * i as i32,
                true,
            );
        }
    }
    for i in 0..4 {
        for j in 0..2 {
            fhd(t, 8 * j + i, 4 + 8 * j + i, false);
        }
    }
    for i in 0..2 {
        fbf(t, 8 + 2 * i, 9 + 2 * i, 56 - 32 * i as i32, true);
        fbf(t, 13 + 2 * i, 12 + 2 * i, 8 + 32 * i as i32, true);
    }
    for i in 0..8 {
        fhd(t, i, 8 + i, false);
    }
    for i in 0..8 {
        fbf(t, 2 * i, 2 * i + 1, 62 - 8 * i as i32, true);
    }
    fadst_in_unpermute(t);
}

fn fidentity(t: &mut [i64], n: u32) {
    for v in t.iter_mut() {
        *v = match n {
            2 => round2_i64(*v * 5793, 12),
            3 => *v << 1,
            4 => round2_i64(*v * 11586, 12),
            _ => *v << 2,
        };
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Dct,
    Adst,
    Identity,
}

fn ftransform_1d(t: &mut [i64], kind: Kind, n: u32) {
    match (kind, n) {
        (Kind::Dct, 2) => fdct::<4>(t),
        (Kind::Dct, 3) => fdct::<8>(t),
        (Kind::Dct, 4) => fdct::<16>(t),
        (Kind::Dct, 5) => fdct::<32>(t),
        (Kind::Dct, _) => fdct::<64>(t),
        (Kind::Adst, 2) => fadst4(t),
        (Kind::Adst, 3) => fadst8(t),
        (Kind::Adst, _) => fadst16(t),
        (Kind::Identity, _) => fidentity(t, n),
    }
}

/// Fast zero-allocation integer forward 2D transform runner.
pub(crate) struct Forward {
    /// Intermediate `h × tw` buffer reused across blocks (heap-backed once per tile).
    tmp: Vec<i64>,
}

impl Forward {
    pub(crate) fn new(_bit_depth: u32) -> Self {
        Self {
            tmp: vec![0i64; 64 * 32],
        }
    }

    /// Computes forward 2D transform coefficients in Q4 fixed-point (`value * 16`) into `out_q4`.
    pub(crate) fn transform_q4(
        &mut self,
        tx: usize,
        tx_type: u8,
        residual: &[i32],
        out_q4: &mut [i32],
    ) {
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let (tw, th) = (w.min(32), h.min(32));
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
        let mut line = [0i64; 64];
        // Scale input up by 64 (`<< 6`) before 1D row pass to keep fixed-point butterfly accuracy.
        for y in 0..h {
            let src = &residual[y * w..][..w];
            for (d, &s) in line[..w].iter_mut().zip(src) {
                *d = i64::from(s) << 6;
            }
            ftransform_1d(&mut line[..w], row_kind, log2w);
            self.tmp[y * tw..][..tw].copy_from_slice(&line[..tw]);
        }

        let rs = u32::from(TRANSFORM_ROW_SHIFT[tx]);
        let shift = log2w + log2h - 4 - rs;
        let rect = log2w.abs_diff(log2h) == 1;
        for j in 0..tw {
            for y in 0..h {
                line[y] = self.tmp[y * tw + j];
            }
            ftransform_1d(&mut line[..h], col_kind, log2h);
            for i in 0..th {
                let v = if rect {
                    round2_i64(line[i] * 5793, shift + 12)
                } else {
                    round2_i64(line[i], shift)
                };
                out_q4[i * tw + j] = v as i32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_av1_dec::transform::inverse_2d_into;

    /// Transforming, then inverting with the decoder, gives back the residual closely.
    #[test]
    fn forward_then_inverse_round_trips() {
        let mut fwd = Forward::new(8);
        let mut coeffs_q4 = [0i32; 32 * 32];
        let mut dequant = [0i32; 32 * 32];
        let mut back = [0i32; 64 * 64];
        for tx in 0..TX_SIZES {
            for tx_type in [0u8, 1, 2, 3, 9, 10, 11] {
                let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
                let (w, h) = (1usize << log2w, 1usize << log2h);
                // ADSTs go up to 16 samples, identity/1D-DCT up to 32 on the non-DCT axis.
                let valid = match tx_type {
                    0 => true,
                    9 => w <= 32 && h <= 32,
                    10 => w <= 32,
                    11 => h <= 32,
                    _ => w <= 16 && h <= 16,
                };
                if !valid {
                    continue;
                }
                let (tw, th) = (w.min(32), h.min(32));
                // Smooth content, which 64-point transforms keep in their first 32 rows.
                let residual: Vec<i32> = (0..w * h)
                    .map(|i| {
                        let (x, y) = ((i % w) as f64, (i / w) as f64);
                        (40.0 * ((x / w as f64) * 3.0).sin() + 30.0 * (y / h as f64 * 2.0).cos())
                            as i32
                    })
                    .collect();
                fwd.transform_q4(tx, tx_type, &residual, &mut coeffs_q4[..tw * th]);
                for i in 0..tw * th {
                    dequant[i] = round2_i64(i64::from(coeffs_q4[i]), 4) as i32;
                }
                inverse_2d_into(
                    &dequant[..tw * th],
                    th,
                    log2w,
                    log2h,
                    tx_type,
                    false,
                    u32::from(TRANSFORM_ROW_SHIFT[tx]),
                    8,
                    &mut back[..w * h],
                );
                let errors: Vec<i32> = residual
                    .iter()
                    .zip(&back[..w * h])
                    .map(|(a, b)| (a - b).abs())
                    .collect();
                let max_err = *errors.iter().max().unwrap();
                let mean = errors.iter().sum::<i32>() as f64 / errors.len() as f64;
                assert!(
                    max_err <= 2 && mean < 1.0,
                    "tx {tx} type {tx_type}: max {max_err}, mean {mean}"
                );
            }
        }
    }
}
