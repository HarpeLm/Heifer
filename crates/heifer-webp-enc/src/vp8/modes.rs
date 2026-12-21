//! Costs and coding of the intra modes (RFC 6386 §8 and §11), and all 4×4 predictions at once.

use std::sync::LazyLock;

use heifer_webp_dec::vp8::tables::{
    BlockMode, CHROMA_MODE_PROBS, LUMA_MODE_PROBS, SUB_MODE_PROBS, SubMode,
};

use super::bool_enc::BoolEncoder;
use super::tokens::bit_cost;

/// Calls `f` with each bit of a 16×16 luma mode (`None`: 4×4 modes) and its probability.
fn walk_luma(mode: Option<BlockMode>, mut f: impl FnMut(bool, u8)) {
    let p = LUMA_MODE_PROBS;
    f(mode.is_some(), p[0]);
    let Some(mode) = mode else { return };
    let second = matches!(mode, BlockMode::H | BlockMode::Tm);
    f(second, p[1]);
    if second {
        f(mode == BlockMode::Tm, p[3]);
    } else {
        f(mode == BlockMode::V, p[2]);
    }
}

fn walk_chroma(mode: BlockMode, mut f: impl FnMut(bool, u8)) {
    let p = CHROMA_MODE_PROBS;
    f(mode != BlockMode::Dc, p[0]);
    if mode != BlockMode::Dc {
        f(mode != BlockMode::V, p[1]);
        if mode != BlockMode::V {
            f(mode != BlockMode::H, p[2]);
        }
    }
}

fn walk_sub(mode: SubMode, p: &[u8; 9], mut f: impl FnMut(bool, u8)) {
    use SubMode::{Dc, Hd, He, Hu, Ld, Tm, Ve, Vl, Vr};
    f(mode != Dc, p[0]);
    if mode == Dc {
        return;
    }
    f(mode != Tm, p[1]);
    if mode == Tm {
        return;
    }
    f(mode != Ve, p[2]);
    if mode == Ve {
        return;
    }
    let left_leaning = matches!(mode, Ld | Vl | Hd | Hu);
    f(left_leaning, p[3]);
    if left_leaning {
        f(mode != Ld, p[6]);
        if mode != Ld {
            f(mode != Vl, p[7]);
            if mode != Vl {
                f(mode == Hu, p[8]);
            }
        }
    } else {
        f(mode != He, p[4]);
        if mode != He {
            f(mode == Vr, p[5]);
        }
    }
}

pub fn write_luma(w: &mut BoolEncoder, mode: Option<BlockMode>) {
    walk_luma(mode, |bit, p| w.put(bit, p));
}

pub fn write_chroma(w: &mut BoolEncoder, mode: BlockMode) {
    walk_chroma(mode, |bit, p| w.put(bit, p));
}

/// `above` and `left` index [`SubMode::ALL`].
pub fn write_sub(w: &mut BoolEncoder, mode: SubMode, above: usize, left: usize) {
    walk_sub(mode, &SUB_MODE_PROBS[above][left], |bit, p| w.put(bit, p));
}

/// Bits of each mode.
pub struct ModeCosts {
    /// 16×16 luma modes.
    pub luma: [f32; 4],
    /// Choosing 4×4 modes instead.
    pub split: f32,
    pub chroma: [f32; 4],
    /// 4×4 modes, by the modes above and left, then the mode (and unused ones up to 16).
    pub sub: [[[f32; 16]; 10]; 10],
}

pub static MODE_COSTS: LazyLock<ModeCosts> = LazyLock::new(|| {
    fn bits(walk: impl FnOnce(&mut dyn FnMut(bool, u8))) -> f32 {
        let mut sum = 0;
        walk(&mut |bit, p| sum += bit_cost(bit, p));
        sum as f32 / 256.0
    }
    ModeCosts {
        luma: BlockMode::ALL.map(|m| bits(|f| walk_luma(Some(m), f))),
        split: bits(|f| walk_luma(None, f)),
        chroma: BlockMode::ALL.map(|m| bits(|f| walk_chroma(m, f))),
        sub: std::array::from_fn(|above| {
            std::array::from_fn(|left| {
                std::array::from_fn(|m| match SubMode::ALL.get(m) {
                    Some(&m) => bits(|f| walk_sub(m, &SUB_MODE_PROBS[above][left], f)),
                    None => f32::INFINITY,
                })
            })
        }),
    }
});

/// The predictions of every 4×4 mode for the block of `buf` at `pos`, as `[pixel][mode]`: the
/// same pixels as the decoder's `luma4`, whose rules on the neighbours apply. The six modes too
/// many are black.
#[inline(always)]
pub fn sub_candidates(buf: &[u8], pos: usize, stride: usize) -> [[u8; 16]; 16] {
    // The edge of §12.3 as the decoder numbers it: up the left side, the corner (4), then right.
    // One more pixel at each end repeats the last one.
    let mut e = [0u8; 15];
    for (y, v) in e[1..5].iter_mut().rev().enumerate() {
        *v = buf[pos + y * stride - 1];
    }
    e[0] = e[1];
    e[5..14].copy_from_slice(&buf[pos - stride - 1..pos - stride + 8]);
    e[14] = e[13];
    let e = e.map(u16::from);

    // Pixel `i` of the edge smoothed with its neighbours, and averaged with the next one.
    let s: [u8; 13] = std::array::from_fn(|i| ((e[i] + 2 * e[i + 1] + e[i + 2] + 2) >> 2) as u8);
    let a: [u8; 12] = std::array::from_fn(|i| ((e[i + 1] + e[i + 2] + 1) >> 1) as u8);
    let last = e[1] as u8;
    let sum: u16 = e[1..5].iter().sum::<u16>() + e[6..10].iter().sum::<u16>();
    let dc = [((sum + 4) >> 3) as u8; 4];

    // Rows of four pixels, most of them slices of the edge.
    let smooth = |i: usize| [s[i], s[i + 1], s[i + 2], s[i + 3]];
    let average = |i: usize| [a[i], a[i + 1], a[i + 2], a[i + 3]];
    let tm = |y: usize| {
        let delta = e[4 - y] as i16 - e[5] as i16;
        std::array::from_fn(|x| (e[6 + x] as i16 + delta).clamp(0, 255) as u8)
    };
    let mut rows = [[[0u8; 4]; 4]; 16];
    rows[SubMode::Dc as usize] = [dc; 4];
    rows[SubMode::Tm as usize] = [tm(0), tm(1), tm(2), tm(3)];
    rows[SubMode::Ve as usize] = [smooth(5); 4];
    rows[SubMode::He as usize] = [[s[3]; 4], [s[2]; 4], [s[1]; 4], [s[0]; 4]];
    rows[SubMode::Ld as usize] = [smooth(6), smooth(7), smooth(8), smooth(9)];
    rows[SubMode::Rd as usize] = [smooth(4), smooth(3), smooth(2), smooth(1)];
    rows[SubMode::Vr as usize] = [
        average(4),
        smooth(4),
        [s[3], a[4], a[5], a[6]],
        [s[2], s[4], s[5], s[6]],
    ];
    rows[SubMode::Vl as usize] = [
        average(5),
        smooth(6),
        [a[6], a[7], a[8], s[10]],
        [s[7], s[8], s[9], s[11]],
    ];
    rows[SubMode::Hd as usize] = [
        [a[3], s[4], s[5], s[6]],
        [a[2], s[3], a[3], s[4]],
        [a[1], s[2], a[2], s[3]],
        [a[0], s[1], a[1], s[2]],
    ];
    rows[SubMode::Hu as usize] = [
        [a[2], s[2], a[1], s[1]],
        [a[1], s[1], a[0], s[0]],
        [a[0], s[0], last, last],
        [last; 4],
    ];
    transpose(&rows.map(|r| {
        let mut out = [0u8; 16];
        out.copy_from_slice(r.as_flattened());
        out
    }))
}

/// Four rounds of interleaving, which compile to vector instructions.
#[inline(always)]
fn transpose(m: &[[u8; 16]; 16]) -> [[u8; 16]; 16] {
    #[inline(always)]
    fn round(m: &[[u8; 16]; 16]) -> [[u8; 16]; 16] {
        let mut out = [[0u8; 16]; 16];
        for i in 0..8 {
            let (a, b) = (&m[i], &m[i + 8]);
            for j in 0..8 {
                out[2 * i][2 * j] = a[j];
                out[2 * i][2 * j + 1] = b[j];
            }
            for j in 0..8 {
                out[2 * i + 1][2 * j] = a[8 + j];
                out[2 * i + 1][2 * j + 1] = b[8 + j];
            }
        }
        out
    }
    round(&round(&round(&round(m))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_webp_dec::vp8::predict::luma4;

    #[test]
    fn candidates_match_the_decoder() {
        let mut seed = 3u32;
        for _ in 0..100 {
            let mut buf = [0u8; 16 * 5];
            for v in &mut buf {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *v = (seed >> 24) as u8;
            }
            let all = sub_candidates(&buf, 17, 16);
            for mode in SubMode::ALL {
                let mut predicted = buf;
                luma4(&mut predicted, 17, 16, mode);
                for k in 0..16 {
                    let want = predicted[17 + k / 4 * 16 + k % 4];
                    assert_eq!(all[k][mode as usize], want, "{mode:?} pixel {k}");
                }
            }
        }
    }
}
