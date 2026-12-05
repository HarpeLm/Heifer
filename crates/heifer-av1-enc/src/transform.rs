//! Forward transforms and quantization.
//!
//! The forward transform need not be exact: the encoder reconstructs each block with the
//! decoder's own inverse transform, so any error only costs quality. Each 1D basis is measured
//! from the decoder's inverse transform itself (one coefficient at a time), so that every
//! transform type and size gets the coefficients that the inverse maps back closest to the
//! residual.

use heifer_av1_dec::spec_tables::{TRANSFORM_ROW_SHIFT, TX_HEIGHT_LOG2, TX_WIDTH_LOG2};
use heifer_av1_dec::transform::inverse_2d_into;

/// Number of transform sizes (`TX_SIZES_ALL`).
pub(crate) const TX_SIZES: usize = 19;

/// The 2D bases of the transform types, per size, measured from the inverse transform.
pub(crate) struct Forward {
    /// Per transform size and type: the row basis (`tw` vectors of `w` samples) and the column
    /// basis (`th` vectors of `h` samples), each scaled so that projecting onto it gives the
    /// coefficient.
    bases: Vec<Option<Basis>>,
    bit_depth: u32,
}

struct Basis {
    rows: Vec<f64>,
    cols: Vec<f64>,
}

/// Coefficient size of the impulses that measure the inverse transform.
const IMPULSE: i32 = 1 << 14;

impl Forward {
    pub(crate) fn new(bit_depth: u32) -> Self {
        Self {
            bases: (0..TX_SIZES * 16).map(|_| None).collect(),
            bit_depth,
        }
    }

    fn basis(&mut self, tx: usize, tx_type: u8) -> &Basis {
        let bit_depth = self.bit_depth;
        self.bases[tx * 16 + usize::from(tx_type)]
            .get_or_insert_with(|| measure(tx, tx_type, bit_depth))
    }

    /// The coefficients (`min(w, 32)` by `min(h, 32)`, row by row) of a `w × h` residual.
    pub(crate) fn transform(&mut self, tx: usize, tx_type: u8, residual: &[i32], out: &mut [f64]) {
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let (tw, th) = (w.min(32), h.min(32));
        let basis = self.basis(tx, tx_type);
        // Rows first: tmp[y][j] = <residual row y, row basis j>.
        let mut tmp = vec![0f64; h * tw];
        for y in 0..h {
            let row = &residual[y * w..][..w];
            for j in 0..tw {
                let b = &basis.rows[j * w..][..w];
                tmp[y * tw + j] = row.iter().zip(b).map(|(&r, &b)| f64::from(r) * b).sum();
            }
        }
        for i in 0..th {
            let b = &basis.cols[i * h..][..h];
            for j in 0..tw {
                out[i * tw + j] = (0..h).map(|y| tmp[y * tw + j] * b[y]).sum();
            }
        }
    }
}

/// Measures the inverse transform's response to single coefficients of the first row and the
/// first column, which gives its separable bases.
fn measure(tx: usize, tx_type: u8, bit_depth: u32) -> Basis {
    let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let (tw, th) = (w.min(32), h.min(32));
    let shift = u32::from(TRANSFORM_ROW_SHIFT[tx]);
    let inverse = |row: usize, col: usize| -> Vec<f64> {
        let mut dequant = vec![0; tw * th];
        dequant[row * tw + col] = IMPULSE;
        let mut residual = vec![0; w * h];
        inverse_2d_into(
            &dequant,
            th,
            log2w,
            log2h,
            tx_type,
            false,
            shift,
            bit_depth,
            &mut residual,
        );
        residual.into_iter().map(f64::from).collect()
    };
    // The response to coefficient (i, j) is IMPULSE · col_i(y) · row_j(x), the split of the
    // scale between the two being free: col_0 is the column profile of the DC response, each
    // row_j the projection of the response to (0, j) onto it, and each col_i that of (i, 0)
    // onto row_0.
    let dc = inverse(0, 0);
    let c0: Vec<f64> = (0..h)
        .map(|y| (0..w).map(|x| dc[y * w + x]).sum())
        .collect();
    let mut rows_inv = vec![0f64; tw * w];
    let mut cols_inv = vec![0f64; th * h];
    let n: f64 = c0.iter().map(|v| v * v).sum();
    for j in 0..tw {
        let resp = inverse(0, j);
        for x in 0..w {
            let s: f64 = (0..h).map(|y| resp[y * w + x] * c0[y]).sum();
            rows_inv[j * w + x] = s / n / f64::from(IMPULSE);
        }
    }
    let r0 = rows_inv[..w].to_vec();
    let n: f64 = r0.iter().map(|v| v * v).sum();
    for i in 0..th {
        let resp = inverse(i, 0);
        for y in 0..h {
            let s: f64 = (0..w).map(|x| resp[y * w + x] * r0[x]).sum();
            cols_inv[i * h + y] = s / n / f64::from(IMPULSE);
        }
    }
    // The inverse maps coefficients a(i, j) to sum a(i, j) col_i ⊗ row_j; the bases are nearly
    // orthogonal, so the forward transform projects onto each vector divided by its squared
    // norm.
    let dual = |v: &mut [f64], len: usize| {
        for b in v.chunks_exact_mut(len) {
            let n: f64 = b.iter().map(|x| x * x).sum();
            if n > 0.0 {
                b.iter_mut().for_each(|x| *x /= n);
            }
        }
    };
    dual(&mut rows_inv, w);
    dual(&mut cols_inv, h);
    Basis {
        rows: rows_inv,
        cols: cols_inv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Transforming, then inverting with the decoder, gives back the residual closely.
    #[test]
    fn forward_then_inverse_round_trips() {
        let mut fwd = Forward::new(8);
        for tx in 0..TX_SIZES {
            for tx_type in [0u8, 1, 2, 3, 9] {
                let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
                let (w, h) = (1usize << log2w, 1usize << log2h);
                // ADSTs go up to 16 samples, identity up to 32.
                let max = match tx_type {
                    0 => 64,
                    9 => 32,
                    _ => 16,
                };
                if w > max || h > max {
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
                let mut coeffs = vec![0f64; tw * th];
                fwd.transform(tx, tx_type, &residual, &mut coeffs);
                let dequant: Vec<i32> = coeffs.iter().map(|c| c.round() as i32).collect();
                let mut back = vec![0; w * h];
                inverse_2d_into(
                    &dequant,
                    th,
                    log2w,
                    log2h,
                    tx_type,
                    false,
                    u32::from(TRANSFORM_ROW_SHIFT[tx]),
                    8,
                    &mut back,
                );
                let errors: Vec<i32> = residual
                    .iter()
                    .zip(&back)
                    .map(|(a, b)| (a - b).abs())
                    .collect();
                let max = *errors.iter().max().unwrap();
                let mean = errors.iter().sum::<i32>() as f64 / errors.len() as f64;
                // Only the rounding of the coefficients to integers is lost.
                assert!(
                    max <= 6 && mean < 1.5,
                    "tx {tx} type {tx_type}: max {max}, mean {mean}"
                );
            }
        }
    }
}
