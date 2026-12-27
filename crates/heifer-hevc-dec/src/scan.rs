//! Scan orders (H.265 §6.5): CTB raster/tile scan conversion and coefficient scans.

use crate::params::{Pps, Sps, Tiles};

/// Coefficient scan types (`scanIdx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScanType {
    /// Up-right diagonal (0).
    Diagonal = 0,
    /// Horizontal (1).
    Horizontal = 1,
    /// Vertical (2).
    Vertical = 2,
}

/// `ScanOrder[log2BlockSize][scanIdx]`: positions `(x, y)` in scan order, for block sizes
/// 1×1 to 8×8 (`log2BlockSize` 0..=3). Used both inside 4×4 sub-blocks and for the order of
/// sub-blocks within a transform block.
#[inline]
pub fn scan_order(log2_size: u8, scan: ScanType) -> &'static [(u8, u8)] {
    let l = usize::from(log2_size);
    let len = 1usize << (2 * l);
    &SCAN_ORDERS[l][scan as usize][..len]
}

/// The inverse of [`scan_order`]: `scan_index(log2_size, scan)[y * size + x]` is the position
/// of `(x, y)` in the scan order.
#[inline]
pub fn scan_index(log2_size: u8, scan: ScanType) -> &'static [u8] {
    let l = usize::from(log2_size);
    let len = 1usize << (2 * l);
    &SCAN_INDICES[l][scan as usize][..len]
}

/// `raster_index[n]` is the raster position `(y << 2) | x` of scan position `n` in a 4×4
/// sub-block, so the residual loop reads it without unpacking a coordinate pair.
#[inline]
pub fn sub_raster(scan: ScanType) -> &'static [u8; 16] {
    &SUB_RASTER[scan as usize]
}

/// For each scan position of a 4×4 sub-block: the bit `(y << 2) | x`, then, from bit 16 on, its
/// place `(y << log2_size) + x` in a transform block of `1 << log2_size` samples, 4 to 32.
#[inline]
pub(crate) fn sub_places(log2_size: u8, scan: ScanType) -> &'static [u32; 16] {
    &SUB_PLACES[usize::from(log2_size - 2) & 3][scan as usize]
}

static SUB_PLACES: [[[u32; 16]; 3]; 4] = {
    let mut t = [[[0; 16]; 3]; 4];
    let mut i = 0;
    while i < 4 * 3 * 16 {
        let (log2_size, scan, n) = (i / 48 + 2, i / 16 % 3, i % 16);
        let raster = SUB_RASTER[scan][n] as u32;
        t[i / 48][scan][n] = 1 << raster | ((raster >> 2) << log2_size | raster & 3) << 16;
        i += 1;
    }
    t
};

/// `[log2_size][scan type]` → positions (valid prefix of length `(1 << log2_size)²`).
static SCAN_ORDERS: [[[(u8, u8); 64]; 3]; 4] = {
    let mut t = [[[(0u8, 0u8); 64]; 3]; 4];
    let mut l = 0;
    while l < 4 {
        let size = 1u8 << l;
        t[l][0] = diagonal(size);
        t[l][1] = horizontal(size);
        t[l][2] = vertical(size);
        l += 1;
    }
    t
};

/// `[log2_size][scan type]` → inverse positions (valid prefix of length `(1 << log2_size)²`).
static SCAN_INDICES: [[[u8; 64]; 3]; 4] = {
    let mut t = [[[0u8; 64]; 3]; 4];
    let mut l = 0;
    while l < 4 {
        let size = 1usize << l;
        let len = size * size;
        let mut s = 0;
        while s < 3 {
            let mut i = 0;
            while i < len {
                let (x, y) = SCAN_ORDERS[l][s][i];
                t[l][s][y as usize * size + x as usize] = i as u8;
                i += 1;
            }
            s += 1;
        }
        l += 1;
    }
    t
};

/// `[scan type]` → raster index of each 4×4 scan position.
static SUB_RASTER: [[u8; 16]; 3] = {
    let mut t = [[0u8; 16]; 3];
    let mut s = 0;
    while s < 3 {
        let mut i = 0;
        while i < 16 {
            let (x, y) = SCAN_ORDERS[2][s][i];
            t[s][i] = (y << 2) | x;
            i += 1;
        }
        s += 1;
    }
    t
};

/// Up-right diagonal scan (§6.5.3).
const fn diagonal(size: u8) -> [(u8, u8); 64] {
    let mut out = [(0u8, 0u8); 64];
    let len = (size as usize) * (size as usize);
    let mut idx = 0;
    let (mut x, mut y): (i16, i16) = (0, 0);
    while idx < len {
        while y >= 0 {
            if x < size as i16 && y < size as i16 {
                out[idx] = (x as u8, y as u8);
                idx += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    out
}

/// Horizontal scan (§6.5.4): row by row.
const fn horizontal(size: u8) -> [(u8, u8); 64] {
    let mut out = [(0u8, 0u8); 64];
    let mut idx = 0;
    let mut y = 0;
    while y < size {
        let mut x = 0;
        while x < size {
            out[idx] = (x, y);
            idx += 1;
            x += 1;
        }
        y += 1;
    }
    out
}

/// Vertical scan (§6.5.5): column by column.
const fn vertical(size: u8) -> [(u8, u8); 64] {
    let mut out = [(0u8, 0u8); 64];
    let mut idx = 0;
    let mut x = 0;
    while x < size {
        let mut y = 0;
        while y < size {
            out[idx] = (x, y);
            idx += 1;
            y += 1;
        }
        x += 1;
    }
    out
}

/// CTB address conversions between raster scan and tile scan, and tile IDs (§6.5.1).
#[derive(Debug, Clone)]
pub struct CtbLayout {
    /// Picture width in CTBs.
    pub width: u32,
    /// Picture height in CTBs.
    pub height: u32,
    /// `CtbAddrRsToTs`.
    pub rs_to_ts: Vec<u32>,
    /// `CtbAddrTsToRs`.
    pub ts_to_rs: Vec<u32>,
    /// `TileId`, indexed by tile-scan address.
    pub tile_id: Vec<u32>,
    /// First CTB column of each tile column (`colBd`), with the picture width appended.
    pub col_bd: Vec<u32>,
    /// First CTB row of each tile row (`rowBd`), with the picture height appended.
    pub row_bd: Vec<u32>,
}

impl CtbLayout {
    /// Builds the layout for a picture.
    pub fn new(sps: &Sps, pps: &Pps) -> Self {
        let (width, height) = sps.pic_size_in_ctbs();
        let (col_widths, row_heights) = match &pps.tiles {
            None => (vec![width], vec![height]),
            Some(t) => tile_sizes(t, width, height),
        };
        let bounds = |sizes: &[u32]| {
            let mut bd = vec![0];
            for s in sizes {
                bd.push(bd.last().unwrap() + s);
            }
            bd
        };
        let col_bd = bounds(&col_widths);
        let row_bd = bounds(&row_heights);

        let n = (width * height) as usize;
        let mut rs_to_ts = vec![0; n];
        for rs in 0..width * height {
            let (x, y) = (rs % width, rs / width);
            let tile_x = col_bd
                .iter()
                .rposition(|&b| b <= x)
                .unwrap()
                .min(col_widths.len() - 1);
            let tile_y = row_bd
                .iter()
                .rposition(|&b| b <= y)
                .unwrap()
                .min(row_heights.len() - 1);
            let mut ts = 0;
            for &h in &row_heights[..tile_y] {
                ts += width * h;
            }
            for &w in &col_widths[..tile_x] {
                ts += row_heights[tile_y] * w;
            }
            ts += (y - row_bd[tile_y]) * col_widths[tile_x] + x - col_bd[tile_x];
            rs_to_ts[rs as usize] = ts;
        }
        let mut ts_to_rs = vec![0; n];
        for (rs, &ts) in rs_to_ts.iter().enumerate() {
            ts_to_rs[ts as usize] = rs as u32;
        }
        let mut tile_id = vec![0; n];
        let mut id = 0;
        for j in 0..row_heights.len() {
            for i in 0..col_widths.len() {
                for y in row_bd[j]..row_bd[j + 1] {
                    for x in col_bd[i]..col_bd[i + 1] {
                        tile_id[rs_to_ts[(y * width + x) as usize] as usize] = id;
                    }
                }
                id += 1;
            }
        }
        Self {
            width,
            height,
            rs_to_ts,
            ts_to_rs,
            tile_id,
            col_bd,
            row_bd,
        }
    }

    /// Tile ID of the CTB at raster address `rs`.
    pub fn tile_of_rs(&self, rs: u32) -> u32 {
        self.tile_id[self.rs_to_ts[rs as usize] as usize]
    }

    /// First CTB column of the tile containing column `x`.
    pub fn tile_column_start(&self, x: u32) -> u32 {
        *self.col_bd.iter().rev().find(|&&b| b <= x).unwrap()
    }
}

/// Whether the 4×4 luma block (`xn`, `yn`) comes before (`x`, `y`) in the decoding order of a
/// picture of a single tile (§6.5.2): CTBs line by line, and z-order inside.
#[inline]
pub(crate) fn is_before((xn, yn): (u32, u32), (x, y): (u32, u32), log2_ctb_size: u8) -> bool {
    let (dx, dy) = (x ^ xn, y ^ yn);
    // The highest bit that differs decides, y before x; across lines of CTBs, only y.
    if dy >> (log2_ctb_size - 2) != 0 || dy >= dx || dy >= dx ^ dy {
        yn < y
    } else {
        xn < x
    }
}

/// Uniform tile spacing (6-3, 6-4).
fn uniform(n: u32, total: u32) -> Vec<u32> {
    (0..n)
        .map(|i| ((i + 1) * total) / n - (i * total) / n)
        .collect()
}

/// Tile column widths and row heights, or the picture as a single tile when the layout does not
/// match the picture size.
///
/// A PPS stores explicit tile sizes computed against the SPS that was current when it was
/// parsed, but a stream may redefine that SPS afterwards. The sizes can then sum to more than
/// the picture, which would index past the CTB tables. Such a layout is ignored here; the
/// decoder rejects it before reaching this point.
fn tile_sizes(tiles: &Tiles, width: u32, height: u32) -> (Vec<u32>, Vec<u32>) {
    checked_tile_sizes(tiles, width, height).unwrap_or_else(|| (vec![width], vec![height]))
}

/// Whether a tile layout covers exactly the picture, with one entry per declared tile.
pub(crate) fn tiles_fit(tiles: &Tiles, width: u32, height: u32) -> bool {
    checked_tile_sizes(tiles, width, height).is_some()
}

fn checked_tile_sizes(tiles: &Tiles, width: u32, height: u32) -> Option<(Vec<u32>, Vec<u32>)> {
    let cols = tiles
        .column_widths
        .clone()
        .unwrap_or_else(|| uniform(tiles.num_columns, width));
    let rows = tiles
        .row_heights
        .clone()
        .unwrap_or_else(|| uniform(tiles.num_rows, height));
    let fits = |sizes: &[u32], expected: usize, total: u32| {
        sizes.len() == expected
            && sizes.iter().all(|&s| s > 0)
            && sizes.iter().try_fold(0u32, |acc, &s| acc.checked_add(s)) == Some(total)
    };
    (fits(&cols, tiles.num_columns as usize, width) && fits(&rows, tiles.num_rows as usize, height))
        .then_some((cols, rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_fit_only_the_whole_picture() {
        let fits = |columns: &[u32], rows: &[u32]| {
            let tiles = Tiles {
                column_widths: Some(columns.to_vec()),
                row_heights: Some(rows.to_vec()),
                num_columns: 2,
                num_rows: 1,
                loop_filter_across_tiles_enabled_flag: true,
            };
            tiles_fit(&tiles, 4, 3)
        };
        assert!(fits(&[1, 3], &[3]));
        assert!(!fits(&[1, 2], &[3]) && !fits(&[1, 3], &[2]));
        assert!(!fits(&[4, 0], &[3]) && !fits(&[4], &[3]));
    }

    #[test]
    fn diagonal_4x4() {
        let d = scan_order(2, ScanType::Diagonal);
        assert_eq!(&d[..6], &[(0, 0), (0, 1), (1, 0), (0, 2), (1, 1), (2, 0)]);
        assert_eq!(d[15], (3, 3));
        assert_eq!(d.len(), 16);
    }

    #[test]
    fn horizontal_and_vertical_2x2() {
        assert_eq!(
            scan_order(1, ScanType::Horizontal),
            &[(0, 0), (1, 0), (0, 1), (1, 1)]
        );
        assert_eq!(
            scan_order(1, ScanType::Vertical),
            &[(0, 0), (0, 1), (1, 0), (1, 1)]
        );
        assert_eq!(scan_order(0, ScanType::Diagonal), &[(0, 0)]);
    }

    #[test]
    fn scan_index_inverts_scan_order() {
        for log2_size in 0..=3 {
            for scan in [ScanType::Diagonal, ScanType::Horizontal, ScanType::Vertical] {
                let order = scan_order(log2_size, scan);
                let index = scan_index(log2_size, scan);
                let size = 1usize << log2_size;
                assert_eq!(index.len(), order.len());
                for (i, &(x, y)) in order.iter().enumerate() {
                    assert_eq!(
                        usize::from(index[usize::from(y) * size + usize::from(x)]),
                        i,
                        "log2_size {log2_size}, scan {scan:?}, position ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn uniform_spacing() {
        assert_eq!(uniform(3, 10), vec![3, 3, 4]);
        assert_eq!(uniform(1, 7), vec![7]);
    }

    #[test]
    fn inconsistent_tile_layout_falls_back_to_one_tile() {
        // A PPS parsed against a 3×3 picture, used with a 2×2 one.
        let tiles = Tiles {
            column_widths: Some(vec![1, 2]),
            row_heights: Some(vec![3]),
            num_columns: 2,
            num_rows: 1,
            loop_filter_across_tiles_enabled_flag: false,
        };
        assert_eq!(tile_sizes(&tiles, 2, 2), (vec![2], vec![2]));
        assert!(!tiles_fit(&tiles, 2, 2));
    }

    #[test]
    fn consistent_tile_layout_is_kept() {
        let tiles = Tiles {
            column_widths: Some(vec![1, 1]),
            row_heights: Some(vec![2]),
            num_columns: 2,
            num_rows: 1,
            loop_filter_across_tiles_enabled_flag: false,
        };
        assert_eq!(tile_sizes(&tiles, 2, 2), (vec![1, 1], vec![2]));
        assert!(tiles_fit(&tiles, 2, 2));
    }
}
