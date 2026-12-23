//! The CDEF direction process (§7.15.2) on 8 blocks at a time, with the samples of the 8 blocks
//! side by side. Each step is a function of its own on arrays of a known size: in a larger one,
//! its loops are not all vectorized.

use super::CDEF_PATCH;
use crate::predict::Sample;

/// The rows of an 8×8 block in a patch.
pub(super) type Block<S> = [S; 7 * CDEF_PATCH + 8];

/// A value of each of the 8 blocks.
type OfBlocks = [i16; 8];

/// The samples of 8 blocks, on their way from one block after the other to side by side.
#[derive(Default)]
pub(super) struct Directions {
    blocks: [[[u8; 8]; 8]; 8],
    by_2: [[[[u8; 2]; 8]; 8]; 4],
    by_8: [[[[u8; 2]; 4]; 8]; 8],
    rows: [[OfBlocks; 8]; 8],
    /// The sums of 2 rows, and those of 2 columns.
    row_pairs: [[OfBlocks; 8]; 4],
    column_pairs: [[OfBlocks; 4]; 8],
}

impl Directions {
    /// `yDir` and `var` of `blocks`.
    pub(super) fn search<S: Sample>(
        &mut self,
        blocks: [&Block<S>; 8],
        coeff_shift: u32,
        dirs: &mut [(usize, i32); 8],
    ) {
        const DIAGONAL: [i32; 7] = [840, 420, 280, 210, 168, 140, 120];
        const SLANTED: [i32; 3] = [420, 210, 140];
        for (to, block) in self.blocks.iter_mut().zip(blocks) {
            load(block, coeff_shift, to);
        }
        for (to, [a, b]) in self.by_2.iter_mut().zip(self.blocks.as_chunks().0) {
            interleave_2(a, b, to);
        }
        interleave_4(&self.by_2, &mut self.by_8);
        center(&self.by_8, &mut self.rows);
        for (to, [a, b]) in self.row_pairs.iter_mut().zip(self.rows.as_chunks().0) {
            add_rows(a, b, to);
        }
        add_columns(&self.rows, &mut self.column_pairs);

        let mut costs = [[0; 8]; 8];
        let mut sums = [[[0; 8]; 16]; 6];
        let [down, up, down_1, up_3, down_7, up_5] = &mut sums;
        diagonals(&self.rows, down, up);
        diagonals(&self.column_pairs, down_1, up_3);
        diagonals(&self.row_pairs, down_7, up_5);
        cost(&down[..15], &DIAGONAL, &mut costs[0]);
        cost(&down_1[..11], &SLANTED, &mut costs[1]);
        cost(&up_3[..11], &SLANTED, &mut costs[3]);
        cost(&up[..15], &DIAGONAL, &mut costs[4]);
        cost(&up_5[..11], &SLANTED, &mut costs[5]);
        cost(&down_7[..11], &SLANTED, &mut costs[7]);
        let (mut across, mut along) = ([[0; 8]; 8], [[0; 8]; 8]);
        straight(&self.column_pairs, &self.row_pairs, &mut across, &mut along);
        cost(&across, &[], &mut costs[2]);
        cost(&along, &[], &mut costs[6]);

        let (mut best, mut dir) = ([0; 8], [0; 8]);
        for (d, cost) in (0..).zip(&costs) {
            keep_best(cost, d, &mut best, &mut dir);
        }
        *dirs = std::array::from_fn(|b| {
            let dir = dir[b] as usize & 7;
            (dir, (best[b] - costs[(dir + 4) & 7][b]) >> 10)
        });
    }
}

/// The 8 most significant bits of the samples of a block.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn load<S: Sample>(block: &Block<S>, coeff_shift: u32, to: &mut [[u8; 8]; 8]) {
    for (i, to) in to.iter_mut().enumerate() {
        let row: &[S; 8] = block[i * CDEF_PATCH..].first_chunk().expect("8 samples");
        for j in 0..8 {
            // The mask spares the check of the shift in the loop.
            to[j] = (row[j].to_u16() >> (coeff_shift & 15)) as u8;
        }
    }
}

#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn interleave_2(a: &[[u8; 8]; 8], b: &[[u8; 8]; 8], to: &mut [[[u8; 2]; 8]; 8]) {
    let samples = a.as_flattened().iter().zip(b.as_flattened());
    for (to, (a, b)) in to.as_flattened_mut().iter_mut().zip(samples) {
        *to = [*a, *b];
    }
}

#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn interleave_4(from: &[[[[u8; 2]; 8]; 8]; 4], to: &mut [[[[u8; 2]; 4]; 8]; 8]) {
    let from: [&[[u8; 2]; 64]; 4] =
        std::array::from_fn(|k| from[k].as_flattened().first_chunk().expect("64 samples"));
    let to: &mut [[[u8; 2]; 4]; 64] = to.as_flattened_mut().first_chunk_mut().expect("64 samples");
    for i in 0..64 {
        for k in 0..4 {
            to[i][k] = from[k][i];
        }
    }
}

/// The samples around 0, in 16 bits.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn center(from: &[[[[u8; 2]; 4]; 8]; 8], to: &mut [[OfBlocks; 8]; 8]) {
    let from = from.as_flattened().as_flattened().as_flattened();
    let to = to.as_flattened_mut().as_flattened_mut();
    for (to, from) in to.iter_mut().zip(from) {
        *to = i16::from(*from) - 128;
    }
}

#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn add_rows(a: &[OfBlocks; 8], b: &[OfBlocks; 8], to: &mut [OfBlocks; 8]) {
    for j in 0..8 {
        for k in 0..8 {
            to[j][k] = a[j][k] + b[j][k];
        }
    }
}

#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn add_columns(rows: &[[OfBlocks; 8]; 8], to: &mut [[OfBlocks; 4]; 8]) {
    for (to, row) in to.iter_mut().zip(rows) {
        for (to, [a, b]) in to.iter_mut().zip(row.as_chunks().0) {
            for k in 0..8 {
                to[k] = a[k] + b[k];
            }
        }
    }
}

/// The sums of each row, from those of 2 columns, and of each column, from those of 2 rows.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn straight(
    column_pairs: &[[OfBlocks; 4]; 8],
    row_pairs: &[[OfBlocks; 8]; 4],
    rows: &mut [OfBlocks; 8],
    columns: &mut [OfBlocks; 8],
) {
    for (to, [a, b, c, d]) in rows.iter_mut().zip(column_pairs) {
        for k in 0..8 {
            to[k] = a[k] + b[k] + c[k] + d[k];
        }
    }
    let [a, b, c, d] = row_pairs;
    for (j, to) in columns.iter_mut().enumerate() {
        for k in 0..8 {
            to[k] = a[j][k] + b[j][k] + c[j][k] + d[j][k];
        }
    }
}

/// Sums `rows` along both diagonals: value `j` of row `i` goes to `down[i + j]` and to
/// `up[H - 1 - i + j]`.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn diagonals<const W: usize, const H: usize>(
    rows: &[[OfBlocks; W]; H],
    down: &mut [OfBlocks; 16],
    up: &mut [OfBlocks; 16],
) {
    let add = |sums: &mut [OfBlocks; 16], at: usize, row: &[OfBlocks; W]| {
        let sums: &mut [OfBlocks; W] = sums[at & 7..].first_chunk_mut().expect("W sums");
        for (sum, v) in sums.iter_mut().zip(row) {
            for k in 0..8 {
                sum[k] += v[k];
            }
        }
    };
    for (i, row) in rows.iter().enumerate() {
        add(down, i, row);
        add(up, H - 1 - i, row);
    }
}

/// The squares of `sums`, times `weights` from both ends and 105 between them.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn cost<const N: usize>(sums: &[OfBlocks], weights: &[i32; N], cost: &mut [i32; 8]) {
    let square = |v: i16| i32::from(v) * i32::from(v);
    let (first, sums) = sums.split_at(N);
    let (sums, last) = sums.split_at(sums.len() - N);
    let mut total = [0; 8];
    for sum in sums {
        for k in 0..8 {
            total[k] += square(sum[k]);
        }
    }
    for total in &mut total {
        *total *= 105;
    }
    for ((a, b), weight) in first.iter().zip(last.iter().rev()).zip(weights) {
        for k in 0..8 {
            total[k] += (square(a[k]) + square(b[k])) * weight;
        }
    }
    *cost = total;
}

/// Keeps `cost`, of direction `d`, where it is higher than `best`.
#[cfg_attr(
    target_arch = "x86_64",
    multiversion::multiversion(targets("x86_64+avx2+bmi1+bmi2+fma+lzcnt"))
)]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn keep_best(cost: &[i32; 8], d: i32, best: &mut [i32; 8], dir: &mut [i32; 8]) {
    for k in 0..8 {
        // With a mask rather than an `if`, which becomes a branch per block.
        let higher = -i32::from(cost[k] > best[k]);
        dir[k] = (dir[k] & !higher) | (d & higher);
        best[k] = best[k].max(cost[k]);
    }
}

#[cfg(test)]
mod tests {
    use super::super::cdef_direction;
    use super::*;

    /// `search()` against `cdef_direction()`, itself checked against the specification.
    #[test]
    fn search_matches_the_search_of_one_block() {
        let mut seed = 1u32;
        let mut directions = Directions::default();
        for case in 0..3_000 {
            let shift = [0, 2, 4][case % 3];
            let max = (256 << shift) - 1;
            let blocks: [Block<u16>; 8] = std::array::from_fn(|b| {
                std::array::from_fn(|i| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    match (case + b) % 4 {
                        0 => max * (seed >> 30 & 1) as u16,
                        1 => max * ((i / CDEF_PATCH + i % CDEF_PATCH) / 3 % 2) as u16,
                        2 => max,
                        _ => (seed >> 8) as u16 & max,
                    }
                })
            });
            let mut dirs = [(0, 0); 8];
            directions.search(blocks.each_ref(), shift, &mut dirs);
            let expected = blocks
                .each_ref()
                .map(|block| cdef_direction(block, CDEF_PATCH, shift));
            assert_eq!(dirs, expected);
            if shift == 0 {
                let bytes = blocks.map(|block| block.map(|v| v as u8));
                directions.search(bytes.each_ref(), 0, &mut dirs);
                assert_eq!(dirs, expected);
            }
        }
    }
}
