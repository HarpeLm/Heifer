//! Sequence header and frame header OBUs (AV1 §5.5 and §5.9) of a still picture: a reduced still
//! picture header, then one key frame whose `OBU_FRAME` carries its tiles.

use crate::bits::{BitWriter, obu};

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_FRAME: u8 = 6;

const MAX_TILE_WIDTH: u32 = 4096;
const MAX_TILE_AREA: u32 = 4096 * 2304;
const MAX_TILE_COLS: u32 = 64;
const MAX_TILE_ROWS: u32 = 64;

/// What the sequence header says about the picture.
#[derive(Debug, Clone)]
pub(crate) struct Sequence {
    pub(crate) profile: u8,
    pub(crate) level_idx: u8,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bit_depth: u8,
    pub(crate) monochrome: bool,
    pub(crate) sub_x: bool,
    pub(crate) sub_y: bool,
    /// Colour primaries, transfer characteristics and matrix coefficients (ITU-T H.273).
    pub(crate) colour: (u8, u8, u8),
    pub(crate) full_range: bool,
    pub(crate) chroma_sample_position: u8,
    pub(crate) enable_intra_edge_filter: bool,
}

impl Sequence {
    /// `sequence_header_obu()` with `reduced_still_picture_header`.
    pub(crate) fn obu(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.f(3, u32::from(self.profile));
        w.bit(true); // still_picture
        w.bit(true); // reduced_still_picture_header
        w.f(5, u32::from(self.level_idx));
        let bits = |v: u32| (32 - v.leading_zeros()).max(1);
        let (wb, hb) = (bits(self.width - 1), bits(self.height - 1));
        w.f(4, wb - 1);
        w.f(4, hb - 1);
        w.f(wb, self.width - 1);
        w.f(hb, self.height - 1);
        w.bit(false); // use_128x128_superblock
        w.bit(false); // enable_filter_intra
        w.bit(self.enable_intra_edge_filter);
        w.bit(false); // enable_superres
        w.bit(false); // enable_cdef
        w.bit(false); // enable_restoration
        self.color_config(&mut w);
        w.bit(false); // film_grain_params_present
        w.trailing_bits();
        obu(OBU_SEQUENCE_HEADER, &w.into_bytes())
    }

    fn color_config(&self, w: &mut BitWriter) {
        let high = self.bit_depth > 8;
        w.bit(high);
        if self.profile == 2 && high {
            w.bit(self.bit_depth == 12);
        }
        if self.profile != 1 {
            w.bit(self.monochrome);
        }
        let (cp, tc, mc) = self.colour;
        let described = self.colour != (2, 2, 2);
        w.bit(described);
        if described {
            w.f(8, u32::from(cp));
            w.f(8, u32::from(tc));
            w.f(8, u32::from(mc));
        }
        if self.monochrome {
            w.bit(self.full_range);
            return;
        }
        if (cp, tc, mc) == (1, 13, 0) {
            // sRGB: full range 4:4:4, nothing more to say but separate_uv_delta_q.
        } else {
            w.bit(self.full_range);
            if self.profile == 2 && self.bit_depth == 12 {
                w.bit(self.sub_x);
                if self.sub_x {
                    w.bit(self.sub_y);
                }
            }
            if self.sub_x && self.sub_y {
                w.f(2, u32::from(self.chroma_sample_position));
            }
        }
        w.bit(false); // separate_uv_delta_q
    }

    /// `MiCols` and `MiRows`.
    pub(crate) fn mi_size(&self) -> (usize, usize) {
        (
            2 * self.width.div_ceil(8) as usize,
            2 * self.height.div_ceil(8) as usize,
        )
    }
}

/// The smallest `k` such that `blk << k >= target`.
fn tile_log2(blk: u32, target: u32) -> u32 {
    let mut k = 0;
    while (blk << k) < target {
        k += 1;
    }
    k
}

/// A uniform tiling of the frame, in 64×64 superblocks.
#[derive(Debug, Clone)]
pub(crate) struct Tiling {
    min_cols_log2: u32,
    max_cols_log2: u32,
    min_rows_log2: u32,
    max_rows_log2: u32,
    cols_log2: u32,
    rows_log2: u32,
    /// `MiColStarts` and `MiRowStarts`, ending with `MiCols` and `MiRows`.
    pub(crate) col_starts: Vec<usize>,
    pub(crate) row_starts: Vec<usize>,
}

impl Tiling {
    /// The fewest tiles the frame needs, or about `wanted` of them when more are possible.
    pub(crate) fn new(mi_cols: usize, mi_rows: usize, wanted: usize) -> Self {
        let sb_cols = mi_cols.div_ceil(16) as u32;
        let sb_rows = mi_rows.div_ceil(16) as u32;
        let min_cols_log2 = tile_log2(MAX_TILE_WIDTH >> 6, sb_cols);
        let max_cols_log2 = tile_log2(1, sb_cols.min(MAX_TILE_COLS));
        let max_rows_log2 = tile_log2(1, sb_rows.min(MAX_TILE_ROWS));
        let min_log2_tiles = min_cols_log2.max(tile_log2(MAX_TILE_AREA >> 12, sb_rows * sb_cols));
        let wanted_log2 = tile_log2(1, wanted.max(1) as u32);
        // Columns first: they share the rows of superblocks above.
        let cols_log2 = wanted_log2.clamp(min_cols_log2, max_cols_log2);
        let min_rows_log2 = min_log2_tiles.saturating_sub(cols_log2);
        let rows_log2 = wanted_log2
            .saturating_sub(cols_log2)
            .clamp(min_rows_log2, max_rows_log2.max(min_rows_log2));
        let starts = |sbs: u32, log2: u32, end: usize| -> Vec<usize> {
            let size = (sbs + (1 << log2) - 1) >> log2;
            let mut v: Vec<usize> = (0..sbs)
                .step_by(size as usize)
                .map(|sb| (sb << 4) as usize)
                .collect();
            v.push(end);
            v
        };
        Self {
            min_cols_log2,
            max_cols_log2,
            min_rows_log2,
            max_rows_log2,
            cols_log2,
            rows_log2,
            col_starts: starts(sb_cols, cols_log2, mi_cols),
            row_starts: starts(sb_rows, rows_log2, mi_rows),
        }
    }

    /// Number of tiles, in raster order.
    pub(crate) fn count(&self) -> usize {
        (self.col_starts.len() - 1) * (self.row_starts.len() - 1)
    }

    fn write(&self, w: &mut BitWriter) {
        w.bit(true); // uniform_tile_spacing_flag
        for (min, max, log2) in [
            (self.min_cols_log2, self.max_cols_log2, self.cols_log2),
            (self.min_rows_log2, self.max_rows_log2, self.rows_log2),
        ] {
            for _ in min..log2 {
                w.bit(true);
            }
            if log2 < max {
                w.bit(false);
            }
        }
        if self.cols_log2 + self.rows_log2 > 0 {
            w.f(self.cols_log2 + self.rows_log2, 0); // context_update_tile_id
            w.f(2, 3); // tile_size_bytes_minus_1
        }
    }
}

/// The frame-level coding choices.
#[derive(Debug, Clone)]
pub(crate) struct FrameParams {
    pub(crate) base_q_idx: u8,
    /// `loop_filter_level[0..4]`.
    pub(crate) loop_filter: [u8; 4],
    pub(crate) loop_filter_sharpness: u8,
    pub(crate) tx_mode_select: bool,
    pub(crate) reduced_tx_set: bool,
}

/// `frame_obu()`: the frame header of a key frame, then its tiles in one tile group.
pub(crate) fn frame_obu(
    seq: &Sequence,
    tiling: &Tiling,
    params: &FrameParams,
    tiles: &[Vec<u8>],
) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.bit(false); // disable_cdf_update
    w.bit(false); // allow_screen_content_tools
    w.bit(false); // render_and_frame_size_different
    tiling.write(&mut w);
    // quantization_params()
    w.f(8, u32::from(params.base_q_idx));
    w.bit(false); // DeltaQYDc
    if !seq.monochrome {
        w.bit(false); // DeltaQUDc
        w.bit(false); // DeltaQUAc
    }
    w.bit(false); // using_qmatrix
    w.bit(false); // segmentation_enabled
    if params.base_q_idx > 0 {
        w.bit(false); // delta_q_present
    }
    let coded_lossless = params.base_q_idx == 0;
    if !coded_lossless {
        // loop_filter_params()
        let lf = params.loop_filter;
        w.f(6, u32::from(lf[0]));
        w.f(6, u32::from(lf[1]));
        if !seq.monochrome && (lf[0] != 0 || lf[1] != 0) {
            w.f(6, u32::from(lf[2]));
            w.f(6, u32::from(lf[3]));
        }
        w.f(3, u32::from(params.loop_filter_sharpness));
        w.bit(false); // loop_filter_delta_enabled
        w.bit(params.tx_mode_select);
    }
    w.bit(params.reduced_tx_set);
    w.byte_align();
    // tile_group_obu()
    if tiles.len() > 1 {
        w.bit(false); // tile_start_and_end_present_flag
        w.byte_align();
    }
    let mut payload = w.into_bytes();
    for (i, tile) in tiles.iter().enumerate() {
        if i + 1 < tiles.len() {
            payload.extend_from_slice(&(tile.len() as u32 - 1).to_le_bytes());
        }
        payload.extend_from_slice(tile);
    }
    obu(OBU_FRAME, &payload)
}

/// `seq_level_idx` of the smallest level whose picture size limits allow `width × height`, 31
/// (no limit) when none does.
pub(crate) fn level_idx(width: u32, height: u32) -> u8 {
    // (seq_level_idx, MaxPicSize, MaxHSize, MaxVSize) of levels 2.0 to 6.3 (Annex A.3).
    const LEVELS: [(u8, u64, u32, u32); 6] = [
        (0, 147_456, 2048, 1152),
        (1, 278_784, 2816, 1584),
        (4, 665_856, 4352, 2448),
        (5, 1_065_024, 5504, 3096),
        (8, 2_359_296, 6144, 3456),
        (12, 8_912_896, 8192, 4352),
    ];
    const LEVEL_6: (u8, u64, u32, u32) = (16, 35_651_584, 16384, 8704);
    LEVELS
        .iter()
        .chain([LEVEL_6].iter())
        .find(|&&(_, area, w, h)| {
            u64::from(width) * u64::from(height) <= area && width <= w && height <= h
        })
        .map_or(31, |l| l.0)
}
