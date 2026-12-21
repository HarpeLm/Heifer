//! Inverse transforms of VP8 (RFC 6386 §14.3 and §14.4).

// Only the coefficients of a corrupt stream are large enough to overflow: any value will do then,
// and libwebp has a different one for each instruction set.
const fn mul_cos(x: i32) -> i32 {
    x + (x.wrapping_mul(20091) >> 16)
}

const fn mul_sin(x: i32) -> i32 {
    x.wrapping_mul(35468) >> 16
}

const fn butterfly(i0: i32, i1: i32, i2: i32, i3: i32) -> [i32; 4] {
    let a = i0 + i2;
    let b = i0 - i2;
    let c = mul_sin(i1) - mul_cos(i3);
    let d = mul_cos(i1) + mul_sin(i3);
    [a + d, b + c, b - c, a - d]
}

/// Inverse DCT of `coeffs` (raster order), added to the 4×4 block of `buf` at `pos`.
#[inline]
pub fn idct_add(coeffs: &[i16; 16], buf: &mut [u8], pos: usize, stride: usize) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let at = |row: usize| i32::from(coeffs[row * 4 + i]);
        let column = butterfly(at(0), at(1), at(2), at(3));
        for (row, v) in column.into_iter().enumerate() {
            tmp[row * 4 + i] = v;
        }
    }
    for (y, row) in tmp.chunks_exact(4).enumerate() {
        let residual = butterfly(row[0] + 4, row[1], row[2], row[3]);
        let start = pos + y * stride;
        for (px, r) in buf[start..start + 4].iter_mut().zip(residual) {
            *px = (i32::from(*px) + (r >> 3)).clamp(0, 255) as u8;
        }
    }
}

/// Like [`idct_add`] for a block whose only non-zero coefficient is `dc`.
#[inline]
pub fn idct_dc_add(dc: i16, buf: &mut [u8], pos: usize, stride: usize) {
    let r = (i32::from(dc) + 4) >> 3;
    for y in 0..4 {
        let start = pos + y * stride;
        for px in &mut buf[start..start + 4] {
            *px = (i32::from(*px) + r).clamp(0, 255) as u8;
        }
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
