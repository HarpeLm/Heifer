//! The deblocking filter (H.265 §8.7.2) inside a tree block of an intra picture, whose edges all
//! have the highest strength. The edges with the tree blocks above, below and on the right are left
//! out: what they need of those is not at hand.

use super::super::{CTB, Unit};
use super::TC_OFFSET;

/// `β′` for QPs from 16 (Table 8-12).
const BETA: [i32; 36] = [
    6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42,
    44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64,
];

/// `tC′` for QPs from 18 (Table 8-12).
const TC: [i32; 36] = [
    1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 9, 10, 11, 13,
    14, 16, 18, 20, 22, 24,
];

/// Per edge of the 8×8 grid, bits of the 8 samples along it: upright ones, then level ones.
pub(super) struct Edges([[u8; 4]; 2]);

impl Edges {
    pub(super) fn of(units: &[Unit], left: bool) -> Self {
        let mut edges = [[0u8; 4]; 2];
        for unit in units {
            let (x, y) = (unit.x % CTB / 8, unit.y % CTB / 8);
            let n = 1usize << (unit.log2 - 3);
            let along = |from: usize| ((1u8 << n) - 1) << from;
            edges[0][x] |= along(y);
            edges[1][y] |= along(x);
            if unit.split && n > 1 {
                edges[0][x + n / 2] |= along(y);
                edges[1][y + n / 2] |= along(x);
            }
        }
        if !left {
            edges[0][0] = 0;
        }
        edges[1][0] = 0;
        Self(edges)
    }

    /// Filters a plane of the tree block, whose first sample is `rec[origin]`. `half` is 1 for the
    /// chroma of 4:2:0, and `qp` that of the plane, with the offset of the bit depth.
    pub(super) fn filter(
        &self,
        (rec, stride, origin): (&mut [u16], usize, usize),
        (luma, half): (bool, usize),
        qp: i32,
        bit_depth: u8,
    ) {
        let depth = bit_depth - 8;
        let qp = qp - 6 * i32::from(depth);
        let limit = |table: &[i32; 36], at: i32| match usize::try_from(at) {
            Ok(at) => table[at.min(35)] << depth,
            Err(_) => 0,
        };
        let (beta, tc) = (
            limit(&BETA, qp - 16),
            limit(&TC, qp + 2 + 2 * TC_OFFSET - 18),
        );
        if tc == 0 {
            return;
        }
        let max = (1i32 << bit_depth) - 1;
        let run = 8 >> half; // samples along the edge per bit
        for (edges, (across, along)) in self.0.iter().zip([(1, stride), (stride, 1)]) {
            // Chroma has a grid of 8 samples of its own.
            for (k, &bits) in edges.iter().enumerate().step_by(1 + half) {
                for j in (0..4).filter(|j| bits >> j & 1 != 0) {
                    let at = origin + k * run * across + j * run * along;
                    if luma {
                        for at in [at, at + 4 * along] {
                            smooth(rec, at, (across, along), (beta, tc), max);
                        }
                        continue;
                    }
                    for at in (0..run).map(|i| at + i * along) {
                        let [p1, p0, q0, q1] = [at - 2 * across, at - across, at, at + across]
                            .map(|i| i32::from(rec[i]));
                        let delta = ((((q0 - p0) << 2) + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                        rec[at - across] = (p0 + delta).clamp(0, max) as u16;
                        rec[at] = (q0 - delta).clamp(0, max) as u16;
                    }
                }
            }
        }
    }
}

/// Filters four lines of a luma edge (§8.7.2.5.3, §8.7.2.5.6 and §8.7.2.5.7).
fn smooth(
    rec: &mut [u16],
    at: usize,
    (across, along): (usize, usize),
    (beta, tc): (i32, i32),
    max: i32,
) {
    let line = |rec: &[u16], i: usize| -> [i32; 8] {
        std::array::from_fn(|k| i32::from(rec[at + i * along + k * across - 4 * across]))
    };
    let ends = [line(rec, 0), line(rec, 3)];
    // The second differences on both sides.
    let dp = ends.map(|l| (l[1] - 2 * l[2] + l[3]).abs());
    let dq = ends.map(|l| (l[6] - 2 * l[5] + l[4]).abs());
    if dp[0] + dp[1] + dq[0] + dq[1] >= beta {
        return;
    }
    let strong = (0..2).all(|i| {
        let l = ends[i];
        2 * (dp[i] + dq[i]) < beta >> 2
            && (l[0] - l[3]).abs() + (l[4] - l[7]).abs() < beta >> 3
            && (l[3] - l[4]).abs() < (5 * tc + 1) >> 1
    });
    let side = (beta + (beta >> 1)) >> 3;
    let (deep_p, deep_q) = (dp[0] + dp[1] < side, dq[0] + dq[1] < side);
    for i in 0..4 {
        let l = line(rec, i);
        let [p3, p2, p1, p0, q0, q1, q2, q3] = l;
        let mut out = l;
        if strong {
            let near = |v: i32, old: i32| v.clamp(old - 2 * tc, old + 2 * tc);
            out[3] = near((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3, p0);
            out[2] = near((p2 + p1 + p0 + q0 + 2) >> 2, p1);
            out[1] = near((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3, p2);
            out[4] = near((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3, q0);
            out[5] = near((p0 + q0 + q1 + q2 + 2) >> 2, q1);
            out[6] = near((p0 + q0 + q1 + 3 * q2 + 2 * q3 + 4) >> 3, q2);
        } else {
            let delta = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;
            if delta.abs() >= 10 * tc {
                continue;
            }
            let delta = delta.clamp(-tc, tc);
            out[3] = p0 + delta;
            out[4] = q0 - delta;
            let half = tc >> 1;
            if deep_p {
                out[2] = p1 + ((((p2 + p0 + 1) >> 1) - p1 + delta) >> 1).clamp(-half, half);
            }
            if deep_q {
                out[5] = q1 + ((((q2 + q0 + 1) >> 1) - q1 - delta) >> 1).clamp(-half, half);
            }
        }
        for (k, v) in out.into_iter().enumerate().skip(1).take(6) {
            rec[at + i * along + k * across - 4 * across] = v.clamp(0, max) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooths_block_edges_but_not_those_of_the_picture() {
        let units = [(0, 0), (16, 0), (0, 16), (16, 16)].map(|(x, y)| Unit::new(x, y, 4, 1));
        let edges = Edges::of(&units, false);
        // A step of the size of a quantization error, then one that belongs to the picture.
        for (step, changed) in [(4, true), (150, false)] {
            let mut rec: Vec<u16> = (0..CTB * CTB)
                .map(|i| if i % CTB < 16 { 100 } else { 100 + step })
                .collect();
            let before = rec.clone();
            edges.filter((&mut rec, CTB, 0), (true, 0), 37, 8);
            assert_eq!(rec != before, changed);
            for (now, before) in rec.chunks(CTB).zip(before.chunks(CTB)) {
                // At most three samples on each side.
                assert_eq!((&now[..13], &now[19..]), (&before[..13], &before[19..]));
                assert!(now.is_sorted());
            }
        }
    }
}
