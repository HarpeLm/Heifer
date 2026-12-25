//! Intra block copy (AV1 §5.11.7, §6.10.24): blocks predicted from an earlier part of the same
//! picture, for the repeated letters and icons of screenshots.

use std::ops::Range;

use heifer_av1_dec::cdf_tables::Cdfs;
use heifer_av1_dec::predict::{self, Plane, Sample};

use crate::symbol::SymbolEncoder;
use crate::tile::sym_bits;

/// `BILINEAR`.
const BILINEAR: usize = 3;
/// Side of the blocks looked up, in samples.
const SIDE: usize = 8;
const HASH_BITS: u32 = 18;
const NO_HASH: u32 = u32::MAX;
/// Limit of the vectors and of their coded differences, in samples.
pub(crate) const LONGEST: i32 = 1 << 11;
/// Earlier positions looked at for each block.
const TRIES: usize = 32;

/// A block and the tile that holds it, in units of 4 samples.
pub(crate) struct Place {
    pub(crate) row: usize,
    pub(crate) col: usize,
    pub(crate) bw4: usize,
    pub(crate) bh4: usize,
    pub(crate) rows: Range<usize>,
    pub(crate) cols: Range<usize>,
}

impl Place {
    /// Whether the block may copy the samples `dv` (rows, columns) away: they must be in the tile
    /// and decoded early enough, 256 samples before or in the superblocks above, along a diagonal.
    pub(crate) fn allows(&self, dv: [i32; 2]) -> bool {
        let (top, left) = (self.row as i32 * 4 + dv[0], self.col as i32 * 4 + dv[1]);
        if dv.iter().any(|v| v.abs() >= LONGEST) {
            return false;
        }
        let (bottom, right) = (top + self.bh4 as i32 * 4, left + self.bw4 as i32 * 4);
        if top < self.rows.start as i32 * 4
            || left < self.cols.start as i32 * 4
            || bottom > self.rows.end as i32 * 4
            || right > self.cols.end as i32 * 4
        {
            return false;
        }
        let (sb_row, sb_col) = (self.row as i32 / 16, self.col as i32 / 16);
        let (from_row, from_col) = ((bottom - 1) / 64, (right - 1) / 64);
        let per_row = self.cols.len().div_ceil(16) as i32;
        from_row * per_row + from_col < sb_row * per_row + sb_col - 4
            && from_row <= sb_row
            && from_col < sb_col - 4 + 5 * (sb_row - from_row)
    }

    /// The predicted vector, in 1/8 sample, from the first two of the neighbours.
    pub(crate) fn predicted(&self, neighbours: [[i32; 2]; 2]) -> [i32; 2] {
        match neighbours {
            [[0, 0], [0, 0]] if self.row < self.rows.start + 16 => [0, -(64 + 256) * 8],
            [[0, 0], [0, 0]] => [-64 * 8, 0],
            [[0, 0], second] => second,
            [first, _] => first,
        }
    }
}

/// Runs `$code` on each symbol of a vector difference in whole samples, in 1/8 sample, with its
/// CDF (`read_mv()` with `MV_INTRABC_CONTEXT`).
macro_rules! vector_symbols {
    ([$($borrow:tt)+] $cdfs:ident, $diff:ident, |$cdf:ident, $symbol:ident| $code:expr) => {{
        let ($cdf, $symbol) = (
            $($borrow)+ $cdfs.mv_joint[1],
            usize::from($diff[1] != 0) + 2 * usize::from($diff[0] != 0),
        );
        $code;
        for (i, v) in $diff.into_iter().enumerate().filter(|(_, v)| *v != 0) {
            let whole = v.unsigned_abs() as usize / 8 - 1;
            let class = if whole < 2 { 0 } else { whole.ilog2() as usize };
            let ($cdf, $symbol) = ($($borrow)+ $cdfs.mv_sign[1][i], usize::from(v < 0));
            $code;
            let ($cdf, $symbol) = ($($borrow)+ $cdfs.mv_class[1][i], class);
            $code;
            if class == 0 {
                let ($cdf, $symbol) = ($($borrow)+ $cdfs.mv_class0_bit[1][i], whole);
                $code;
            }
            for bit in 0..class {
                let ($cdf, $symbol) = ($($borrow)+ $cdfs.mv_bit[1][i][bit], whole >> bit & 1);
                $code;
            }
        }
    }};
}

pub(crate) fn vector_bits(cdfs: &Cdfs, diff: [i32; 2]) -> f64 {
    let mut bits = 0.0;
    vector_symbols!([&] cdfs, diff, |cdf, symbol| bits += sym_bits(cdf, symbol));
    bits
}

pub(crate) fn write_vector(enc: &mut SymbolEncoder, cdfs: &mut Cdfs, diff: [i32; 2]) {
    vector_symbols!([&mut] cdfs, diff, |cdf, symbol| enc.symbol(cdf, symbol));
}

/// Predicts the `w` by `h` block at `(x, y)` of `plane` from the samples `mv` away, in 1/16
/// sample. `cols` and `rows` are those of the tile.
pub(crate) fn predict<S: Sample>(
    plane: &mut Plane<S>,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    mv: [i32; 2],
    (cols, rows): (Range<usize>, Range<usize>),
    bit_depth: u32,
) {
    let from = [
        (y - rows.start) as i32 * 16 + mv[0],
        (x - cols.start) as i32 * 16 + mv[1],
    ];
    let start = plane.idx(cols.start, rows.start);
    if (from[0] | from[1]) & 15 == 0 {
        let first = start + (from[0] / 16) as usize * plane.stride + (from[1] / 16) as usize;
        let to = plane.idx(x, y);
        for i in (0..h).map(|i| i * plane.stride) {
            plane.data.copy_within(first + i..first + i + w, to + i);
        }
        return;
    }
    let pred = predict::block_inter(
        &plane.data[start..],
        plane.stride,
        cols.len() as i32 - 1,
        rows.len() as i32 - 1,
        (from[1] << 6) + 32,
        (from[0] << 6) + 32,
        1 << 10,
        1 << 10,
        w,
        h,
        [BILINEAR; 2],
        if bit_depth == 12 { [5, 9] } else { [3, 11] },
    );
    let max = (1 << bit_depth) - 1;
    for (i, row) in pred.chunks_exact(w).enumerate() {
        let to = plane.idx(x, y + i);
        for (o, &p) in plane.data[to..][..w].iter_mut().zip(row) {
            *o = S::from_i32(p.clamp(0, max));
        }
    }
}

/// Where each 8 by 8 block of the source is found, at any position.
pub(crate) struct Repeats {
    /// By position (`y * w + x`), `NO_HASH` for one color or outside the picture.
    hashes: Vec<u32>,
    /// Start of the positions of each hash in `positions`.
    starts: Vec<u32>,
    /// Positions by hash, increasing.
    positions: Vec<u32>,
    w: usize,
}

impl Repeats {
    pub(crate) fn new<S: Sample>(luma: &Plane<S>, w: usize, h: usize) -> Self {
        let hashes = hashes(luma, w, h);
        let mut starts = vec![0u32; (1 << HASH_BITS) + 1];
        for &hash in hashes.iter().filter(|&&hash| hash != NO_HASH) {
            starts[hash as usize + 1] += 1;
        }
        for i in 1..starts.len() {
            starts[i] += starts[i - 1];
        }
        let mut next = starts.clone();
        let mut positions = vec![0; starts[1 << HASH_BITS] as usize];
        for (at, &hash) in hashes.iter().enumerate() {
            if hash != NO_HASH {
                let next = &mut next[hash as usize];
                positions[*next as usize] = at as u32;
                *next += 1;
            }
        }
        Self {
            hashes,
            starts,
            positions,
            w,
        }
    }

    /// Whether copies are worth the filters that they turn off: enough 8 by 8 blocks are exact
    /// copies of earlier ones, the most contrasted ones counting most.
    pub(crate) fn worth_it<S: Sample>(
        &self,
        luma: &Plane<S>,
        tiles: &[(usize, usize, usize, usize)],
        bit_depth: u32,
    ) -> bool {
        let line = |x: usize, y: usize| &luma.data[luma.idx(x, y)..][..SIDE];
        let differences = |a: &[S], b: &[S]| -> u64 {
            let pairs = a.iter().zip(b);
            pairs
                .map(|(a, b)| u64::from(a.to_i32().abs_diff(b.to_i32())))
                .sum()
        };
        let mut contrast = 0;
        for &(row0, row1, col0, col1) in tiles {
            for row in (row0..row1).step_by(2) {
                for col in (col0..col1.min(self.w.div_ceil(4))).step_by(2) {
                    let place = Place {
                        row,
                        col,
                        bw4: 2,
                        bh4: 2,
                        rows: row0..row1,
                        cols: col0..col1,
                    };
                    let (x, y) = (col * 4, row * 4);
                    let same = |[dy, dx]: [i32; 2]| {
                        let (x0, y0) = ((x as i32 + dx) as usize, (y as i32 + dy) as usize);
                        (0..SIDE).all(|i| line(x, y + i) == line(x0, y0 + i))
                    };
                    if self.vectors(&place).any(same) {
                        for i in 0..SIDE {
                            let row = line(x, y + i);
                            contrast += differences(row, &row[1..]);
                            if i > 0 {
                                contrast += differences(row, line(x, y + i - 1));
                            }
                        }
                    }
                }
            }
        }
        // On 87 pictures, copies made those above this limit 2 to 60 % smaller, but for two of
        // them, and those below up to 17 % larger.
        let blocks = self.hashes.len() as u64 / 64;
        contrast >> (bit_depth - 8) >= 42 * blocks
    }

    /// The positions before `at` with its hash.
    fn before(&self, at: usize) -> &[u32] {
        let Some(&hash) = self.hashes.get(at).filter(|&&hash| hash != NO_HASH) else {
            return &[];
        };
        let hash = hash as usize;
        let all = &self.positions[self.starts[hash] as usize..self.starts[hash + 1] as usize];
        &all[..all.partition_point(|&p| (p as usize) < at)]
    }

    /// Vectors (rows, columns), in samples, to blocks that may look like `place`, nearest rows
    /// first: those of its 8 by 8 block with the fewest earlier positions.
    pub(crate) fn vectors<'a>(
        &'a self,
        place: &'a Place,
    ) -> impl Iterator<Item = [i32; 2]> + use<'a> {
        let (at, before) = (0..place.bh4)
            .step_by(2)
            .flat_map(|dy| (0..place.bw4).step_by(2).map(move |dx| (dx, dy)))
            .filter(|&(dx, _)| (place.col + dx) * 4 < self.w)
            .map(|(dx, dy)| (place.row + dy) * 4 * self.w + (place.col + dx) * 4)
            .map(|at| (at, self.before(at)))
            .filter(|(_, before)| !before.is_empty())
            .min_by_key(|(_, before)| before.len())
            .unwrap_or((0, &[]));
        // When a pattern repeats often, the nearest are not decoded yet: from the last that surely
        // are, right above the superblock or on the left.
        let decoded = if before.len() <= TRIES {
            None
        } else if place.row / 16 > place.rows.start / 16 {
            let down = at / self.w - place.row * 4;
            let bottom = place.row / 16 * 64 - place.bh4 * 4;
            Some((bottom + down) * self.w + at % self.w)
        } else {
            (at % self.w >= 64 + 256).then(|| at - (64 + 256))
        };
        let far = decoded.map_or(0, |last| before.partition_point(|&p| p as usize <= last));
        let nearest = before.iter().rev().take(TRIES);
        nearest
            .chain(before[..far].iter().rev().take(TRIES))
            .map(move |&p| {
                let (p, w) = (p as usize, self.w);
                [
                    (p / w) as i32 - (at / w) as i32,
                    (p % w) as i32 - (at % w) as i32,
                ]
            })
            .filter(|&dv| place.allows(dv))
    }
}

/// The hash of the 8 by 8 block at each position.
fn hashes<S: Sample>(luma: &Plane<S>, w: usize, h: usize) -> Vec<u32> {
    const MUL: u32 = 0x9E37_79B1;
    let mut hashes = vec![NO_HASH; w * h];
    let Some(across) = (w + 1).checked_sub(SIDE) else {
        return hashes;
    };
    // The last 8 rows: the hash of 8 samples, and 0 when they are the same. Each loop does one step
    // for a whole row, which the compiler makes vectors of.
    let mut rows = vec![vec![(0u32, 0u32); across]; SIDE];
    let mut blocks = vec![(0u32, 0u32); across];
    for y in 0..h {
        let line = &luma.data[luma.idx(0, y)..][..w];
        let row = &mut rows[y % SIDE];
        row.fill((0, 0));
        for i in 0..SIDE {
            for ((out, v), first) in row.iter_mut().zip(&line[i..]).zip(line) {
                let (v, first) = (u32::from(v.to_u16()), u32::from(first.to_u16()));
                out.0 = out.0.wrapping_mul(MUL).wrapping_add(v + 1);
                out.1 |= v ^ first;
            }
        }
        let Some(top) = (y + 1).checked_sub(SIDE) else {
            continue;
        };
        blocks.fill((0, 0));
        let first = &rows[top % SIDE];
        for i in top..=y {
            for ((block, row), first) in blocks.iter_mut().zip(&rows[i % SIDE]).zip(first) {
                let hash = (block.0 ^ row.0).wrapping_mul(0x85EB_CA77);
                block.0 = hash.rotate_left(13);
                block.1 |= row.1 | (row.0 ^ first.0);
            }
        }
        for (out, &(hash, differ)) in hashes[top * w..].iter_mut().zip(&blocks) {
            if differ != 0 {
                *out = hash.wrapping_mul(MUL) >> (32 - HASH_BITS);
            }
        }
    }
    hashes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_wait_for_the_samples_to_be_decoded() {
        let place = |row, col| Place {
            row,
            col,
            bw4: 2,
            bh4: 2,
            rows: 0..64,
            cols: 0..128,
        };
        // In the same superblocks: 256 samples before, and the whole one.
        assert!(place(0, 80).allows([0, -320]));
        assert!(place(0, 80).allows([56, -264]));
        assert!(!place(0, 80).allows([0, -263]));
        assert!(!place(4, 0).allows([-16, 0]));
        // One superblock row above: up to the next superblock, but not further.
        assert!(place(16, 0).allows([-64, 0]));
        assert!(place(16, 0).allows([-8, 56]));
        assert!(!place(16, 0).allows([-8, 57]));
        assert!(!place(15, 0).allows([-7, 0]));
        // Out of the tile.
        assert!(!place(0, 80).allows([-1, -320]));
        assert!(!place(16, 0).allows([-64, -1]));
        assert!(!place(62, 0).allows([1, 0]));
    }
}
