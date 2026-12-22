//! Residuals of the modes that predict a whole macroblock, laid out for the transform of all its
//! 4×4 blocks at once.

use heifer_webp_dec::vp8::tables::BlockMode;

use super::convert::same_shown;
use super::quant::Lanes;

/// The pixels around the blocks of a macroblock plane, or of both chroma planes: 16 luma blocks,
/// or 4 + 4 chroma blocks, in raster order.
pub struct Neighbours<const N: usize> {
    /// Pixel above column `x` of the blocks: that of the macroblock, not of the block.
    above: [[i16; N]; 4],
    /// Pixel left of row `y` of the blocks.
    left: [[i16; N]; 4],
    corner: [i16; N],
    dc: [i16; N],
}

impl<const N: usize> Neighbours<N> {
    /// `planes`: the pixels, with the neighbours of the macroblock around position `pos`, as the
    /// decoder's predictions take them.
    pub fn new(
        planes: &[&[u8]],
        pos: usize,
        stride: usize,
        has_above: bool,
        has_left: bool,
    ) -> Self {
        let mut out = Self {
            above: [[0; N]; 4],
            left: [[0; N]; 4],
            corner: [0; N],
            dc: [0; N],
        };
        // Blocks in a row of the macroblock.
        let side = if N == 16 { 4 } else { 2 };
        for (lanes, buf) in (0..N).step_by(side * side).zip(planes) {
            let above = |x: usize| i16::from(buf[pos - stride + x]);
            let left = |y: usize| i16::from(buf[pos + y * stride - 1]);
            let mut sum = 0;
            let mut count = 0;
            if has_above {
                sum += (0..4 * side).map(above).sum::<i16>();
                count += 4 * side as i16;
            }
            if has_left {
                sum += (0..4 * side).map(left).sum::<i16>();
                count += 4 * side as i16;
            }
            let dc = (sum + count / 2).checked_div(count).unwrap_or(128);
            for i in 0..side * side {
                let (bx, by) = (i % side, i / side);
                for j in 0..4 {
                    out.above[j][lanes + i] = above(bx * 4 + j);
                    out.left[j][lanes + i] = left(by * 4 + j);
                }
                out.corner[lanes + i] = i16::from(buf[pos - stride - 1]);
                out.dc[lanes + i] = dc;
            }
        }
        out
    }

    /// `source` minus the prediction of `mode`, as little as needed for luma that looks the same,
    /// transposed as [`fdct`](super::quant::fdct) wants
    /// it, like `source`.
    #[inline(always)]
    pub fn residual(&self, source: &Lanes<N>, mode: BlockMode) -> Lanes<N> {
        let mut out: Lanes<N> = std::array::from_fn(|k| match mode {
            BlockMode::Dc => self.dc,
            BlockMode::V | BlockMode::Tm => self.above[k / 4],
            BlockMode::H => self.left[k % 4],
        });
        if mode == BlockMode::Tm {
            let left: Lanes<N> = std::array::from_fn(|k| self.left[k % 4]);
            let corner = [self.corner; 16];
            for ((v, l), c) in out
                .as_flattened_mut()
                .iter_mut()
                .zip(left.as_flattened())
                .zip(corner.as_flattened())
            {
                *v = (*v + l - c).clamp(0, 255);
            }
        }
        for (v, s) in out.as_flattened_mut().iter_mut().zip(source.as_flattened()) {
            let (low, high) = if N == 16 { same_shown(*s) } else { (*s, *s) };
            *v = (low - *v).max(0) + (high - *v).min(0);
        }
        out
    }
}

/// The pixels of the blocks of `planes`, `4 * side` wide and high, transposed.
#[inline(always)]
pub fn to_lanes<const N: usize>(planes: &[&[u8]]) -> Lanes<N> {
    let side = if N == 16 { 4 } else { 2 };
    let mut out = [[0i16; N]; 16];
    for (lanes, plane) in (0..N).step_by(side * side).zip(planes) {
        for (y, row) in plane.chunks_exact(4 * side).enumerate() {
            for (bx, px) in row.chunks_exact(4).enumerate() {
                for (x, &v) in px.iter().enumerate() {
                    out[4 * x + y % 4][lanes + y / 4 * side + bx] = i16::from(v);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_webp_dec::vp8::predict::{chroma8, luma16};

    #[test]
    fn residuals_match_the_decoder() {
        const STRIDE: usize = 32;
        const POS: usize = STRIDE + 8;
        let mut seed = 5u32;
        let mut noise = |buf: &mut [u8]| {
            for v in buf {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *v = (seed >> 24) as u8;
            }
        };
        let mut buf = [[0u8; STRIDE * 17]; 2];
        let mut source = [[0u8; 256]; 2];
        buf.iter_mut().for_each(|b| noise(b));
        source.iter_mut().for_each(|s| noise(s));
        for (above, left) in [(false, false), (true, false), (false, true), (true, true)] {
            for mode in BlockMode::ALL {
                let luma = Neighbours::<16>::new(&[&buf[0]], POS, STRIDE, above, left)
                    .residual(&to_lanes(&[&source[0]]), mode);
                let mut predicted = buf[0];
                luma16(&mut predicted, POS, STRIDE, mode, above, left);
                for (i, &src) in source[0].iter().enumerate() {
                    let (x, y) = (i % 16, i / 16);
                    let shown = i16::from(predicted[POS + y * STRIDE + x]);
                    let (low, high) = same_shown(i16::from(src));
                    let want = shown.clamp(low, high) - shown;
                    let got = luma[x % 4 * 4 + y % 4][y / 4 * 4 + x / 4];
                    assert_eq!(got, want, "luma {mode:?} at {x},{y}");
                }

                let chroma = Neighbours::<8>::new(&[&buf[0], &buf[1]], POS, STRIDE, above, left)
                    .residual(&to_lanes(&[&source[0][..64], &source[1][..64]]), mode);
                for c in 0..2 {
                    let mut predicted = buf[c];
                    chroma8(&mut predicted, POS, STRIDE, mode, above, left);
                    for (i, &src) in source[c][..64].iter().enumerate() {
                        let (x, y) = (i % 8, i / 8);
                        let want = i16::from(src) - i16::from(predicted[POS + y * STRIDE + x]);
                        let got = chroma[x % 4 * 4 + y % 4][c * 4 + y / 4 * 2 + x / 4];
                        assert_eq!(got, want, "chroma {mode:?} at {x},{y}");
                    }
                }
            }
        }
    }
}
