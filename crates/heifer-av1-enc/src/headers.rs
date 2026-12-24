//! Sequence header and frame header OBUs (AV1 §5.5 and §5.9) of a still picture: a reduced still
//! picture header, then one key frame whose `OBU_FRAME` carries its tiles.

use crate::bits::{BitWriter, obu};

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_FRAME_HEADER: u8 = 3;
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
    pub(crate) still_picture: bool,
    pub(crate) enable_filter_intra: bool,
    pub(crate) enable_intra_edge_filter: bool,
    pub(crate) enable_cdef: bool,
    pub(crate) enable_restoration: bool,
    pub(crate) enable_jnt_comp: bool,
}

impl Sequence {
    /// `sequence_header_obu()`, either `reduced_still_picture_header` or general non-still.
    pub(crate) fn obu(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.f(3, u32::from(self.profile));
        w.bit(self.still_picture);
        w.bit(self.still_picture); // reduced_still_picture_header
        if self.still_picture {
            w.f(5, u32::from(self.level_idx));
        } else {
            w.bit(false); // timing_info_present_flag
            w.bit(false); // initial_display_delay_present_flag
            w.f(5, 0); // operating_points_cnt_minus_1 = 0
            w.f(12, 0); // operating_point_idc[0]
            w.f(5, u32::from(self.level_idx)); // seq_level_idx[0]
            if self.level_idx > 7 {
                w.bit(false); // seq_tier[0]
            }
        }
        let bits = |v: u32| (32 - v.leading_zeros()).max(1);
        let (wb, hb) = (bits(self.width - 1), bits(self.height - 1));
        w.f(4, wb - 1);
        w.f(4, hb - 1);
        w.f(wb, self.width - 1);
        w.f(hb, self.height - 1);
        if !self.still_picture {
            w.bit(false); // frame_id_numbers_present_flag
        }
        w.bit(false); // use_128x128_superblock
        w.bit(self.enable_filter_intra);
        w.bit(self.enable_intra_edge_filter);
        if !self.still_picture {
            w.bit(false); // enable_interintra_compound
            w.bit(false); // enable_masked_compound
            w.bit(false); // enable_warped_motion
            w.bit(false); // enable_dual_filter
            w.bit(true); // enable_order_hint
            w.bit(self.enable_jnt_comp); // enable_jnt_comp
            w.bit(false); // enable_ref_frame_mvs
            w.bit(true); // seq_choose_screen_content_tools
            w.bit(true); // seq_choose_integer_mv
            w.f(3, 6); // order_hint_bits_minus_1 = 6 (7-bit order hints)
        }
        w.bit(false); // enable_superres
        w.bit(self.enable_cdef);
        w.bit(self.enable_restoration);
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

/// CDEF filter strengths (`cdef_params()`, AV1 §5.9.19).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CdefParams {
    pub(crate) damping: u8,
    pub(crate) bits: u8,
    pub(crate) y_pri: [u8; 8],
    pub(crate) y_sec: [u8; 8],
    pub(crate) uv_pri: [u8; 8],
    pub(crate) uv_sec: [u8; 8],
}

/// Loop restoration header configuration (`lr_params()`, AV1 §5.9.20).
#[derive(Debug, Clone, Copy)]
pub(crate) struct LrParams {
    /// Remap_Lr_Type per plane: 0 = None, 1 = Switchable, 2 = Wiener, 3 = Sgrproj.
    pub(crate) types: [u8; 3],
    /// `0` = 64, `1` = 128, `2` = 256 (for 64×64 superblocks).
    pub(crate) luma_shift: u8,
    pub(crate) uv_shift: bool,
}

impl LrParams {
    pub(crate) fn unit_size(&self, plane: usize, sub_x: bool, sub_y: bool) -> u16 {
        let luma = 256u16 >> (2 - self.luma_shift.min(2));
        if plane == 0 {
            luma
        } else if sub_x && sub_y && self.uv_shift {
            luma >> 1
        } else {
            luma
        }
    }
}

/// `get_relative_dist()` for `order_hint_bits = 7` (wraps modulo 128).
pub(crate) fn relative_dist_7(a: u8, b: u8) -> i32 {
    let diff = i32::from(a & 0x7F) - i32::from(b & 0x7F);
    (diff & 63) - (diff & 64)
}

/// Computes `SkipModeFrame` (`1..=7`) for `ref_order_hints` and `order_hint`, mirroring
/// `heifer_av1_dec::frame::skip_mode_frames`.
pub(crate) fn skip_mode_frames(ref_order_hints: &[u8; 8], order_hint: u8) -> Option<[i8; 2]> {
    let hint = |i: usize| ref_order_hints[i + 1];
    let (mut forward, mut backward): (Option<usize>, Option<usize>) = (None, None);
    for i in 0..7 {
        let d = relative_dist_7(hint(i), order_hint);
        if d < 0 {
            if forward.is_none_or(|f| relative_dist_7(hint(i), hint(f)) > 0) {
                forward = Some(i);
            }
        } else if d > 0 && backward.is_none_or(|b| relative_dist_7(hint(i), hint(b)) < 0) {
            backward = Some(i);
        }
    }
    let forward = forward?;
    let other = match backward {
        Some(b) => b,
        None => {
            let mut second: Option<usize> = None;
            for i in 0..7 {
                if relative_dist_7(hint(i), hint(forward)) < 0
                    && second.is_none_or(|s| relative_dist_7(hint(i), hint(s)) > 0)
                {
                    second = Some(i);
                }
            }
            second?
        }
    };
    Some([1 + forward.min(other) as i8, 1 + forward.max(other) as i8])
}

/// The frame-level coding choices.
#[derive(Debug, Clone)]
pub(crate) struct FrameParams {
    pub(crate) is_inter_frame: bool,
    pub(crate) show_frame: bool,
    /// `allow_screen_content_tools`, for intra frames only.
    pub(crate) screen_content: bool,
    /// `allow_intrabc`, without filters.
    pub(crate) block_copy: bool,
    pub(crate) order_hint: u8,
    pub(crate) primary_ref_frame: u8,
    pub(crate) disable_frame_end_update_cdf: bool,
    pub(crate) refresh_frame_flags: u8,
    pub(crate) ref_frame_idx: [u8; 7],
    /// Reference order hints indexed by AV1 reference frame `1..=7` (`LAST..=ALTREF`).
    pub(crate) ref_order_hints: [u8; 8],
    pub(crate) reference_select: bool,
    pub(crate) skip_mode_present: bool,
    pub(crate) base_q_idx: u8,
    pub(crate) qmatrix: Option<[u8; 2]>,
    pub(crate) seg_q_deltas: Option<[i8; 8]>,
    /// `loop_filter_level[0..4]`.
    pub(crate) loop_filter: [u8; 4],
    pub(crate) loop_filter_sharpness: u8,
    pub(crate) cdef: Option<CdefParams>,
    pub(crate) restoration: Option<LrParams>,
    pub(crate) tx_mode_select: bool,
    pub(crate) reduced_tx_set: bool,
}

/// `show_existing_frame` `OBU_FRAME_HEADER` displaying the decoded frame in DPB `slot_idx`.
pub(crate) fn show_existing_frame_obu(slot_idx: u8) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.bit(true); // show_existing_frame = true
    w.f(3, u32::from(slot_idx & 7)); // frame_to_show_map_idx
    w.trailing_bits();
    obu(OBU_FRAME_HEADER, &w.into_bytes())
}

/// `frame_obu()`: the frame header of a key or inter frame, then its tiles in one tile group.
pub(crate) fn frame_obu(
    seq: &Sequence,
    tiling: &Tiling,
    params: &FrameParams,
    tiles: &[Vec<u8>],
) -> Vec<u8> {
    let inter = !seq.still_picture && params.is_inter_frame;
    let shown_key = !inter && params.show_frame;
    let mut w = BitWriter::new();
    if !seq.still_picture {
        w.bit(false); // show_existing_frame
        w.f(2, u32::from(inter)); // frame_type: KEY_FRAME (0) or INTER_FRAME (1)
        w.bit(params.show_frame);
        if !params.show_frame {
            w.bit(true); // showable_frame
        }
        if !shown_key {
            w.bit(false); // error_resilient_mode
        }
        // For KEY_FRAME with show_frame == true, error_resilient_mode is implicitly true.
    }
    w.bit(false); // disable_cdf_update
    w.bit(params.screen_content); // allow_screen_content_tools
    if params.screen_content {
        w.bit(true); // force_integer_mv
    }
    if !seq.still_picture {
        w.bit(false); // frame_size_override_flag
        w.f(7, u32::from(params.order_hint & 0x7F));
    }
    if inter {
        w.f(3, u32::from(params.primary_ref_frame.min(7)));
    }
    if !seq.still_picture && !shown_key {
        w.f(8, u32::from(params.refresh_frame_flags));
    }
    if inter {
        w.bit(false); // frame_refs_short_signaling
        for &idx in &params.ref_frame_idx {
            w.f(3, u32::from(idx & 7));
        }
    }
    w.bit(false); // render_and_frame_size_different
    if params.screen_content {
        w.bit(params.block_copy); // allow_intrabc
    }
    if inter {
        w.bit(false); // allow_high_precision_mv = false (quarter-pel even MVs)
        w.bit(false); // is_filter_switchable = false
        w.f(2, 0); // interpolation_filter = EIGHTTAP_REGULAR
        w.bit(false); // is_motion_mode_switchable = false (SIMPLE only)
    }
    if !seq.still_picture {
        w.bit(params.disable_frame_end_update_cdf);
    }
    tiling.write(&mut w);
    // quantization_params()
    w.f(8, u32::from(params.base_q_idx));
    w.bit(false); // DeltaQYDc
    if !seq.monochrome {
        w.bit(false); // DeltaQUDc
        w.bit(false); // DeltaQUAc
    }
    if let Some([qy, quv]) = params.qmatrix {
        w.bit(true); // using_qmatrix
        w.f(4, u32::from(qy));
        w.f(4, u32::from(quv));
    } else {
        w.bit(false); // using_qmatrix
    }
    if let Some(deltas) = params.seg_q_deltas {
        w.bit(true); // segmentation_enabled (key/intra-only: update_map & update_data inferred)
        for &d in &deltas {
            w.bit(true); // SEG_LVL_ALT_Q enabled
            w.f(9, (i32::from(d) as u32) & 0x1FF); // su(9)
            w.f(7, 0); // remaining 7 features disabled
        }
    } else {
        w.bit(false); // segmentation_enabled
    }
    if params.base_q_idx > 0 {
        w.bit(false); // delta_q_present
    }
    let coded_lossless = params.base_q_idx == 0;
    if !coded_lossless {
        if !params.block_copy {
            write_filters(&mut w, seq, params);
        }
        w.bit(params.tx_mode_select);
    }
    if inter {
        w.bit(params.reference_select);
        if params.reference_select
            && skip_mode_frames(&params.ref_order_hints, params.order_hint).is_some()
        {
            w.bit(params.skip_mode_present);
        }
    }
    w.bit(params.reduced_tx_set);
    if inter {
        // global_motion_params(): is_global = 0 (IDENTITY) for slots 1..=7
        for _ in 1..8 {
            w.bit(false);
        }
    }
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

/// `loop_filter_params()`, `cdef_params()` and `lr_params()`.
fn write_filters(w: &mut BitWriter, seq: &Sequence, params: &FrameParams) {
    let lf = params.loop_filter;
    w.f(6, u32::from(lf[0]));
    w.f(6, u32::from(lf[1]));
    if !seq.monochrome && (lf[0] != 0 || lf[1] != 0) {
        w.f(6, u32::from(lf[2]));
        w.f(6, u32::from(lf[3]));
    }
    w.f(3, u32::from(params.loop_filter_sharpness));
    w.bit(false); // loop_filter_delta_enabled

    // cdef_params()
    if seq.enable_cdef {
        let cdef = params.cdef.expect("cdef enabled in sequence header");
        w.f(2, u32::from(cdef.damping - 3));
        w.f(2, u32::from(cdef.bits));
        let encode_sec = |s: u8| if s >= 4 { 3 } else { u32::from(s) };
        for i in 0..1usize << cdef.bits {
            w.f(4, u32::from(cdef.y_pri[i]));
            w.f(2, encode_sec(cdef.y_sec[i]));
            if !seq.monochrome {
                w.f(4, u32::from(cdef.uv_pri[i]));
                w.f(2, encode_sec(cdef.uv_sec[i]));
            }
        }
    }

    // lr_params()
    if seq.enable_restoration {
        let lr = params
            .restoration
            .expect("restoration enabled in sequence header");
        let num_planes = if seq.monochrome { 1 } else { 3 };
        for &t in &lr.types[..num_planes] {
            w.f(2, u32::from(t));
        }
        let uses_lr = lr.types[..num_planes].iter().any(|&t| t != 0);
        if uses_lr {
            if lr.luma_shift == 0 {
                w.bit(false);
            } else {
                w.bit(true);
                w.bit(lr.luma_shift > 1);
            }
            let uses_chroma_lr = !seq.monochrome && lr.types[1..].iter().any(|&t| t != 0);
            if seq.sub_x && seq.sub_y && uses_chroma_lr {
                w.bit(lr.uv_shift);
            }
        }
    }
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
