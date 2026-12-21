//! Intra prediction of VP8 (RFC 6386 §12).
//!
//! Each function predicts the block of `buf` at `pos` from the pixels around it in the same buffer:
//! the row above, the column to the left and the corner between them. The caller fills them in,
//! outside the picture included: 127 above the first row (corner included), and 129 left of the
//! first column (corner included, below the first row).

use super::tables::{BlockMode, SubMode};

/// Predicts a 16×16 luma block. The DC mode averages only the neighbours inside the picture.
#[inline]
pub fn luma16(
    buf: &mut [u8],
    pos: usize,
    stride: usize,
    mode: BlockMode,
    has_above: bool,
    has_left: bool,
) {
    block::<16>(buf, pos, stride, mode, has_above, has_left);
}

/// Predicts an 8×8 chroma block. The DC mode averages only the neighbours inside the picture.
#[inline]
pub fn chroma8(
    buf: &mut [u8],
    pos: usize,
    stride: usize,
    mode: BlockMode,
    has_above: bool,
    has_left: bool,
) {
    block::<8>(buf, pos, stride, mode, has_above, has_left);
}

#[inline(always)]
fn block<const N: usize>(
    buf: &mut [u8],
    pos: usize,
    stride: usize,
    mode: BlockMode,
    has_above: bool,
    has_left: bool,
) {
    let mut above = [0u8; N];
    above.copy_from_slice(&buf[pos - stride..pos - stride + N]);
    match mode {
        BlockMode::Dc => {
            let mut sum = 0u32;
            if has_above {
                sum += above.iter().map(|&v| u32::from(v)).sum::<u32>();
            }
            if has_left {
                sum += (0..N)
                    .map(|y| u32::from(buf[pos + y * stride - 1]))
                    .sum::<u32>();
            }
            let count = N as u32 * (u32::from(has_above) + u32::from(has_left));
            let dc = (sum + count / 2).checked_div(count).unwrap_or(128) as u8;
            for y in 0..N {
                buf[pos + y * stride..][..N].fill(dc);
            }
        }
        BlockMode::V => {
            for y in 0..N {
                buf[pos + y * stride..][..N].copy_from_slice(&above);
            }
        }
        BlockMode::H => {
            for y in 0..N {
                let left = buf[pos + y * stride - 1];
                buf[pos + y * stride..][..N].fill(left);
            }
        }
        BlockMode::Tm => {
            let corner = i16::from(buf[pos - stride - 1]);
            for y in 0..N {
                let delta = i16::from(buf[pos + y * stride - 1]) - corner;
                for (px, &a) in buf[pos + y * stride..][..N].iter_mut().zip(&above) {
                    *px = (i16::from(a) + delta).clamp(0, 255) as u8;
                }
            }
        }
    }
}

/// Predicts a 4×4 luma block from 4 pixels to the left, the corner, and 8 pixels above.
#[inline]
pub fn luma4(buf: &mut [u8], pos: usize, stride: usize, mode: SubMode) {
    // The edge of §12.3, from the bottom left pixel up to the corner (4), then right to `e[12]`.
    let mut e = [0u8; 13];
    for (y, v) in e[..4].iter_mut().rev().enumerate() {
        *v = buf[pos + y * stride - 1];
    }
    e[4..].copy_from_slice(&buf[pos - stride - 1..pos - stride + 8]);
    let avg2 = |i: usize| ((u16::from(e[i]) + u16::from(e[i + 1]) + 1) >> 1) as u8;
    let mix =
        |a: u8, b: u8, c: u8| ((u16::from(a) + 2 * u16::from(b) + u16::from(c) + 2) >> 2) as u8;
    // Smoothed pixel `i` of the edge.
    let avg3 = |i: usize| mix(e[i - 1], e[i], e[i + 1]);
    let block: [[u8; 4]; 4] = match mode {
        SubMode::Dc => {
            let sum: u16 = e[..4].iter().chain(&e[5..9]).map(|&v| u16::from(v)).sum();
            [[((sum + 4) >> 3) as u8; 4]; 4]
        }
        SubMode::Tm => std::array::from_fn(|y| {
            let delta = i16::from(e[3 - y]) - i16::from(e[4]);
            std::array::from_fn(|x| (i16::from(e[5 + x]) + delta).clamp(0, 255) as u8)
        }),
        SubMode::Ve => [std::array::from_fn(|x| avg3(5 + x)); 4],
        SubMode::He => [
            [avg3(3); 4],
            [avg3(2); 4],
            [avg3(1); 4],
            [mix(e[1], e[0], e[0]); 4],
        ],
        SubMode::Ld => std::array::from_fn(|y| {
            std::array::from_fn(|x| {
                if x + y == 6 {
                    mix(e[11], e[12], e[12])
                } else {
                    avg3(6 + x + y)
                }
            })
        }),
        SubMode::Rd => std::array::from_fn(|y| std::array::from_fn(|x| avg3(4 + x - y))),
        SubMode::Vr => {
            let even = [avg2(4), avg2(5), avg2(6), avg2(7)];
            let odd = [avg3(4), avg3(5), avg3(6), avg3(7)];
            [
                even,
                odd,
                [avg3(3), even[0], even[1], even[2]],
                [avg3(2), odd[0], odd[1], odd[2]],
            ]
        }
        SubMode::Vl => [
            [avg2(5), avg2(6), avg2(7), avg2(8)],
            [avg3(6), avg3(7), avg3(8), avg3(9)],
            [avg2(6), avg2(7), avg2(8), avg3(10)],
            [avg3(7), avg3(8), avg3(9), avg3(11)],
        ],
        SubMode::Hd => [
            [avg2(3), avg3(4), avg3(5), avg3(6)],
            [avg2(2), avg3(3), avg2(3), avg3(4)],
            [avg2(1), avg3(2), avg2(2), avg3(3)],
            [avg2(0), avg3(1), avg2(1), avg3(2)],
        ],
        SubMode::Hu => {
            let last = mix(e[1], e[0], e[0]);
            [
                [avg2(2), avg3(2), avg2(1), avg3(1)],
                [avg2(1), avg3(1), avg2(0), last],
                [avg2(0), last, e[0], e[0]],
                [e[0]; 4],
            ]
        }
    };
    for (y, row) in block.iter().enumerate() {
        buf[pos + y * stride..][..4].copy_from_slice(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_of_a_flat_edge_is_flat() {
        const STRIDE: usize = 32;
        for mode in SubMode::ALL {
            let mut buf = [77u8; STRIDE * 5];
            luma4(&mut buf, STRIDE + 1, STRIDE, mode);
            assert!(buf.iter().all(|&v| v == 77), "{mode:?}");
        }
        for mode in BlockMode::ALL {
            let mut buf = [77u8; STRIDE * 17];
            luma16(&mut buf, STRIDE + 1, STRIDE, mode, true, true);
            chroma8(&mut buf, STRIDE + 1, STRIDE, mode, true, true);
            assert!(buf.iter().all(|&v| v == 77), "{mode:?}");
        }
    }

    #[test]
    fn dc_uses_only_the_neighbours_inside_the_picture() {
        const STRIDE: usize = 32;
        for (above, left, dc) in [
            (false, false, 128),
            (true, false, 10),
            (false, true, 30),
            (true, true, 20),
        ] {
            let mut buf = [0u8; STRIDE * 17];
            buf[..STRIDE].fill(10);
            for y in 1..17 {
                buf[y * STRIDE] = 30;
            }
            luma16(&mut buf, STRIDE + 1, STRIDE, BlockMode::Dc, above, left);
            assert_eq!(buf[STRIDE + 1], dc);
        }
    }

    #[test]
    fn diagonal_modes_follow_a_ramp() {
        // Edge values 0, 10, 20… from the bottom left to the top right: averages of three
        // neighbours give the middle one, so each prediction is read off the formulas of §12.3.
        const STRIDE: usize = 16;
        let mut buf = [0u8; STRIDE * 5];
        for y in 0..4 {
            buf[(y + 1) * STRIDE] = (3 - y as u8) * 10;
        }
        for (x, px) in buf[..9].iter_mut().enumerate() {
            *px = 40 + x as u8 * 10;
        }
        let mut predict = |mode| {
            luma4(&mut buf, STRIDE + 1, STRIDE, mode);
            [0, 1, 2, 3].map(|y| [0, 1, 2, 3].map(|x| buf[(y + 1) * STRIDE + 1 + x]))
        };
        assert_eq!(predict(SubMode::Rd)[3], [10, 20, 30, 40]);
        assert_eq!(predict(SubMode::Ld)[0], [60, 70, 80, 90]);
        assert_eq!(predict(SubMode::Vr)[2], [30, 45, 55, 65]);
        assert_eq!(predict(SubMode::Hd)[3], [5, 10, 15, 20]);
        assert_eq!(predict(SubMode::Vl)[2], [65, 75, 85, 100]);
        assert_eq!(predict(SubMode::Hu)[0], [25, 20, 15, 10]);
    }
}
