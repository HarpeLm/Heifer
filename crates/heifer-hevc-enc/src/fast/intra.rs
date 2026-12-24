//! Intra prediction of the fast engine (H.265 §8.4.4.2), on 16-bit samples.
//!
//! Sums stay below 2^16 for samples of up to 10 bits, so that whole rows fit vector registers.

use super::CTB;

/// Reference samples of a block of up to 32×32: the corner at index 0, then `2 * n` samples to the
/// right (`top`) or down (`left`), and one more that interpolation reads but never weighs.
#[derive(Clone, Copy)]
pub(crate) struct Refs {
    pub(crate) top: [u16; 66],
    pub(crate) left: [u16; 66],
}

/// What was decoded around a block, in sides of the block: 0 to 2 along its left and its top
/// (§6.4.1).
#[derive(Clone, Copy)]
pub(crate) struct Around {
    left: usize,
    above: usize,
}

impl Around {
    /// For the block of `n`×`n` luma samples at `(x, y)` in a picture of this width.
    #[inline(always)]
    pub(crate) fn new(x: usize, y: usize, n: usize, width: usize) -> Self {
        // Blocks of the same tree block are decoded in Z order.
        let order = |x: usize, y: usize| {
            let spread = |v: usize| v & 4 | (v & 8) << 1 | (v & 16) << 2;
            spread(x) | spread(y) << 1
        };
        let (below, right) = (y + n, x + n);
        let has_below =
            below % CTB != 0 && (x % CTB == 0 || x > 0 && order(x - 1, below) < order(x, y));
        let has_right = right < width
            && (y % CTB == 0 || (right % CTB != 0 && order(right, y - 1) < order(x, y)));
        Self {
            left: if x == 0 {
                0
            } else {
                1 + usize::from(has_below)
            },
            above: if y == 0 {
                0
            } else {
                1 + usize::from(has_right)
            },
        }
    }
}

impl Refs {
    pub(crate) const EMPTY: Self = Self {
        top: [0; 66],
        left: [0; 66],
    };

    /// Reads the references of the block of `n`×`n` samples at index `at` of a plane.
    #[inline(always)]
    pub(crate) fn read(
        &mut self,
        samples: &[u16],
        stride: usize,
        at: usize,
        n: usize,
        around: Around,
        bit_depth: u8,
    ) {
        let (below, right) = (n * around.left, n * around.above);
        if below + right == 0 {
            let middle = 1 << (bit_depth - 1);
            (self.top, self.left) = ([middle; 66], [middle; 66]);
            return;
        }
        for (i, r) in self.left[1..=below].iter_mut().enumerate() {
            *r = samples[at + i * stride - 1];
        }
        if right > 0 {
            self.top[1..=right].copy_from_slice(&samples[at - stride..][..right]);
        }
        let corner = match (below > 0, right > 0) {
            (true, true) => samples[at - stride - 1],
            (true, false) => self.left[1],
            _ => self.top[1],
        };
        (self.top[0], self.left[0]) = (corner, corner);
        let ends = (self.top[right], self.left[below]);
        self.top[right + 1..2 * n + 2].fill(ends.0);
        self.left[below + 1..2 * n + 2].fill(ends.1);
    }

    /// The references smoothed by the [1 2 1] filter (§8.4.4.2.3).
    pub(crate) fn smooth(&self, n: usize, out: &mut Self) {
        for (o, r) in [(&mut out.top, &self.top), (&mut out.left, &self.left)] {
            for ((o, &a), (&b, &c)) in o[1..2 * n]
                .iter_mut()
                .zip(&r[..])
                .zip(r[1..].iter().zip(&r[2..]))
            {
                *o = (a + 2 * b + c + 2) >> 2;
            }
            o[2 * n] = r[2 * n];
            o[2 * n + 1] = r[2 * n];
        }
        let corner = (self.left[1] + 2 * self.top[0] + self.top[1] + 2) >> 2;
        (out.top[0], out.left[0]) = (corner, corner);
    }

    /// The bilinear smoothing of flat 32×32 luma blocks (strong intra smoothing); false, without
    /// a change to `out`, if the references are not flat enough for it.
    pub(crate) fn strong(&self, bit_depth: u8, out: &mut Self) -> bool {
        let flat = |r: &[u16; 66]| {
            (i32::from(r[0]) + i32::from(r[64]) - 2 * i32::from(r[32])).abs() < 1 << (bit_depth - 5)
        };
        if !flat(&self.top) || !flat(&self.left) {
            return false;
        }
        *out = *self;
        for (o, r) in [(&mut out.top, &self.top), (&mut out.left, &self.left)] {
            let (a, b) = (u32::from(r[0]), u32::from(r[64]));
            for (i, o) in (1..).zip(&mut o[1..64]) {
                *o = (((64 - i) * a + i * b + 32) >> 6) as u16;
            }
        }
        true
    }
}

/// Whether `mode` uses smoothed references in blocks of `n`×`n` (luma, and chroma in 4:4:4).
pub(crate) fn smooths(mode: u8, n: usize) -> bool {
    let threshold = match n {
        4 => return false,
        8 => 7,
        16 => 1,
        _ => 0,
    };
    mode != 1 && mode.abs_diff(26).min(mode.abs_diff(10)) > threshold
}

/// `intraPredAngle` of modes 2 to 34.
const ANGLE: [i32; 33] = [
    32, 26, 21, 17, 13, 9, 5, 2, 0, -2, -5, -9, -13, -17, -21, -26, -32, -26, -21, -17, -13, -9,
    -5, -2, 0, 2, 5, 9, 13, 17, 21, 26, 32,
];

/// `invAngle` of modes 11 to 25.
const INVERSE_ANGLE: [i32; 15] = [
    -4096, -1638, -910, -630, -482, -390, -315, -256, -315, -390, -482, -630, -910, -1638, -4096,
];

/// The angular prediction from the references `line[origin + i]`.
///
/// A function for the compiler: its arguments do not overlap, which the vector loop needs.
#[inline(always)]
fn interpolate<const N: usize>(line: &[u16], origin: i32, angle: i32, out: &mut [[u16; N]; N]) {
    for (y, row) in out.iter_mut().enumerate() {
        let step = (y as i32 + 1) * angle;
        let (at, weight) = ((step >> 5) + 1 + origin, (step & 31) as u16);
        let refs = &line[at as usize..][..N + 1];
        for (o, w) in row.iter_mut().zip(refs.windows(2)) {
            *o = ((32 - weight) * w[0] + weight * w[1] + 16) >> 5;
        }
    }
}

/// Predicts an `N`×`N` block. Angular modes below 18 come out transposed. `edges` turns on the
/// boundary smoothing of the DC, horizontal and vertical modes (luma below 32×32).
#[inline(always)]
pub(crate) fn predict<const N: usize>(
    refs: &Refs,
    mode: u8,
    edges: bool,
    max: u16,
    out: &mut [[u16; N]; N],
) {
    let log2 = N.trailing_zeros();
    match mode {
        0 => {
            let (right, bottom) = (refs.top[N + 1], refs.left[N + 1]);
            let top: &[u16; N] = refs.top[1..=N].try_into().expect("N samples");
            for (y, row) in out.iter_mut().enumerate() {
                let (up, down) = ((N - 1 - y) as u16, y as u16 + 1);
                let left = refs.left[y + 1];
                let base = down * bottom + N as u16;
                for (x, (o, &t)) in row.iter_mut().zip(top).enumerate() {
                    let x = x as u16;
                    let h = (N as u16 - 1 - x) * left + (x + 1) * right;
                    *o = (h + up * t + base) >> (log2 + 1);
                }
            }
        }
        1 => {
            let sum: u32 = (1..=N)
                .map(|i| u32::from(refs.top[i]) + u32::from(refs.left[i]))
                .sum();
            let dc = ((sum + N as u32) >> (log2 + 1)) as u16;
            *out = [[dc; N]; N];
            if edges {
                for i in 1..N {
                    out[0][i] = (refs.top[i + 1] + 3 * dc + 2) >> 2;
                    out[i][0] = (refs.left[i + 1] + 3 * dc + 2) >> 2;
                }
                out[0][0] = (refs.left[1] + 2 * dc + refs.top[1] + 2) >> 2;
            }
        }
        _ => {
            let (main, side) = if mode >= 18 {
                (&refs.top, &refs.left)
            } else {
                (&refs.left, &refs.top)
            };
            let angle = ANGLE[usize::from(mode - 2) % 33];
            // `line[origin + i]` is `ref[i]` of the standard.
            let mut line = [0u16; 32 + 33];
            let (line, origin): (&[u16], i32) = if angle >= 0 {
                (main, 0)
            } else {
                line[N..=2 * N].copy_from_slice(&main[..=N]);
                let inverse = INVERSE_ANGLE[usize::from(mode - 11) % 15];
                for i in (N as i32 * angle) >> 5..=-1 {
                    line[(N as i32 + i) as usize] = side[((i * inverse + 128) >> 8) as usize];
                }
                (&line, N as i32)
            };
            interpolate(line, origin, angle, out);
            if angle == 0 && edges {
                let corner = i32::from(side[0]);
                for (row, &s) in out.iter_mut().zip(&side[1..]) {
                    let v = i32::from(main[1]) + ((i32::from(s) - corner) >> 1);
                    row[0] = v.clamp(0, i32::from(max)) as u16;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check<const N: usize>(v: u16, max: u16) {
        let sharp = Refs {
            top: [v; 66],
            left: [v; 66],
        };
        let mut smoothed = Refs::EMPTY;
        sharp.smooth(N, &mut smoothed);
        let mut strong = Refs::EMPTY;
        assert!(sharp.strong(if max > 255 { 10 } else { 8 }, &mut strong));
        for refs in [&sharp, &smoothed, &strong] {
            for mode in 0..35 {
                let mut out = [[0; N]; N];
                predict(refs, mode, N < 32, max, &mut out);
                assert_eq!(out, [[v; N]; N], "mode {mode}, {N} samples");
            }
        }
    }

    /// The search counts on it to skip the predictions of flat blocks.
    #[test]
    fn every_mode_is_exact_among_equal_samples() {
        for (v, max) in [(0, 255), (77, 255), (255, 255), (1023, 1023)] {
            check::<4>(v, max);
            check::<8>(v, max);
            check::<16>(v, max);
            check::<32>(v, max);
        }
    }
}
