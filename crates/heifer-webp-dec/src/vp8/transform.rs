//! Inverse transforms of VP8 (RFC 6386 §14.3 and §14.4).

/// `x * sqrt(2) * cos(pi / 8)`. Like the SIMD code of libwebp, the inverse DCT works on 16 bits:
/// enough for the coefficients of a real encoder, and those of a corrupt stream wrap around.
#[inline(always)]
const fn mul_cos(x: i16) -> i16 {
    x.wrapping_add(((x as i32 * 20091) >> 16) as i16)
}

/// `x * sqrt(2) * sin(pi / 8)`.
#[inline(always)]
const fn mul_sin(x: i16) -> i16 {
    ((x as i32 * 35468) >> 16) as i16
}

/// One-dimensional transform of 4 columns, or of 4 transposed rows.
#[inline(always)]
fn butterfly(rows: &[[i16; 4]; 4]) -> [[i16; 4]; 4] {
    let mut out = [[0; 4]; 4];
    for i in 0..4 {
        let (i0, i1, i2, i3) = (rows[0][i], rows[1][i], rows[2][i], rows[3][i]);
        let a = i0.wrapping_add(i2);
        let b = i0.wrapping_sub(i2);
        let c = mul_sin(i1).wrapping_sub(mul_cos(i3));
        let d = mul_cos(i1).wrapping_add(mul_sin(i3));
        out[0][i] = a.wrapping_add(d);
        out[1][i] = b.wrapping_add(c);
        out[2][i] = b.wrapping_sub(c);
        out[3][i] = a.wrapping_sub(d);
    }
    out
}

#[inline(always)]
fn transpose(m: &[[i16; 4]; 4]) -> [[i16; 4]; 4] {
    std::array::from_fn(|y| std::array::from_fn(|x| m[x][y]))
}

/// Adds the residual of a row, with 3 fractional bits, to 4 pixels.
#[inline(always)]
fn add_row(px: &mut [u8], residual: [i16; 4]) {
    for (px, r) in px[..4].iter_mut().zip(residual) {
        *px = (i16::from(*px) + (r >> 3)).clamp(0, 255) as u8;
    }
}

/// Inverse DCT of `coeffs` (raster order), added to the 4×4 block of `buf` at `pos`.
#[inline]
pub fn idct_add(coeffs: &[i16; 16], buf: &mut [u8], pos: usize, stride: usize) {
    let rows = std::array::from_fn(|y| std::array::from_fn(|x| coeffs[y * 4 + x]));
    let mut columns = transpose(&butterfly(&rows));
    // Rounds the final shift.
    columns[0] = columns[0].map(|v| v.wrapping_add(4));
    let residual = transpose(&butterfly(&columns));
    for (y, row) in residual.into_iter().enumerate() {
        add_row(&mut buf[pos + y * stride..], row);
    }
}

/// Like [`idct_add`] for a block whose only non-zero coefficient is `dc`.
#[inline]
pub fn idct_dc_add(dc: i16, buf: &mut [u8], pos: usize, stride: usize) {
    for y in 0..4 {
        add_row(&mut buf[pos + y * stride..], [dc.wrapping_add(4); 4]);
    }
}

/// Inverse Walsh-Hadamard transform: the DC coefficients of the 16 luma blocks, in raster order.
#[inline]
pub fn iwht(coeffs: &[i16; 16]) -> [i16; 16] {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let at = |row: usize| i32::from(coeffs[row * 4 + i]);
        let (a, b) = (at(0) + at(3), at(1) + at(2));
        let (c, d) = (at(1) - at(2), at(0) - at(3));
        tmp[i] = a + b;
        tmp[4 + i] = c + d;
        tmp[8 + i] = a - b;
        tmp[12 + i] = d - c;
    }
    let mut out = [0i16; 16];
    for (row, out) in tmp.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let (a, b) = (row[0] + row[3] + 3, row[1] + row[2]);
        let (c, d) = (row[1] - row[2], row[0] - row[3] + 3);
        out[0] = ((a + b) >> 3) as i16;
        out[1] = ((c + d) >> 3) as i16;
        out[2] = ((a - b) >> 3) as i16;
        out[3] = ((d - c) >> 3) as i16;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_shortcut_matches_the_full_transform() {
        for dc in [-2000i16, -37, -4, 0, 3, 4, 5, 900] {
            let mut coeffs = [0i16; 16];
            coeffs[0] = dc;
            let (mut full, mut short) = ([100u8; 16], [100u8; 16]);
            idct_add(&coeffs, &mut full, 0, 4);
            idct_dc_add(dc, &mut short, 0, 4);
            assert_eq!(full, short, "dc {dc}");
        }
    }

    #[test]
    fn extreme_coefficients_do_not_overflow() {
        for v in [i16::MIN, i16::MAX] {
            idct_add(&[v; 16], &mut [0; 16], 0, 4);
            idct_dc_add(v, &mut [0; 16], 0, 4);
            iwht(&[v; 16]);
        }
    }

    #[test]
    fn walsh_of_a_dc_is_flat() {
        let mut coeffs = [0i16; 16];
        coeffs[0] = 80;
        assert_eq!(iwht(&coeffs), [10i16; 16]);
    }
}
