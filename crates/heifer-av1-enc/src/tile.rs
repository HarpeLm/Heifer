//! Tile encoding: adaptive RDO partitioning, intra modes (including CfL & filter intra),
//! transform size/type selection, and entropy coding (AV1 §5.11).
//!
//! Stage 1 (`TileEncoder::analyze`) selects partitions, intra modes, transforms and levels while
//! reconstructing into the frame's planes and recording `TileDecisions`.
//! Stage 3 (`emit_tile`) writes the final tile bitstream from `TileDecisions` plus the frame-level
//! CDEF and loop-restoration parameters chosen in Stage 2.

use std::sync::{Arc, OnceLock};

use heifer_av1_dec::cdf_tables::Cdfs;
use heifer_av1_dec::predict::{self, DC_PRED, IntraBlock, Plane, Sample, Scratch};
use heifer_av1_dec::spec_tables::{
    AC_QLOOKUP, ADJUSTED_TX_SIZE, COEFF_BASE_CTX_OFFSET, COEFF_BASE_POS_CTX_OFFSET, DC_QLOOKUP,
    DEFAULT_SCAN_4X4, DEFAULT_SCAN_4X8, DEFAULT_SCAN_4X16, DEFAULT_SCAN_8X4, DEFAULT_SCAN_8X8,
    DEFAULT_SCAN_8X16, DEFAULT_SCAN_8X32, DEFAULT_SCAN_16X4, DEFAULT_SCAN_16X8, DEFAULT_SCAN_16X16,
    DEFAULT_SCAN_16X32, DEFAULT_SCAN_32X8, DEFAULT_SCAN_32X16, DEFAULT_SCAN_32X32,
    FILTER_INTRA_MODE_TO_INTRA_DIR, INTRA_MODE_CONTEXT, MAX_TX_DEPTH, MAX_TX_SIZE_RECT,
    MCOL_SCAN_4X4, MCOL_SCAN_4X8, MCOL_SCAN_4X16, MCOL_SCAN_8X4, MCOL_SCAN_8X8, MCOL_SCAN_8X16,
    MCOL_SCAN_16X4, MCOL_SCAN_16X8, MCOL_SCAN_16X16, MI_HEIGHT_LOG2, MI_WIDTH_LOG2, MODE_TO_TXFM,
    MROW_SCAN_4X4, MROW_SCAN_4X8, MROW_SCAN_4X16, MROW_SCAN_8X4, MROW_SCAN_8X8, MROW_SCAN_8X16,
    MROW_SCAN_16X4, MROW_SCAN_16X8, MROW_SCAN_16X16, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE,
    PARTITION_SUBSIZE, QM_OFFSET, QUANTIZER_MATRIX, SIZE_GROUP, SPLIT_TX_SIZE, SUBSAMPLED_SIZE,
    TRANSFORM_ROW_SHIFT, TX_HEIGHT, TX_HEIGHT_LOG2, TX_SIZE_SQR, TX_SIZE_SQR_UP,
    TX_TYPE_IN_SET_INTER, TX_TYPE_IN_SET_INTRA, TX_TYPE_INTER_INV_SET1, TX_TYPE_INTER_INV_SET2,
    TX_TYPE_INTER_INV_SET3, TX_TYPE_INTRA_INV_SET1, TX_TYPE_INTRA_INV_SET2, TX_WIDTH,
    TX_WIDTH_LOG2,
};
use heifer_av1_dec::transform::{DCT_DCT, IDTX, inverse_2d_into};

use crate::encoder::SpeedPreset;
use crate::filters::LrUnit;
use crate::headers::LrParams;
use crate::inter::{
    self, GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME, MiGrid, MvStack, NEAR_NEARMV, NEAR_NEWMV,
    NEAREST_NEARESTMV, NEAREST_NEWMV, NEARESTMV, NEARMV, NEW_NEARESTMV, NEW_NEARMV, NEW_NEWMV,
    NEWMV, NONE, REF_UNWRITTEN, RefBuffer,
};
use crate::intrabc::{self, Place, Repeats};
use crate::palette::{Colors, Neighbours, Palette};
use crate::symbol::SymbolEncoder;
use crate::transform::{Forward, fwht4x4};

pub(crate) const BLOCK_4X4: usize = 0;
pub(crate) const BLOCK_8X8: usize = 3;
pub(crate) const BLOCK_16X16: usize = 6;
pub(crate) const BLOCK_32X32: usize = 9;
pub(crate) const BLOCK_64X64: usize = 12;
const BLOCK_INVALID: u8 = 22;

const PARTITION_NONE: usize = 0;
const PARTITION_HORZ: usize = 1;
const PARTITION_VERT: usize = 2;
const PARTITION_SPLIT: usize = 3;
const PARTITION_HORZ_A: usize = 4;
const PARTITION_HORZ_B: usize = 5;
const PARTITION_VERT_A: usize = 6;
const PARTITION_VERT_B: usize = 7;
const PARTITION_HORZ_4: usize = 8;
const PARTITION_VERT_4: usize = 9;

const UV_CFL_PRED: u8 = 13;

const SMOOTH_PRED: u8 = 9;
const SMOOTH_V_PRED: u8 = 10;
const SMOOTH_H_PRED: u8 = 11;

const TX_16X32: usize = 9;
const TX_32X16: usize = 10;
const TX_16X64: usize = 17;
const TX_64X16: usize = 18;

const TX_CLASS_2D: usize = 0;
const TX_CLASS_HORIZ: usize = 1;
const TX_CLASS_VERT: usize = 2;

const FAST_Y_MODES: &[u8] = &[0, 1, 2, 3, 4, 9, 12];
const ALL_Y_MODES: &[u8] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
const ALL_UV_MODES: &[u8] = &[0, 1, 2, 3, 4, 9, 10, 11, 12];

/// Frame-wide encoding parameters used during tile analysis and emission.
pub(crate) struct FrameState<S: Sample = u16> {
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) mi_stride: usize,
    pub(crate) mi_row0: usize,
    pub(crate) mi_col0: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    pub(crate) num_planes: usize,
    pub(crate) bit_depth: u32,
    pub(crate) base_q_idx: u8,
    pub(crate) qmatrix: Option<[u8; 2]>,
    pub(crate) seg_q_deltas: Option<[i8; 8]>,
    pub(crate) seg_map: Arc<[u8]>,
    pub(crate) seg_map_stride: usize,
    pub(crate) tx_mode_select: bool,
    pub(crate) reduced_tx_set: bool,
    pub(crate) edge_filter: bool,
    pub(crate) filter_intra: bool,
    /// `allow_screen_content_tools`: blocks may have palettes.
    pub(crate) screen_content: bool,
    /// `allow_intrabc`, with what blocks may copy.
    pub(crate) repeats: Option<Arc<Repeats>>,
    pub(crate) speed: SpeedPreset,
    /// Try every transform type on luma intra blocks.
    pub(crate) every_tx_type: bool,
    pub(crate) is_inter_frame: bool,
    pub(crate) reference_select: bool,
    pub(crate) skip_mode_frames: Option<[i8; 2]>,
    pub(crate) enable_jnt_comp: bool,
    pub(crate) order_hint: u8,
    pub(crate) ref_order_hints: [u8; 8],
    pub(crate) ref_frame_sign_bias: [bool; 8],
    pub(crate) ref_frames_buf: [Option<Arc<RefBuffer>>; 8],
    pub(crate) active_single_refs: Vec<i8>,
    pub(crate) active_comp_pairs: Vec<[i8; 2]>,
    pub(crate) global_mv_hints: [[i32; 2]; 8],
    /// The source picture, padded like `planes` by repeating its last column and row.
    pub(crate) source: Arc<[Plane<S>]>,
    /// The reconstruction.
    pub(crate) planes: Vec<Plane<S>>,
    pub(crate) mi_sizes: Vec<u8>,
    pub(crate) y_modes: Vec<u8>,
    pub(crate) uv_modes: Vec<u8>,
    pub(crate) skips: Vec<bool>,
    pub(crate) skip_modes: Vec<bool>,
    pub(crate) is_inters: Vec<bool>,
    pub(crate) ref_frames: Vec<[i8; 2]>,
    pub(crate) mvs: Vec<[[i32; 2]; 2]>,
    pub(crate) compound_idxs: Vec<u8>,
    pub(crate) tx_sizes: Vec<u8>,
    pub(crate) tx_types: Vec<u8>,
    pub(crate) lf_tx_sizes: [Vec<u8>; 3],
}

impl<S: Sample> FrameState<S> {
    /// Whether blocks may have motion vectors.
    pub(crate) fn has_vectors(&self) -> bool {
        self.is_inter_frame || self.repeats.is_some()
    }

    pub(crate) fn mi(&self, row: usize, col: usize) -> usize {
        (row - self.mi_row0) * self.mi_stride + col - self.mi_col0
    }

    pub(crate) fn lf_mi(&self, plane: usize, row_sub: usize, col_sub: usize) -> usize {
        let (sx, sy) = self.sub(plane);
        (row_sub - (self.mi_row0 >> sy)) * self.mi_stride + col_sub - (self.mi_col0 >> sx)
    }

    fn seg_for(&self, r: usize, c: usize) -> u8 {
        if self.seg_q_deltas.is_none() || self.seg_map_stride == 0 {
            return 0;
        }
        self.seg_map[(r >> 2) * self.seg_map_stride + (c >> 2)]
    }

    fn sub(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }
}

/// Lightweight per-tile MI state used during parallel Stage 3 entropy emission.
pub(crate) struct EmitState {
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) mi_stride: usize,
    pub(crate) mi_row0: usize,
    pub(crate) mi_col0: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    pub(crate) num_planes: usize,
    pub(crate) base_q_idx: u8,
    pub(crate) seg_q_deltas: Option<[i8; 8]>,
    pub(crate) segment_ids: Vec<u8>,
    pub(crate) tx_mode_select: bool,
    pub(crate) reduced_tx_set: bool,
    pub(crate) bit_depth: u32,
    pub(crate) filter_intra: bool,
    pub(crate) screen_content: bool,
    /// `allow_intrabc`.
    pub(crate) block_copy: bool,
    pub(crate) is_inter_frame: bool,
    pub(crate) reference_select: bool,
    pub(crate) skip_mode_frames: Option<[i8; 2]>,
    pub(crate) enable_jnt_comp: bool,
    pub(crate) order_hint: u8,
    pub(crate) ref_order_hints: [u8; 8],
    pub(crate) ref_frame_sign_bias: [bool; 8],
    pub(crate) mi_sizes: Vec<u8>,
    pub(crate) y_modes: Vec<u8>,
    pub(crate) uv_modes: Vec<u8>,
    pub(crate) skips: Vec<bool>,
    pub(crate) skip_modes: Vec<bool>,
    pub(crate) is_inters: Vec<bool>,
    pub(crate) ref_frames: Vec<[i8; 2]>,
    pub(crate) mvs: Vec<[[i32; 2]; 2]>,
    pub(crate) compound_idxs: Vec<u8>,
    pub(crate) tx_sizes: Vec<u8>,
}

impl EmitState {
    /// Whether blocks may have motion vectors.
    fn has_vectors(&self) -> bool {
        self.is_inter_frame || self.block_copy
    }

    pub(crate) fn for_tile<S: Sample>(
        f: &FrameState<S>,
        row_start: usize,
        row_end: usize,
        col_start: usize,
        col_end: usize,
    ) -> Self {
        let mi_stride = (col_end - col_start).next_multiple_of(32);
        let rows = (row_end - row_start).next_multiple_of(32);
        let len = mi_stride * rows;
        Self {
            mi_rows: f.mi_rows,
            mi_cols: f.mi_cols,
            mi_stride,
            mi_row0: row_start,
            mi_col0: col_start,
            width: f.width,
            height: f.height,
            sub_x: f.sub_x,
            sub_y: f.sub_y,
            num_planes: f.num_planes,
            base_q_idx: f.base_q_idx,
            seg_q_deltas: f.seg_q_deltas,
            segment_ids: if f.seg_q_deltas.is_some() {
                vec![0; len]
            } else {
                Vec::new()
            },
            tx_mode_select: f.tx_mode_select,
            reduced_tx_set: f.reduced_tx_set,
            bit_depth: f.bit_depth,
            filter_intra: f.filter_intra,
            screen_content: f.screen_content,
            block_copy: f.repeats.is_some(),
            is_inter_frame: f.is_inter_frame,
            reference_select: f.reference_select,
            skip_mode_frames: f.skip_mode_frames,
            enable_jnt_comp: f.enable_jnt_comp,
            order_hint: f.order_hint,
            ref_order_hints: f.ref_order_hints,
            ref_frame_sign_bias: f.ref_frame_sign_bias,
            mi_sizes: vec![0; len],
            y_modes: vec![0; len],
            uv_modes: vec![0; len],
            skips: vec![false; len],
            skip_modes: vec![false; if f.is_inter_frame { len } else { 0 }],
            is_inters: vec![false; if f.has_vectors() { len } else { 0 }],
            ref_frames: vec![[REF_UNWRITTEN, NONE]; if f.has_vectors() { len } else { 0 }],
            mvs: vec![[[0; 2]; 2]; if f.has_vectors() { len } else { 0 }],
            compound_idxs: vec![1; if f.enable_jnt_comp { len } else { 0 }],
            tx_sizes: vec![0; len],
        }
    }

    fn mi(&self, row: usize, col: usize) -> usize {
        (row - self.mi_row0) * self.mi_stride + col - self.mi_col0
    }

    fn sub(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }
}

/// The block currently being analysed.
#[derive(Default, Clone)]
struct Block {
    row: usize,
    col: usize,
    size: usize,
    bw4: usize,
    bh4: usize,
    has_chroma: bool,
    avail_u: bool,
    avail_l: bool,
    avail_u_chroma: bool,
    avail_l_chroma: bool,
    is_inter: bool,
    segment_id: u8,
    y_mode: u8,
    angle_delta_y: i32,
    uv_mode: u8,
    cfl_alpha_u: i32,
    cfl_alpha_v: i32,
    angle_delta_uv: i32,
    filter_intra_mode: Option<u8>,
    /// For Y, then for U and V.
    palettes: [Option<Arc<Palette>>; 2],
    tx_size: usize,
    tx_depth: usize,
    max_luma_w: usize,
    max_luma_h: usize,
}

/// A transform block whose levels are chosen, ready to be written in Stage 3.
#[derive(Clone)]
pub(crate) struct TxBlock {
    plane: usize,
    start_x: usize,
    start_y: usize,
    tx: usize,
    tx_type: u8,
    eob: usize,
    /// Signed levels, `min(w, 32)` by `min(h, 32)`, row by row.
    levels: Vec<i32>,
}

/// Decisions for one leaf prediction block.
#[derive(Clone, Default)]
pub(crate) struct BlockDecision {
    row: usize,
    col: usize,
    size: usize,
    bw4: usize,
    bh4: usize,
    has_chroma: bool,
    avail_u: bool,
    avail_l: bool,
    is_inter: bool,
    ref_frame: [i8; 2],
    ref_mv_idx: usize,
    mvs: [[i32; 2]; 2],
    y_mode: u8,
    angle_delta_y: i32,
    uv_mode: u8,
    cfl_alpha_u: i32,
    cfl_alpha_v: i32,
    angle_delta_uv: i32,
    filter_intra_mode: Option<u8>,
    palettes: [Option<Arc<Palette>>; 2],
    tx_size: usize,
    tx_depth: usize,
    txbs: Vec<TxBlock>,
    skip: bool,
    skip_mode: bool,
    comp_idx: u8,
    segment_id: u8,
    luma_mse: f64,
}

/// Partition tree node chosen for a block inside a 64×64 superblock.
#[derive(Clone)]
pub(crate) enum PartitionNode {
    Leaf(Box<BlockDecision>),
    Branch {
        r: usize,
        c: usize,
        bsize: usize,
        partition: usize,
        write_symbol: bool,
        has_rows: bool,
        has_cols: bool,
        children: Vec<PartitionNode>,
    },
}

/// All superblock partition trees analyzed for one tile (output of Stage 1).
pub(crate) struct AnalyzedTile {
    pub(crate) row_start: usize,
    pub(crate) row_end: usize,
    pub(crate) col_start: usize,
    pub(crate) col_end: usize,
    pub(crate) superblocks: Vec<(usize, usize, PartitionNode)>,
}

/// Saved local state for restoring before evaluating another candidate partition/block.
struct RegionSnapshot<S: Sample> {
    planes: [Vec<S>; 3],
    mi_sizes: Vec<u8>,
    y_modes: Vec<u8>,
    uv_modes: Vec<u8>,
    skips: Vec<bool>,
    is_inters: Vec<bool>,
    ref_frames: Vec<[i8; 2]>,
    mvs: Vec<[[i32; 2]; 2]>,
    tx_sizes: Vec<u8>,
    lf_tx_sizes: [Vec<u8>; 3],
    above_level: [Vec<u8>; 3],
    above_dc: [Vec<u8>; 3],
    left_level: [Vec<u8>; 3],
    left_dc: [Vec<u8>; 3],
    palettes: Neighbours,
    block_decoded: [[[bool; 34]; 34]; 3],
}

/// Boxed: a snapshot has some 20 vectors, and moves between blocks and `snap_pool` all the time.
type Snapshot<S> = Box<RegionSnapshot<S>>;

impl<S: Sample> Default for RegionSnapshot<S> {
    fn default() -> Self {
        Self {
            planes: Default::default(),
            mi_sizes: Vec::new(),
            y_modes: Vec::new(),
            uv_modes: Vec::new(),
            skips: Vec::new(),
            is_inters: Vec::new(),
            ref_frames: Vec::new(),
            mvs: Vec::new(),
            tx_sizes: Vec::new(),
            lf_tx_sizes: Default::default(),
            above_level: Default::default(),
            above_dc: Default::default(),
            left_level: Default::default(),
            left_dc: Default::default(),
            palettes: Neighbours::default(),
            block_decoded: [[[false; 34]; 34]; 3],
        }
    }
}

/// The bits of the symbols of coefficients, with the CDFs of the current superblock.
struct TrellisCosts {
    base: [[f64; 4]; 42],
    /// `coeff_br` for each level from 3 to 15.
    high: [[f64; 16]; 21],
    base_eob: [[f64; 3]; 4],
    extra: [[f64; 2]; 9],
}

impl TrellisCosts {
    fn new(cdf: &Cdfs, tx_ctx: usize, ptype: usize) -> Self {
        fn costs<const N: usize>(cdf: &[u16]) -> [f64; N] {
            std::array::from_fn(|s| sym_bits(cdf, s))
        }

        Self {
            base: cdf.coeff_base[tx_ctx][ptype].map(|c| costs(&c.unpacked())),
            high: cdf.coeff_br[tx_ctx.min(3)][ptype].map(|c| {
                let br: [f64; 4] = costs(&c.unpacked());
                // Each symbol of 3 says that another follows, up to 4.
                std::array::from_fn(|level| match level.wrapping_sub(3) {
                    rest @ 0..12 => (rest / 3) as f64 * br[3] + br[rest % 3],
                    12 => 4.0 * br[3],
                    _ => 0.0,
                })
            }),
            base_eob: cdf.coeff_base_eob[tx_ctx][ptype].map(|c| costs(&c)),
            extra: cdf.eob_extra[tx_ctx][ptype].map(|c| costs(&c)),
        }
    }

    /// The bits of `coeff_br` and of the escape code for `level`, over 2.
    #[inline]
    fn high(&self, ctx: usize, level: u32) -> f64 {
        let mut bits = self.high[ctx][level.min(15) as usize];
        if level > 14 {
            bits += f64::from(2 * (32 - (level - 14).leading_zeros()) - 1);
        }
        bits
    }
}

/// A coefficient in coding order.
struct Coeff {
    /// Its index in the coefficients.
    pos: u16,
    /// Its index in the levels already coded ([`Order::near`]).
    at: u16,
    /// What its place adds to the context of `coeff_base`, or [`FIXED`](Self::FIXED).
    base: u8,
    /// What its place adds to the context of `coeff_br`.
    br: u8,
}

impl Coeff {
    /// The context of `coeff_base` is 0, whatever the levels around.
    const FIXED: u8 = u8::MAX;
}

/// The coding order of a transform block, with what depends only on places.
struct Order {
    places: Vec<Coeff>,
    /// For each coefficient, 1 more than its index in `places`.
    rank: Vec<i32>,
    /// For each number of places, 1 more than the highest `pos` among them.
    reach: Vec<u16>,
    /// The offsets, in the levels already coded, of those that contexts look at: three for
    /// `coeff_base` and `coeff_br`, then two for `coeff_base` only.
    near: [usize; 5],
    /// 1 more than the highest of `near`.
    window: usize,
    /// The length of the rows of the levels already coded, 4 more than those of the block.
    stride: usize,
    /// The length of the levels already coded.
    coded: usize,
}

impl Order {
    /// The order of `tx` with `tx_type`.
    fn of(tx: usize, tx_type: u8) -> &'static Self {
        static ORDERS: [[OnceLock<Order>; 3]; 19] = [const { [const { OnceLock::new() }; 3] }; 19];
        let class = tx_class(tx_type);
        ORDERS[tx][class].get_or_init(|| Self::new(tx, class, scan(tx, tx_type)))
    }

    fn new(tx: usize, class: usize, scan: &[u16]) -> Self {
        let adjusted = usize::from(ADJUSTED_TX_SIZE[tx]);
        let (w, h) = (
            usize::from(TX_WIDTH[adjusted]),
            usize::from(TX_HEIGHT[adjusted]),
        );
        let stride = w + 4;
        let place = |&pos: &u16| {
            let (row, col) = (usize::from(pos) / w, usize::from(pos) % w);
            let (base, first) = match class {
                TX_CLASS_2D if pos == 0 => (Coeff::FIXED, true),
                TX_CLASS_2D => (
                    COEFF_BASE_CTX_OFFSET[tx][row.min(4)][col.min(4)],
                    row < 2 && col < 2,
                ),
                TX_CLASS_HORIZ => (COEFF_BASE_POS_CTX_OFFSET[col.min(2)], col == 0),
                _ => (COEFF_BASE_POS_CTX_OFFSET[row.min(2)], row == 0),
            };
            Coeff {
                pos,
                at: (row * stride + col) as u16,
                base,
                br: match (pos, first) {
                    (0, _) => 0,
                    (_, true) => 7,
                    _ => 14,
                },
            }
        };
        let mut rank = vec![0; scan.len()];
        let mut reach = vec![0];
        for (i, &pos) in scan.iter().enumerate() {
            rank[usize::from(pos)] = i as i32 + 1;
            reach.push(reach[i].max(pos + 1));
        }
        let near = match class {
            TX_CLASS_2D => [1, stride, stride + 1, 2, 2 * stride],
            TX_CLASS_HORIZ => [1, stride, 2, 3, 4],
            _ => [1, stride, 2 * stride, 3 * stride, 4 * stride],
        };
        Self {
            places: scan.iter().map(place).collect(),
            rank,
            reach,
            near,
            window: near.into_iter().max().unwrap_or(0) + 1,
            stride,
            coded: stride * (h + 4),
        }
    }

    /// 1 more than the index in `places` of the last of `levels` that is not 0.
    fn eob(&self, levels: &[i32]) -> usize {
        // Eight at a time, which the compiler makes vectors of.
        let (levels, ranks) = (levels.as_chunks::<8>().0, self.rank.as_chunks::<8>().0);
        let mut last = [0; 8];
        for (levels, ranks) in levels.iter().zip(ranks) {
            for i in 0..8 {
                last[i] = last[i].max(if levels[i] == 0 { 0 } else { ranks[i] });
            }
        }
        last.into_iter().max().unwrap_or(0) as usize
    }

    /// How `coded` holds a level: what `coeff_base` contexts add up in the low bits, and what
    /// `coeff_br` contexts add up in the high ones.
    fn packed(level: u32) -> u8 {
        (level.min(3) | level.min(15) << 4) as u8
    }

    /// The contexts of `coeff_base` and `coeff_br` at `place`, from the levels already coded.
    #[inline(always)]
    fn contexts(&self, place: &Coeff, coded: &[u8]) -> (usize, usize) {
        let at = usize::from(place.at);
        let around = &coded[at..][..self.window];
        let level = |k: usize| u32::from(around[self.near[k]]);
        let three = level(0) + level(1) + level(2);
        let base = if place.base == Coeff::FIXED {
            0
        } else {
            let sum = (three + level(3) + level(4)) & 15;
            usize::from(place.base) + sum.div_ceil(2).min(4) as usize
        };
        let br = usize::from(place.br) + (three >> 4).div_ceil(2).min(6) as usize;
        (base, br)
    }
}

/// The CDF of `eobPt` for a transform of size `tx`.
fn eob_pt_cdf(c: &Cdfs, tx: usize, ptype: usize, class: usize) -> &[u16] {
    let ctx = usize::from(class != TX_CLASS_2D);
    match TX_WIDTH_LOG2[tx].min(5) + TX_HEIGHT_LOG2[tx].min(5) {
        4 => &c.eob_pt_16[ptype][ctx],
        5 => &c.eob_pt_32[ptype][ctx],
        6 => &c.eob_pt_64[ptype][ctx],
        7 => &c.eob_pt_128[ptype][ctx],
        8 => &c.eob_pt_256[ptype][ctx],
        9 => &c.eob_pt_512[ptype],
        _ => &c.eob_pt_1024[ptype],
    }
}

/// `eobPt` of a last coefficient at `eob - 1`.
fn eob_pt(eob: usize) -> usize {
    if eob <= 2 {
        eob
    } else {
        (eob - 1).ilog2() as usize + 2
    }
}

/// The context of `coeff_base_eob` in a block of `area` coefficients.
fn eob_ctx(eob: usize, area: usize) -> usize {
    match eob - 1 {
        0 => 0,
        c if c <= area / 8 => 1,
        c if c <= area / 4 => 2,
        _ => 3,
    }
}

pub(crate) struct TileEncoder<'f, S: Sample = u16> {
    f: &'f mut FrameState<S>,
    cdf: Box<Cdfs>,
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
    above_level: [Vec<u8>; 3],
    above_dc: [Vec<u8>; 3],
    left_level: [Vec<u8>; 3],
    left_dc: [Vec<u8>; 3],
    palettes: Neighbours,
    /// `BlockDecoded`, offset by one so that index 0 is the spec's -1.
    block_decoded: [[[bool; 34]; 34]; 3],
    b: Block,
    scratch: Box<Scratch>,
    fwd: &'f mut Forward,
    lambda: f64,
    seg_lambdas: [f64; 8],
    q_step_sq: f64,
    resid_buf: Box<[i32; 4096]>,
    coeff_buf: Box<[i32; 1024]>,
    dequant_buf: Box<[i32; 1024]>,
    /// `coeff_buf` and `dequant_buf` of the two best transform types.
    kept: [[Box<[i32; 1024]>; 2]; 2],
    rdoq_coded: Box<[u8; 1296]>,
    rdoq_d_zero: Box<[f64; 1024]>,
    rdoq_rd_kept: Box<[f64; 1024]>,
    rdoq_bits: Box<[f64; 1024]>,
    rdoq_eob_diff: Box<[f64; 1024]>,
    trellis_costs: [[Option<Box<TrellisCosts>>; 2]; 5],
    snap_pool: std::cell::RefCell<Vec<Snapshot<S>>>,
    /// Lazy 40-bit reciprocals for 8-bit `qm` quantization, indexed by `[is_inter * 8 + seg]`.
    qm_ac_recip: Box<[([u32; 65], bool); 16]>,
}

fn q_ctx(base_q_idx: u8) -> usize {
    match base_q_idx {
        0..=20 => 0,
        21..=60 => 1,
        61..=120 => 2,
        _ => 3,
    }
}

fn tx_class(tx_type: u8) -> usize {
    match tx_type {
        10 | 12 | 14 => TX_CLASS_VERT,
        11 | 13 | 15 => TX_CLASS_HORIZ,
        _ => TX_CLASS_2D,
    }
}

/// The scan order of a transform block (`decode.rs:scan()`).
fn scan(tx: usize, tx_type: u8) -> &'static [u16] {
    if tx == TX_16X64 {
        return &DEFAULT_SCAN_16X32;
    }
    if tx == TX_64X16 {
        return &DEFAULT_SCAN_32X16;
    }
    if TX_SIZE_SQR_UP[tx] == 4 {
        return &DEFAULT_SCAN_32X32;
    }
    let class = if tx_type == IDTX {
        TX_CLASS_2D
    } else {
        tx_class(tx_type)
    };
    match (class, tx) {
        (TX_CLASS_VERT, 0) => &MROW_SCAN_4X4,
        (TX_CLASS_VERT, 5) => &MROW_SCAN_4X8,
        (TX_CLASS_VERT, 6) => &MROW_SCAN_8X4,
        (TX_CLASS_VERT, 1) => &MROW_SCAN_8X8,
        (TX_CLASS_VERT, 7) => &MROW_SCAN_8X16,
        (TX_CLASS_VERT, 8) => &MROW_SCAN_16X8,
        (TX_CLASS_VERT, 2) => &MROW_SCAN_16X16,
        (TX_CLASS_VERT, 13) => &MROW_SCAN_4X16,
        (TX_CLASS_VERT, _) => &MROW_SCAN_16X4,
        (TX_CLASS_HORIZ, 0) => &MCOL_SCAN_4X4,
        (TX_CLASS_HORIZ, 5) => &MCOL_SCAN_4X8,
        (TX_CLASS_HORIZ, 6) => &MCOL_SCAN_8X4,
        (TX_CLASS_HORIZ, 1) => &MCOL_SCAN_8X8,
        (TX_CLASS_HORIZ, 7) => &MCOL_SCAN_8X16,
        (TX_CLASS_HORIZ, 8) => &MCOL_SCAN_16X8,
        (TX_CLASS_HORIZ, 2) => &MCOL_SCAN_16X16,
        (TX_CLASS_HORIZ, 13) => &MCOL_SCAN_4X16,
        (TX_CLASS_HORIZ, _) => &MCOL_SCAN_16X4,
        (_, 0) => &DEFAULT_SCAN_4X4,
        (_, 5) => &DEFAULT_SCAN_4X8,
        (_, 6) => &DEFAULT_SCAN_8X4,
        (_, 1) => &DEFAULT_SCAN_8X8,
        (_, 7) => &DEFAULT_SCAN_8X16,
        (_, 8) => &DEFAULT_SCAN_16X8,
        (_, 2) => &DEFAULT_SCAN_16X16,
        (_, 9) => &DEFAULT_SCAN_16X32,
        (_, 10) => &DEFAULT_SCAN_32X16,
        (_, 13) => &DEFAULT_SCAN_4X16,
        (_, 14) => &DEFAULT_SCAN_16X4,
        (_, 15) => &DEFAULT_SCAN_8X32,
        (_, 16) => &DEFAULT_SCAN_32X8,
        _ => &DEFAULT_SCAN_32X32,
    }
}

fn partition_cdf(cdf: &Cdfs, bsl: u8, ctx: usize) -> &[u16] {
    match bsl {
        1 => &cdf.partition_w8[ctx],
        2 => &cdf.partition_w16[ctx],
        3 => &cdf.partition_w32[ctx],
        4 => &cdf.partition_w64[ctx],
        _ => &cdf.partition_w128[ctx],
    }
}

const LOG2_LUT_64: [f64; 64] = [
    0.0,
    0.0,
    1.0,
    1.584962500721156,
    2.0,
    2.321928094887362,
    2.584962500721156,
    2.807354922057604,
    3.0,
    3.169925001442312,
    std::f64::consts::LOG2_10,
    3.4594316186372973,
    3.584962500721156,
    3.700439718141092,
    3.807354922057604,
    3.9068905956085187,
    4.0,
    4.087462841250339,
    4.169925001442312,
    4.247927513443585,
    4.321928094887362,
    4.392317422778761,
    4.459431618637297,
    4.523561956057013,
    4.584962500721156,
    4.643856189774724,
    4.700439718141092,
    4.754887502163468,
    4.807354922057604,
    4.857980995127572,
    4.906890595608519,
    4.954196310386875,
    5.0,
    5.044394119358453,
    5.087462841250339,
    5.129283016944966,
    5.169925001442312,
    5.20945336562895,
    5.247927513443585,
    5.285402218862249,
    5.321928094887362,
    5.357552004618084,
    5.392317422778761,
    5.426264754702098,
    5.459431618637297,
    5.491853096329675,
    5.523561956057013,
    5.554588851677638,
    5.584962500721156,
    5.614709844115208,
    5.643856189774724,
    5.672425341971495,
    5.700439718141092,
    5.727920454563199,
    5.754887502163468,
    5.78135971352466,
    5.807354922057604,
    5.832890014164741,
    5.857980995127572,
    5.882643049361842,
    5.906890595608519,
    5.930737337562887,
    5.954196310386875,
    5.977279923499917,
];

#[inline]
fn fast_log2_u32(v: u32) -> f64 {
    debug_assert!(v >= 1);
    if v < 64 {
        return LOG2_LUT_64[v as usize];
    }
    let e = 31 - v.leading_zeros();
    let x = f64::from_bits((1023_u64 << 52) | ((u64::from(v) << (52 - e)) & 0x000F_FFFF_FFFF_FFFF));
    let t = (x - 1.0) / (x + 1.0);
    let t2 = t * t;
    let frac = (2.0 / std::f64::consts::LN_2) * t * (1.0 + t2 * (1.0 / 3.0 + t2 * 0.2));
    f64::from(e) + frac
}

/// Approximate Shannon bit cost `-log2(p / 32768)` of `sym` under `cdf` (read-only).
#[inline]
pub(crate) fn sym_bits(cdf: &[u16], sym: usize) -> f64 {
    let hi = u32::from(cdf[sym]);
    let lo = if sym == 0 { 0 } else { u32::from(cdf[sym - 1]) };
    let prob = hi.saturating_sub(lo).max(1);
    (15.0 - fast_log2_u32(prob)).max(0.0)
}

/// Fast 4×4 Hadamard SATD summed over `w × h` samples (handles any multiple-of-4 dimensions).
fn satd<S: Sample>(a: &Plane<S>, x0: usize, y0: usize, b: &Plane<S>, w: usize, h: usize) -> u64 {
    let mut sum = 0u64;
    let a_stride = a.stride;
    let b_stride = b.stride;
    let a_base = a.idx(x0, y0);
    let b_base = b.idx(x0, y0);
    #[inline(always)]
    fn hadamard4(r: [i32; 4]) -> [i32; 4] {
        let t0 = r[0] + r[1];
        let t1 = r[0] - r[1];
        let t2 = r[2] + r[3];
        let t3 = r[2] - r[3];
        [t0 + t2, t1 + t3, t0 - t2, t1 - t3]
    }
    #[inline(always)]
    fn row_diff<S: Sample>(ra: &[S], rb: &[S]) -> [i32; 4] {
        [
            ra[0].to_i32() - rb[0].to_i32(),
            ra[1].to_i32() - rb[1].to_i32(),
            ra[2].to_i32() - rb[2].to_i32(),
            ra[3].to_i32() - rb[3].to_i32(),
        ]
    }
    for by in (0..h).step_by(4) {
        let a_r0 = &a.data[a_base + by * a_stride..][..w];
        let a_r1 = &a.data[a_base + (by + 1) * a_stride..][..w];
        let a_r2 = &a.data[a_base + (by + 2) * a_stride..][..w];
        let a_r3 = &a.data[a_base + (by + 3) * a_stride..][..w];
        let b_r0 = &b.data[b_base + by * b_stride..][..w];
        let b_r1 = &b.data[b_base + (by + 1) * b_stride..][..w];
        let b_r2 = &b.data[b_base + (by + 2) * b_stride..][..w];
        let b_r3 = &b.data[b_base + (by + 3) * b_stride..][..w];
        for bx in (0..w).step_by(4) {
            let m0 = hadamard4(row_diff(&a_r0[bx..][..4], &b_r0[bx..][..4]));
            let m1 = hadamard4(row_diff(&a_r1[bx..][..4], &b_r1[bx..][..4]));
            let m2 = hadamard4(row_diff(&a_r2[bx..][..4], &b_r2[bx..][..4]));
            let m3 = hadamard4(row_diff(&a_r3[bx..][..4], &b_r3[bx..][..4]));
            for j in 0..4 {
                let c = hadamard4([m0[j], m1[j], m2[j], m3[j]]);
                sum += u64::from(
                    c[0].unsigned_abs()
                        + c[1].unsigned_abs()
                        + c[2].unsigned_abs()
                        + c[3].unsigned_abs(),
                );
            }
        }
    }
    sum
}

/// Subsampled (2×2 stride) variance of a visible luma block for fast partition pruning.
fn block_variance_sub<S: Sample>(src: &Plane<S>, x0: usize, y0: usize, w: usize, h: usize) -> f64 {
    let (mut sum, mut sum_sq, mut count) = (0u64, 0u64, 0u64);
    let step = if w >= 16 && h >= 16 { 2 } else { 1 };
    for y in (y0..y0 + h).step_by(step) {
        let row = &src.data[src.idx(x0, y)..][..w];
        for &v in row.iter().step_by(step) {
            let v = u64::from(v.to_u16());
            sum += v;
            sum_sq += v * v;
            count += 1;
        }
    }
    if count <= 1 {
        return 0.0;
    }
    let n = count as f64;
    let mean = sum as f64 / n;
    (sum_sq as f64 / n - mean * mean).max(0.0)
}

/// Fast SAD on overlapping `w × h` block.
fn block_sad<S: Sample>(
    a: &Plane<S>,
    x0: usize,
    y0: usize,
    b: &Plane<S>,
    w: usize,
    h: usize,
) -> u64 {
    let mut sad = 0u64;
    for y in 0..h {
        let ra = &a.data[a.idx(x0, y0 + y)..][..w];
        let rb = &b.data[b.idx(x0, y0 + y)..][..w];
        for (&va, &vb) in ra.iter().zip(rb) {
            sad += u64::from(va.to_i32().abs_diff(vb.to_i32()));
        }
    }
    sad
}

/// Sum of squared errors and 4×4 AC-energy difference (for Psy-RD) between `rec` and `src`.
fn block_sse_psy<S: Sample>(
    src: &Plane<S>,
    rec: &Plane<S>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> (u64, u64) {
    let sse = block_sse(src, rec, x0, y0, w, h);
    if w < 4 || h < 4 {
        return (sse, 0);
    }
    let mut psy = 0u64;
    let w4 = w & !3;
    let h4 = h & !3;
    for by in (0..h4).step_by(4) {
        let mut s_rows = [&src.data[0..0]; 4];
        let mut r_rows = [&rec.data[0..0]; 4];
        for dy in 0..4 {
            s_rows[dy] = &src.data[src.idx(x0, y0 + by + dy)..][..w4];
            r_rows[dy] = &rec.data[rec.idx(x0, y0 + by + dy)..][..w4];
        }
        for bx in (0..w4).step_by(4) {
            let (mut sum_s, mut sum_r) = (0i32, 0i32);
            for dy in 0..4 {
                for dx in 0..4 {
                    sum_s += s_rows[dy][bx + dx].to_i32();
                    sum_r += r_rows[dy][bx + dx].to_i32();
                }
            }
            let mean_s = (sum_s + 8) >> 4;
            let mean_r = (sum_r + 8) >> 4;
            let (mut act_s, mut act_r) = (0u32, 0u32);
            for dy in 0..4 {
                for dx in 0..4 {
                    act_s += (s_rows[dy][bx + dx].to_i32() - mean_s).unsigned_abs();
                    act_r += (r_rows[dy][bx + dx].to_i32() - mean_r).unsigned_abs();
                }
            }
            psy += u64::from(act_s.abs_diff(act_r));
        }
    }
    (sse, psy)
}

/// Sum of squared errors between reconstructed `planes[plane]` and `source[plane]` inside `w × h`.
fn block_sse<S: Sample>(
    src: &Plane<S>,
    rec: &Plane<S>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> u64 {
    let mut sse = 0u64;
    for y in y0..y0 + h {
        let s = &src.data[src.idx(x0, y)..][..w];
        let r = &rec.data[rec.idx(x0, y)..][..w];
        let mut row_sse = 0u32;
        for (&sv, &rv) in s.iter().zip(r) {
            let d = sv.to_i32() - rv.to_i32();
            row_sse += (d * d) as u32;
        }
        sse += u64::from(row_sse);
    }
    sse
}

fn neg_interleave(x: i32, r: i32, max: i32) -> i32 {
    if r == 0 {
        return x;
    }
    if r >= max - 1 {
        return -x + max - 1;
    }
    let diff = x - r;
    if 2 * r < max {
        if diff.abs() <= r {
            if diff > 0 {
                (diff << 1) - 1
            } else {
                (-diff) << 1
            }
        } else {
            x
        }
    } else if diff.abs() < max - r {
        if diff > 0 {
            (diff << 1) - 1
        } else {
            (-diff) << 1
        }
    } else {
        max - x - 1
    }
}

/// Whether blocks of `size` can have a palette: 8 samples a side at least (or 4 by 16) and 64 at
/// most.
fn palette_size(size: usize) -> bool {
    size >= BLOCK_8X8 && NUM_4X4_BLOCKS_WIDE[size].max(NUM_4X4_BLOCKS_HIGH[size]) <= 16
}

/// `bsizeCtx` of the palette syntax.
fn palette_size_ctx(size: usize) -> usize {
    usize::from(MI_WIDTH_LOG2[size] + MI_HEIGHT_LOG2[size]) - 2
}

fn is_smooth(mode: u8) -> bool {
    matches!(mode, SMOOTH_PRED | SMOOTH_V_PRED | SMOOTH_H_PRED)
}

impl<'f, S: Sample> TileEncoder<'f, S> {
    pub(crate) fn new(
        f: &'f mut FrameState<S>,
        fwd: &'f mut Forward,
        rows: (usize, usize),
        cols: (usize, usize),
        init_cdf: Option<&Cdfs>,
    ) -> Self {
        let above = (cols.1 - cols.0).next_multiple_of(32) + 32;
        let left = (rows.1 - rows.0).next_multiple_of(32) + 32;
        let table = ((f.bit_depth - 8) >> 1) as usize;
        let ac_q = f64::from(AC_QLOOKUP[table][usize::from(f.base_q_idx)]);
        let q_step = ac_q / 4.0;
        let q_step_sq = q_step * q_step;
        let compute_lambda = |q_idx: u8| -> f64 {
            if f.base_q_idx == 0 {
                0.001
            } else {
                let ac = f64::from(AC_QLOOKUP[table][usize::from(q_idx)]);
                let qs = ac / 4.0;
                let qs_sq = qs * qs;
                if f.is_inter_frame {
                    (0.08 * qs_sq).max(0.01)
                } else {
                    (0.045 * qs_sq).max(0.01)
                }
            }
        };
        // With variance-based segmentation, high-contrast edges already get coarser
        // quantization. Penalizing bits as heavily in the mode and partition search
        // loses detail there. Keep the per-segment trellis costs below unchanged.
        // Set on 60 pictures, along with the lambdas of `rdoq_trellis` and the factor of
        // `best_palette`, for the smallest files at equal SSIM, PSNR and SSIMULACRA2.
        let lambda = if f.bit_depth == 8 && f.seg_q_deltas.is_some() {
            (0.027 * q_step_sq).max(0.01)
        } else {
            compute_lambda(f.base_q_idx)
        };
        let seg_lambdas = if let Some(deltas) = f.seg_q_deltas {
            std::array::from_fn(|i| {
                let q = (i32::from(f.base_q_idx) + i32::from(deltas[i])).clamp(1, 255) as u8;
                compute_lambda(q)
            })
        } else {
            [lambda; 8]
        };
        Self {
            cdf: init_cdf
                .cloned()
                .map(Box::new)
                .unwrap_or_else(|| Cdfs::new(q_ctx(f.base_q_idx))),
            row_start: rows.0,
            row_end: rows.1,
            col_start: cols.0,
            col_end: cols.1,
            above_level: std::array::from_fn(|_| vec![0; above]),
            above_dc: std::array::from_fn(|_| vec![0; above]),
            left_level: std::array::from_fn(|_| vec![0; left]),
            left_dc: std::array::from_fn(|_| vec![0; left]),
            palettes: if f.screen_content {
                Neighbours::new(above, left)
            } else {
                Neighbours::default()
            },
            block_decoded: [[[false; 34]; 34]; 3],
            b: Block::default(),
            scratch: Scratch::new(),
            fwd,
            lambda,
            seg_lambdas,
            q_step_sq,
            resid_buf: vec![0i32; 4096].into_boxed_slice().try_into().unwrap(),
            coeff_buf: vec![0i32; 1024].into_boxed_slice().try_into().unwrap(),
            dequant_buf: Box::new([0; 1024]),
            kept: std::array::from_fn(|_| std::array::from_fn(|_| Box::new([0; 1024]))),
            rdoq_coded: vec![0u8; 1296].into_boxed_slice().try_into().unwrap(),
            rdoq_d_zero: vec![0.0f64; 1024].into_boxed_slice().try_into().unwrap(),
            rdoq_rd_kept: vec![0.0f64; 1024].into_boxed_slice().try_into().unwrap(),
            rdoq_bits: Box::new([0.0; 1024]),
            rdoq_eob_diff: vec![0.0f64; 1024].into_boxed_slice().try_into().unwrap(),
            trellis_costs: Default::default(),
            snap_pool: std::cell::RefCell::new(Vec::with_capacity(32)),
            qm_ac_recip: Box::new([([0u32; 65], false); 16]),
            f,
        }
    }

    fn is_inside(&self, row: isize, col: isize) -> bool {
        col >= self.col_start as isize
            && col < self.col_end as isize
            && row >= self.row_start as isize
            && row < self.row_end as isize
    }

    fn size_valid(&self, bsize: usize) -> bool {
        bsize < BLOCK_INVALID as usize
            && (self.f.num_planes == 1
                || SUBSAMPLED_SIZE[bsize][self.f.sub_x][self.f.sub_y] != BLOCK_INVALID)
    }

    /// Stage 1: chooses adaptive partitions, modes, transform types/sizes and reconstructs planes.
    pub(crate) fn analyze(mut self) -> AnalyzedTile {
        let mut superblocks = Vec::new();
        // Codes each superblock once chosen, only for the CDFs the next one starts from: the filters
        // that the final coding also writes are not known yet.
        let (rows, cols) = (
            (self.row_start, self.row_end),
            (self.col_start, self.col_end),
        );
        let mut state = EmitState::for_tile(self.f, rows.0, rows.1, cols.0, cols.1);
        let no_units = Default::default();
        let start = self.cdf.clone();
        let mut emitter = TileEmitter::new(
            rows,
            cols,
            &mut state,
            0,
            &[],
            0,
            None,
            &no_units,
            Some(&start),
        );
        for r in (self.row_start..self.row_end).step_by(16) {
            for p in 0..3 {
                self.left_level[p].fill(0);
                self.left_dc[p].fill(0);
            }
            emitter.start_row();
            for c in (self.col_start..self.col_end).step_by(16) {
                self.clear_block_decoded_flags(r, c);
                let (node, _) = self.choose_partition(r, c, BLOCK_64X64);
                emitter.emit_partition(&node);
                self.cdf.clone_from(&emitter.cdf);
                self.trellis_costs = Default::default();
                crate::progress::tick();
                superblocks.push((r, c, node));
            }
        }
        AnalyzedTile {
            row_start: self.row_start,
            row_end: self.row_end,
            col_start: self.col_start,
            col_end: self.col_end,
            superblocks,
        }
    }

    fn clear_block_decoded_flags(&mut self, r: usize, c: usize) {
        let sb4 = 16;
        for plane in 0..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let sb_w4 = ((self.col_end - c) >> sx) as isize;
            let sb_h4 = ((self.row_end - r) >> sy) as isize;
            let flags = &mut self.block_decoded[plane];
            for y in -1..=(sb4 >> sy) as isize {
                for x in -1..=(sb4 >> sx) as isize {
                    flags[(y + 1) as usize][(x + 1) as usize] =
                        (y < 0 && x < sb_w4) || (x < 0 && y < sb_h4);
                }
            }
            flags[(sb4 >> sy) + 1][0] = false;
        }
    }

    #[inline]
    fn put_snap(&self, snap: Snapshot<S>) {
        self.snap_pool.borrow_mut().push(snap);
    }

    fn snapshot_luma(&self, r: usize, c: usize, bw4: usize, bh4: usize) -> Snapshot<S> {
        let mut snap = self.snap_pool.borrow_mut().pop().unwrap_or_default();
        let (px, py, pw, ph) = (c * 4, r * 4, bw4 * 4, bh4 * 4);
        let p = &self.f.planes[0];
        let buf = &mut snap.planes[0];
        buf.clear();
        buf.reserve(pw * ph);
        for yy in py..py + ph {
            let idx = p.idx(px, yy);
            buf.extend_from_slice(&p.data[idx..][..pw]);
        }
        let lftx = &mut snap.lf_tx_sizes[0];
        lftx.clear();
        lftx.reserve(bw4 * bh4);
        for yy in r..r + bh4 {
            let start = self.f.lf_mi(0, yy, c);
            lftx.extend_from_slice(&self.f.lf_tx_sizes[0][start..][..bw4]);
        }
        snap.block_decoded[0] = self.block_decoded[0];
        snap
    }

    fn restore_luma(
        &mut self,
        r: usize,
        c: usize,
        bw4: usize,
        bh4: usize,
        snap: &RegionSnapshot<S>,
    ) {
        let (px, py, pw) = (c * 4, r * 4, bw4 * 4);
        let p = &mut self.f.planes[0];
        for (dy, row) in snap.planes[0].chunks_exact(pw).enumerate() {
            let idx = p.idx(px, py + dy);
            p.data[idx..][..pw].copy_from_slice(row);
        }
        for dy in 0..bh4 {
            let start = self.f.lf_mi(0, r + dy, c);
            self.f.lf_tx_sizes[0][start..][..bw4]
                .copy_from_slice(&snap.lf_tx_sizes[0][dy * bw4..][..bw4]);
        }
        self.block_decoded[0] = snap.block_decoded[0];
    }

    fn snapshot_chroma(&self, r: usize, c: usize, bw4: usize, bh4: usize) -> Snapshot<S> {
        let mut snap = self.snap_pool.borrow_mut().pop().unwrap_or_default();
        for plane in 1..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let pw4 = (bw4 >> sx).max(1);
            let ph4 = (bh4 >> sy).max(1);
            let (px, py, pw, ph) = ((c >> sx) * 4, (r >> sy) * 4, pw4 * 4, ph4 * 4);
            let p = &self.f.planes[plane];
            let buf = &mut snap.planes[plane];
            buf.clear();
            buf.reserve(pw * ph);
            for yy in py..py + ph {
                let idx = p.idx(px, yy);
                buf.extend_from_slice(&p.data[idx..][..pw]);
            }
            let lftx = &mut snap.lf_tx_sizes[plane];
            lftx.clear();
            lftx.reserve(ph4 * pw4);
            for yy in (r & !sy)..r + bh4 {
                if sy == 0 || (yy & 1) == 0 {
                    let start = self.f.lf_mi(plane, yy >> sy, c >> sx);
                    lftx.extend_from_slice(&self.f.lf_tx_sizes[plane][start..][..pw4]);
                }
            }
            snap.block_decoded[plane] = self.block_decoded[plane];
        }
        snap
    }

    fn restore_chroma(
        &mut self,
        r: usize,
        c: usize,
        bw4: usize,
        bh4: usize,
        snap: &RegionSnapshot<S>,
    ) {
        for plane in 1..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let pw4 = (bw4 >> sx).max(1);
            let (px, py, pw) = ((c >> sx) * 4, (r >> sy) * 4, pw4 * 4);
            let p = &mut self.f.planes[plane];
            for (dy, row) in snap.planes[plane].chunks_exact(pw).enumerate() {
                let idx = p.idx(px, py + dy);
                p.data[idx..][..pw].copy_from_slice(row);
            }
            let mut src_row = 0usize;
            for yy in (r & !sy)..r + bh4 {
                if sy == 0 || (yy & 1) == 0 {
                    let start = self.f.lf_mi(plane, yy >> sy, c >> sx);
                    self.f.lf_tx_sizes[plane][start..][..pw4]
                        .copy_from_slice(&snap.lf_tx_sizes[plane][src_row * pw4..][..pw4]);
                    src_row += 1;
                }
            }
            self.block_decoded[plane] = snap.block_decoded[plane];
        }
    }

    fn snapshot_region(&self, r: usize, c: usize, bw4: usize, bh4: usize) -> Snapshot<S> {
        let mut snap = self.snap_pool.borrow_mut().pop().unwrap_or_default();
        for plane in 0..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let pw4 = (bw4 >> sx).max(1);
            let ph4 = (bh4 >> sy).max(1);
            let (px, py, pw, ph) = ((c >> sx) * 4, (r >> sy) * 4, pw4 * 4, ph4 * 4);
            let p = &self.f.planes[plane];
            let buf = &mut snap.planes[plane];
            buf.clear();
            buf.reserve(pw * ph);
            for yy in py..py + ph {
                let idx = p.idx(px, yy);
                buf.extend_from_slice(&p.data[idx..][..pw]);
            }
        }
        let mr = bh4.min(self.f.mi_rows.saturating_sub(r));
        let mc = bw4.min(self.f.mi_cols.saturating_sub(c));
        snap.mi_sizes.clear();
        snap.y_modes.clear();
        snap.uv_modes.clear();
        snap.skips.clear();
        snap.tx_sizes.clear();
        snap.mi_sizes.reserve(mr * mc);
        snap.y_modes.reserve(mr * mc);
        snap.uv_modes.reserve(mr * mc);
        snap.skips.reserve(mr * mc);
        snap.tx_sizes.reserve(mr * mc);
        if self.f.has_vectors() {
            snap.is_inters.clear();
            snap.ref_frames.clear();
            snap.mvs.clear();
            snap.is_inters.reserve(mr * mc);
            snap.ref_frames.reserve(mr * mc);
            snap.mvs.reserve(mr * mc);
        }
        for row in r..r + mr {
            let i = self.f.mi(row, c);
            snap.mi_sizes.extend_from_slice(&self.f.mi_sizes[i..i + mc]);
            snap.y_modes.extend_from_slice(&self.f.y_modes[i..i + mc]);
            snap.uv_modes.extend_from_slice(&self.f.uv_modes[i..i + mc]);
            snap.skips.extend_from_slice(&self.f.skips[i..i + mc]);
            if self.f.has_vectors() {
                snap.is_inters
                    .extend_from_slice(&self.f.is_inters[i..i + mc]);
                snap.ref_frames
                    .extend_from_slice(&self.f.ref_frames[i..i + mc]);
                snap.mvs.extend_from_slice(&self.f.mvs[i..i + mc]);
            }
            snap.tx_sizes.extend_from_slice(&self.f.tx_sizes[i..i + mc]);
        }
        for plane in 0..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let r0 = r >> sy;
            let c0 = c >> sx;
            let pw = (bw4 >> sx).max(1);
            let ph = (bh4 >> sy).max(1);
            let al_c0 = c0 - (self.col_start >> sx);
            let ll_r0 = r0 - (self.row_start >> sy);
            snap.above_level[plane].clear();
            snap.above_level[plane].extend_from_slice(&self.above_level[plane][al_c0..al_c0 + pw]);
            snap.above_dc[plane].clear();
            snap.above_dc[plane].extend_from_slice(&self.above_dc[plane][al_c0..al_c0 + pw]);
            snap.left_level[plane].clear();
            snap.left_level[plane].extend_from_slice(&self.left_level[plane][ll_r0..ll_r0 + ph]);
            snap.left_dc[plane].clear();
            snap.left_dc[plane].extend_from_slice(&self.left_dc[plane][ll_r0..ll_r0 + ph]);
            let lftx = &mut snap.lf_tx_sizes[plane];
            lftx.clear();
            lftx.reserve(pw * ph);
            for yy in r0..r0 + ph {
                let start = self.f.lf_mi(plane, yy, c0);
                lftx.extend_from_slice(&self.f.lf_tx_sizes[plane][start..][..pw]);
            }
        }
        if self.f.screen_content {
            let (c0, r0) = (c - self.col_start, r - self.row_start);
            for plane in 0..2 {
                let (above, left) = (&self.palettes.above[plane], &self.palettes.left[plane]);
                snap.palettes.above[plane].clear();
                snap.palettes.above[plane].extend_from_slice(&above[c0..c0 + bw4]);
                snap.palettes.left[plane].clear();
                snap.palettes.left[plane].extend_from_slice(&left[r0..r0 + bh4]);
            }
        }
        snap.block_decoded = self.block_decoded;
        snap
    }

    fn restore_region(
        &mut self,
        r: usize,
        c: usize,
        bw4: usize,
        bh4: usize,
        snap: &RegionSnapshot<S>,
    ) {
        for (plane, saved) in snap.planes[..self.f.num_planes].iter().enumerate() {
            let (sx, sy) = self.f.sub(plane);
            let pw4 = (bw4 >> sx).max(1);
            let ph4 = (bh4 >> sy).max(1);
            let (px, py, pw, _ph) = ((c >> sx) * 4, (r >> sy) * 4, pw4 * 4, ph4 * 4);
            let p = &mut self.f.planes[plane];
            for (dy, row) in saved.chunks_exact(pw).enumerate() {
                let idx = p.idx(px, py + dy);
                p.data[idx..][..pw].copy_from_slice(row);
            }
        }
        let mr = bh4.min(self.f.mi_rows.saturating_sub(r));
        let mc = bw4.min(self.f.mi_cols.saturating_sub(c));
        for (dy, row) in (r..r + mr).enumerate() {
            let i = self.f.mi(row, c);
            let src = dy * mc..dy * mc + mc;
            self.f.mi_sizes[i..i + mc].copy_from_slice(&snap.mi_sizes[src.clone()]);
            self.f.y_modes[i..i + mc].copy_from_slice(&snap.y_modes[src.clone()]);
            self.f.uv_modes[i..i + mc].copy_from_slice(&snap.uv_modes[src.clone()]);
            self.f.skips[i..i + mc].copy_from_slice(&snap.skips[src.clone()]);
            if self.f.has_vectors() {
                self.f.is_inters[i..i + mc].copy_from_slice(&snap.is_inters[src.clone()]);
                self.f.ref_frames[i..i + mc].copy_from_slice(&snap.ref_frames[src.clone()]);
                self.f.mvs[i..i + mc].copy_from_slice(&snap.mvs[src.clone()]);
            }
            self.f.tx_sizes[i..i + mc].copy_from_slice(&snap.tx_sizes[src]);
        }
        for plane in 0..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let r0 = r >> sy;
            let c0 = c >> sx;
            let pw = (bw4 >> sx).max(1);
            let ph = (bh4 >> sy).max(1);
            let al_c0 = c0 - (self.col_start >> sx);
            let ll_r0 = r0 - (self.row_start >> sy);
            self.above_level[plane][al_c0..al_c0 + pw].copy_from_slice(&snap.above_level[plane]);
            self.above_dc[plane][al_c0..al_c0 + pw].copy_from_slice(&snap.above_dc[plane]);
            self.left_level[plane][ll_r0..ll_r0 + ph].copy_from_slice(&snap.left_level[plane]);
            self.left_dc[plane][ll_r0..ll_r0 + ph].copy_from_slice(&snap.left_dc[plane]);
            for dy in 0..ph {
                let start = self.f.lf_mi(plane, r0 + dy, c0);
                self.f.lf_tx_sizes[plane][start..][..pw]
                    .copy_from_slice(&snap.lf_tx_sizes[plane][dy * pw..][..pw]);
            }
        }
        if self.f.screen_content {
            let (c0, r0) = (c - self.col_start, r - self.row_start);
            for plane in 0..2 {
                self.palettes.above[plane][c0..c0 + bw4]
                    .copy_from_slice(&snap.palettes.above[plane]);
                self.palettes.left[plane][r0..r0 + bh4].copy_from_slice(&snap.palettes.left[plane]);
            }
        }
        self.block_decoded = snap.block_decoded;
    }

    /// Recursively picks the best partition tree for `(r, c, bsize)` minimizing `SSE + lambda * bits`.
    fn choose_partition(&mut self, r: usize, c: usize, bsize: usize) -> (PartitionNode, f64) {
        if r >= self.f.mi_rows || c >= self.f.mi_cols {
            return (
                PartitionNode::Branch {
                    r,
                    c,
                    bsize,
                    partition: PARTITION_SPLIT,
                    write_symbol: false,
                    has_rows: false,
                    has_cols: false,
                    children: Vec::new(),
                },
                0.0,
            );
        }
        let num4x4 = usize::from(NUM_4X4_BLOCKS_WIDE[bsize]);
        let half = num4x4 >> 1;
        let quarter = half >> 1;
        let has_rows = r + half < self.f.mi_rows;
        let has_cols = c + half < self.f.mi_cols;

        if bsize < BLOCK_8X8 {
            let (leaf, cost) = self.encode_block(r, c, bsize);
            return (PartitionNode::Leaf(Box::new(leaf)), cost);
        }

        let bsl = MI_WIDTH_LOG2[bsize];
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let above =
            avail_u && MI_WIDTH_LOG2[usize::from(self.f.mi_sizes[self.f.mi(r - 1, c)])] < bsl;
        let left =
            avail_l && MI_HEIGHT_LOG2[usize::from(self.f.mi_sizes[self.f.mi(r, c - 1)])] < bsl;
        let ctx = usize::from(left) * 2 + usize::from(above);

        // Out-of-bounds superblock boundary rules (exact mirror of decode_partition).
        if !has_rows && !has_cols {
            let sub = usize::from(PARTITION_SUBSIZE[PARTITION_SPLIT][bsize]);
            let (c0, rd0) = self.choose_partition(r, c, sub);
            let (c1, rd1) = self.choose_partition(r, c + half, sub);
            let (c2, rd2) = self.choose_partition(r + half, c, sub);
            let (c3, rd3) = self.choose_partition(r + half, c + half, sub);
            return (
                PartitionNode::Branch {
                    r,
                    c,
                    bsize,
                    partition: PARTITION_SPLIT,
                    write_symbol: false,
                    has_rows,
                    has_cols,
                    children: vec![c0, c1, c2, c3],
                },
                rd0 + rd1 + rd2 + rd3,
            );
        }

        // In Fast/Medium, BLOCK_8X8 is `min_bsize` and has no legal SPLIT/HORZ/VERT/AB partitions,
        // so PARTITION_NONE is the only candidate and no region snapshot/restore is needed.
        if has_rows
            && has_cols
            && bsize == BLOCK_8X8
            && matches!(self.f.speed, SpeedPreset::Fast | SpeedPreset::Medium)
            && self.size_valid(bsize)
        {
            let p_cdf = partition_cdf(&self.cdf, bsl, ctx);
            let sym_cost = self.lambda * sym_bits(p_cdf, PARTITION_NONE);
            let (leaf, rd) = self.encode_block(r, c, bsize);
            return (
                PartitionNode::Branch {
                    r,
                    c,
                    bsize,
                    partition: PARTITION_NONE,
                    write_symbol: true,
                    has_rows,
                    has_cols,
                    children: vec![PartitionNode::Leaf(Box::new(leaf))],
                },
                rd + sym_cost,
            );
        }

        let initial_snap = self.snapshot_region(r, c, num4x4, num4x4);
        let mut best_cost = f64::INFINITY;
        let mut best_node = None;
        let mut best_snap = None;

        if !has_rows || !has_cols {
            // Only SPLIT or HORZ (if has_cols) / VERT (if has_rows).
            let single_part = if has_cols {
                PARTITION_HORZ
            } else {
                PARTITION_VERT
            };
            let p_cdf = partition_cdf(&self.cdf, bsl, ctx);
            let prob = |i: usize| i32::from(p_cdf[i]) - i32::from(p_cdf[i - 1]);
            let mut psum = if has_cols {
                prob(PARTITION_VERT)
                    + prob(PARTITION_SPLIT)
                    + prob(PARTITION_HORZ_A)
                    + prob(PARTITION_VERT_A)
                    + prob(PARTITION_VERT_B)
            } else {
                prob(PARTITION_HORZ)
                    + prob(PARTITION_SPLIT)
                    + prob(PARTITION_HORZ_A)
                    + prob(PARTITION_HORZ_B)
                    + prob(PARTITION_VERT_A)
            };
            psum += prob(if has_cols {
                PARTITION_VERT_4
            } else {
                PARTITION_HORZ_4
            });
            let bin_cdf = [((1 << 15) - psum) as u16, 1 << 15, 0];

            let max_bsize = BLOCK_64X64;
            let single_sub = usize::from(PARTITION_SUBSIZE[single_part][bsize]);
            if bsize <= max_bsize && self.size_valid(single_sub) {
                let (leaf, block_rd) = self.encode_block(r, c, single_sub);
                let p_bits = sym_bits(&bin_cdf, 0);
                let rd = block_rd + self.lambda * p_bits;
                best_cost = rd;
                let clean_skip = leaf.skip && leaf.luma_mse <= 0.25 * self.q_step_sq;
                best_node = Some(PartitionNode::Branch {
                    r,
                    c,
                    bsize,
                    partition: single_part,
                    write_symbol: true,
                    has_rows,
                    has_cols,
                    children: vec![PartitionNode::Leaf(Box::new(leaf))],
                });
                if clean_skip {
                    return (best_node.unwrap(), best_cost);
                }
                best_snap = Some(self.snapshot_region(r, c, num4x4, num4x4));
                self.restore_region(r, c, num4x4, num4x4, &initial_snap);
            }

            let split_sub = usize::from(PARTITION_SUBSIZE[PARTITION_SPLIT][bsize]);
            let p_bits = sym_bits(&bin_cdf, 1);
            let split_prefix = self.lambda * p_bits;
            let (c0, rd0) = self.choose_partition(r, c, split_sub);
            let mut sum_rd = rd0;
            if sum_rd + split_prefix < best_cost {
                let (c1, rd1) = self.choose_partition(r, c + half, split_sub);
                sum_rd += rd1;
                if sum_rd + split_prefix < best_cost {
                    let (c2, rd2) = self.choose_partition(r + half, c, split_sub);
                    sum_rd += rd2;
                    if sum_rd + split_prefix < best_cost {
                        let (c3, rd3) = self.choose_partition(r + half, c + half, split_sub);
                        let split_rd = sum_rd + rd3 + split_prefix;
                        if split_rd < best_cost {
                            return (
                                PartitionNode::Branch {
                                    r,
                                    c,
                                    bsize,
                                    partition: PARTITION_SPLIT,
                                    write_symbol: true,
                                    has_rows,
                                    has_cols,
                                    children: vec![c0, c1, c2, c3],
                                },
                                split_rd,
                            );
                        }
                    }
                }
            }
            self.restore_region(r, c, num4x4, num4x4, best_snap.as_ref().unwrap());
            return (best_node.unwrap(), best_cost);
        }

        // Interior block (`has_rows && has_cols`): evaluate legal partitions for this preset.
        let min_bsize = match self.f.speed {
            SpeedPreset::Fast | SpeedPreset::Medium | SpeedPreset::Thorough => BLOCK_8X8,
            SpeedPreset::Slow => BLOCK_4X4,
        };
        let allow_ab_4 = self.f.speed == SpeedPreset::Slow;

        let mut p_cdf = [0u16; 16];
        {
            let s = partition_cdf(&self.cdf, bsl, ctx);
            p_cdf[..s.len()].copy_from_slice(s);
        }

        let try_part = |this: &Self,
                        best_cost: &mut f64,
                        best_node: &mut Option<PartitionNode>,
                        best_snap: &mut Option<Snapshot<S>>,
                        part: usize,
                        children: Vec<PartitionNode>,
                        child_cost: f64| {
            let bits = sym_bits(&p_cdf, part);
            let total = child_cost + this.lambda * bits;
            if total < *best_cost {
                *best_cost = total;
                *best_node = Some(PartitionNode::Branch {
                    r,
                    c,
                    bsize,
                    partition: part,
                    write_symbol: true,
                    has_rows,
                    has_cols,
                    children,
                });
                if let Some(old) = best_snap.replace(this.snapshot_region(r, c, num4x4, num4x4)) {
                    this.put_snap(old);
                }
            }
        };

        let vis_w = (num4x4 * 4).min(self.f.width.saturating_sub(c * 4));
        let vis_h = (num4x4 * 4).min(self.f.height.saturating_sub(r * 4));
        let luma_var = if bsize == BLOCK_64X64 || self.f.speed == SpeedPreset::Fast {
            block_variance_sub(&self.f.source[0], c * 4, r * 4, vis_w, vis_h)
        } else {
            0.0
        };
        let skip_none_fast = (self.f.speed == SpeedPreset::Fast
            && bsize == BLOCK_64X64
            && luma_var > 400.0)
            || (self.f.speed == SpeedPreset::Medium && bsize == BLOCK_64X64 && luma_var > 300.0);

        let mut none_allow_4x4 = true;
        let mut none_skip = false;
        let mut none_cost = f64::INFINITY;

        // 1. PARTITION_NONE
        if !skip_none_fast && self.size_valid(bsize) {
            let (leaf, rd) = self.encode_block(r, c, bsize);
            let skip_thresh = if self.f.is_inter_frame {
                match self.f.speed {
                    SpeedPreset::Fast => 0.12 * self.q_step_sq,
                    SpeedPreset::Medium | SpeedPreset::Thorough => 0.06 * self.q_step_sq,
                    SpeedPreset::Slow => 0.025 * self.q_step_sq,
                }
            } else {
                match self.f.speed {
                    SpeedPreset::Fast => 0.30 * self.q_step_sq,
                    SpeedPreset::Medium | SpeedPreset::Thorough => 0.20 * self.q_step_sq,
                    SpeedPreset::Slow => 0.08 * self.q_step_sq,
                }
            };
            none_skip = leaf.skip;
            let none_skipped_clean = (leaf.skip && leaf.luma_mse <= skip_thresh)
                || (self.f.speed == SpeedPreset::Fast && luma_var < 0.05 * self.q_step_sq);
            let allow_4x4_thresh = if self.f.speed == SpeedPreset::Medium {
                3.0 * self.q_step_sq
            } else {
                0.35 * self.q_step_sq
            };
            none_allow_4x4 = !leaf.skip && leaf.luma_mse > allow_4x4_thresh;
            try_part(
                self,
                &mut best_cost,
                &mut best_node,
                &mut best_snap,
                PARTITION_NONE,
                vec![PartitionNode::Leaf(Box::new(leaf))],
                rd,
            );
            none_cost = best_cost;
            if none_skipped_clean {
                self.put_snap(initial_snap);
                if let Some(snap) = best_snap {
                    self.put_snap(snap);
                }
                return (best_node.unwrap(), best_cost);
            }
            self.restore_region(r, c, num4x4, num4x4, &initial_snap);
        }

        // 2. PARTITION_SPLIT (with branch-and-bound pruning)
        let allow_split = bsize > min_bsize
            && (self.f.speed != SpeedPreset::Medium || bsize > BLOCK_8X8 || none_allow_4x4);
        // Once one part costs too much, the others are taken as costing as much.
        let mut split_cost = f64::INFINITY;
        if allow_split {
            let split_sub = usize::from(PARTITION_SUBSIZE[PARTITION_SPLIT][bsize]);
            let split_overhead = self.lambda * sym_bits(&p_cdf, PARTITION_SPLIT);
            let mut children = Vec::with_capacity(4);
            let mut sum_rd = 0.0;
            for (dr, dc) in [(0, 0), (0, half), (half, 0), (half, half)] {
                let (child, rd) = self.choose_partition(r + dr, c + dc, split_sub);
                children.push(child);
                sum_rd += rd;
                split_cost = sum_rd * 4.0 / children.len() as f64 + split_overhead;
                if children.len() < 4 && sum_rd + split_overhead >= best_cost {
                    break;
                }
            }
            if children.len() == 4 {
                try_part(
                    self,
                    &mut best_cost,
                    &mut best_node,
                    &mut best_snap,
                    PARTITION_SPLIT,
                    children,
                    sum_rd,
                );
            }
            self.restore_region(r, c, num4x4, num4x4, &initial_snap);
        }

        // 3. PARTITION_HORZ and PARTITION_VERT. Medium tries the one whose halves vary less, when
        // neither the whole block nor its four quarters are much better than the other.
        let halves: &[usize] = match self.f.speed {
            SpeedPreset::Slow if bsize > min_bsize => &[PARTITION_HORZ, PARTITION_VERT],
            SpeedPreset::Medium
                if !none_skip
                    && matches!(bsize, BLOCK_16X16 | BLOCK_32X32)
                    && split_cost < none_cost * 1.2
                    && none_cost < split_cost * 1.2 =>
            {
                let variance = |x: usize, y: usize, w: usize, h: usize| {
                    block_variance_sub(&self.f.source[0], c * 4 + x, r * 4 + y, w, h)
                };
                let (w, h) = (vis_w.min(num4x4 * 2), vis_h.min(num4x4 * 2));
                let horz = variance(0, 0, vis_w, h) + variance(0, h, vis_w, vis_h - h);
                let vert = variance(0, 0, w, vis_h) + variance(w, 0, vis_w - w, vis_h);
                if horz < vert {
                    &[PARTITION_HORZ]
                } else {
                    &[PARTITION_VERT]
                }
            }
            _ => &[],
        };
        for &part in halves {
            let sub = usize::from(PARTITION_SUBSIZE[part][bsize]);
            if !self.size_valid(sub) {
                continue;
            }
            let p_overhead = self.lambda * sym_bits(&p_cdf, part);
            let (l0, rd0) = self.encode_block(r, c, sub);
            if rd0 + p_overhead < best_cost {
                let (l1, rd1) = if part == PARTITION_HORZ {
                    self.encode_block(r + half, c, sub)
                } else {
                    self.encode_block(r, c + half, sub)
                };
                try_part(
                    self,
                    &mut best_cost,
                    &mut best_node,
                    &mut best_snap,
                    part,
                    vec![
                        PartitionNode::Leaf(Box::new(l0)),
                        PartitionNode::Leaf(Box::new(l1)),
                    ],
                    rd0 + rd1,
                );
            }
            self.restore_region(r, c, num4x4, num4x4, &initial_snap);
        }

        // 4. 3-way (HORZ_A/B, VERT_A/B) and 4-way (HORZ_4, VERT_4) on Slow when splitting helped
        let split_helped = best_cost < none_cost;
        if allow_ab_4 && split_helped && bsize <= BLOCK_32X32 && bsize > BLOCK_8X8 {
            let split_sub = usize::from(PARTITION_SUBSIZE[PARTITION_SPLIT][bsize]);
            for part in [
                PARTITION_HORZ_A,
                PARTITION_HORZ_B,
                PARTITION_VERT_A,
                PARTITION_VERT_B,
            ] {
                let sub = usize::from(PARTITION_SUBSIZE[part][bsize]);
                if !self.size_valid(sub) || !self.size_valid(split_sub) {
                    continue;
                }
                let p_overhead = self.lambda * sym_bits(&p_cdf, part);
                let completed: Option<(Vec<PartitionNode>, f64)> = match part {
                    PARTITION_HORZ_A => {
                        let (l0, r0) = self.encode_block(r, c, split_sub);
                        if r0 + p_overhead >= best_cost {
                            None
                        } else {
                            let (l1, r1) = self.encode_block(r, c + half, split_sub);
                            if r0 + r1 + p_overhead >= best_cost {
                                None
                            } else {
                                let (l2, r2) = self.encode_block(r + half, c, sub);
                                Some((
                                    vec![
                                        PartitionNode::Leaf(Box::new(l0)),
                                        PartitionNode::Leaf(Box::new(l1)),
                                        PartitionNode::Leaf(Box::new(l2)),
                                    ],
                                    r0 + r1 + r2,
                                ))
                            }
                        }
                    }
                    PARTITION_HORZ_B => {
                        let (l0, r0) = self.encode_block(r, c, sub);
                        if r0 + p_overhead >= best_cost {
                            None
                        } else {
                            let (l1, r1) = self.encode_block(r + half, c, split_sub);
                            if r0 + r1 + p_overhead >= best_cost {
                                None
                            } else {
                                let (l2, r2) = self.encode_block(r + half, c + half, split_sub);
                                Some((
                                    vec![
                                        PartitionNode::Leaf(Box::new(l0)),
                                        PartitionNode::Leaf(Box::new(l1)),
                                        PartitionNode::Leaf(Box::new(l2)),
                                    ],
                                    r0 + r1 + r2,
                                ))
                            }
                        }
                    }
                    PARTITION_VERT_A => {
                        let (l0, r0) = self.encode_block(r, c, split_sub);
                        if r0 + p_overhead >= best_cost {
                            None
                        } else {
                            let (l1, r1) = self.encode_block(r + half, c, split_sub);
                            if r0 + r1 + p_overhead >= best_cost {
                                None
                            } else {
                                let (l2, r2) = self.encode_block(r, c + half, sub);
                                Some((
                                    vec![
                                        PartitionNode::Leaf(Box::new(l0)),
                                        PartitionNode::Leaf(Box::new(l1)),
                                        PartitionNode::Leaf(Box::new(l2)),
                                    ],
                                    r0 + r1 + r2,
                                ))
                            }
                        }
                    }
                    _ => {
                        let (l0, r0) = self.encode_block(r, c, sub);
                        if r0 + p_overhead >= best_cost {
                            None
                        } else {
                            let (l1, r1) = self.encode_block(r, c + half, split_sub);
                            if r0 + r1 + p_overhead >= best_cost {
                                None
                            } else {
                                let (l2, r2) = self.encode_block(r + half, c + half, split_sub);
                                Some((
                                    vec![
                                        PartitionNode::Leaf(Box::new(l0)),
                                        PartitionNode::Leaf(Box::new(l1)),
                                        PartitionNode::Leaf(Box::new(l2)),
                                    ],
                                    r0 + r1 + r2,
                                ))
                            }
                        }
                    }
                };
                if let Some((ch, rd)) = completed {
                    try_part(
                        self,
                        &mut best_cost,
                        &mut best_node,
                        &mut best_snap,
                        part,
                        ch,
                        rd,
                    );
                }
                self.restore_region(r, c, num4x4, num4x4, &initial_snap);
            }

            if quarter > 0 {
                for part in [PARTITION_HORZ_4, PARTITION_VERT_4] {
                    let sub = usize::from(PARTITION_SUBSIZE[part][bsize]);
                    if !self.size_valid(sub) {
                        continue;
                    }
                    let p_overhead = self.lambda * sym_bits(&p_cdf, part);
                    let mut ch = Vec::with_capacity(4);
                    let mut rd = 0.0;
                    let mut aborted = false;
                    for i in 0..4 {
                        let (rr, cc, inside) = if part == PARTITION_HORZ_4 {
                            (
                                r + quarter * i,
                                c,
                                i < 3 || r + quarter * 3 < self.f.mi_rows,
                            )
                        } else {
                            (
                                r,
                                c + quarter * i,
                                i < 3 || c + quarter * 3 < self.f.mi_cols,
                            )
                        };
                        if !inside {
                            continue;
                        }
                        let (li, ri) = self.encode_block(rr, cc, sub);
                        ch.push(PartitionNode::Leaf(Box::new(li)));
                        rd += ri;
                        if i < 3 && rd + p_overhead >= best_cost {
                            aborted = true;
                            break;
                        }
                    }
                    if !aborted {
                        try_part(
                            self,
                            &mut best_cost,
                            &mut best_node,
                            &mut best_snap,
                            part,
                            ch,
                            rd,
                        );
                    }
                    self.restore_region(r, c, num4x4, num4x4, &initial_snap);
                }
            }
        }

        self.put_snap(initial_snap);
        if let Some(snap) = best_snap {
            self.restore_region(r, c, num4x4, num4x4, &snap);
            self.put_snap(snap);
        }
        (
            best_node.expect("at least one partition evaluated"),
            best_cost,
        )
    }

    fn init_block(&mut self, r: usize, c: usize, size: usize) {
        let (sx, sy) = (self.f.sub_x, self.f.sub_y);
        let bw4 = usize::from(NUM_4X4_BLOCKS_WIDE[size]);
        let bh4 = usize::from(NUM_4X4_BLOCKS_HIGH[size]);
        let has_chroma = !((bh4 == 1 && sy == 1 && r & 1 == 0)
            || (bw4 == 1 && sx == 1 && c & 1 == 0))
            && self.f.num_planes > 1;
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let (mut avail_u_chroma, mut avail_l_chroma) = (avail_u, avail_l);
        if has_chroma {
            if sy == 1 && bh4 == 1 {
                avail_u_chroma = self.is_inside(r as isize - 2, c as isize);
            }
            if sx == 1 && bw4 == 1 {
                avail_l_chroma = self.is_inside(r as isize, c as isize - 2);
            }
        } else {
            (avail_u_chroma, avail_l_chroma) = (false, false);
        }
        let lossless = self.f.base_q_idx == 0;
        self.b = Block {
            row: r,
            col: c,
            size,
            bw4,
            bh4,
            has_chroma,
            avail_u,
            avail_l,
            avail_u_chroma,
            avail_l_chroma,
            is_inter: false,
            segment_id: 0,
            y_mode: DC_PRED,
            angle_delta_y: 0,
            uv_mode: DC_PRED,
            cfl_alpha_u: 0,
            cfl_alpha_v: 0,
            angle_delta_uv: 0,
            filter_intra_mode: None,
            palettes: [None, None],
            tx_size: if lossless {
                0
            } else {
                usize::from(MAX_TX_SIZE_RECT[size])
            },
            tx_depth: 0,
            max_luma_w: 0,
            max_luma_h: 0,
        };
    }

    fn encode_block(&mut self, r: usize, c: usize, size: usize) -> (BlockDecision, f64) {
        self.init_block(r, c, size);
        self.b.segment_id = self.f.seg_for(r, c);
        let bw4 = self.b.bw4;
        let bh4 = self.b.bh4;
        let bw = 4 * bw4;
        let bh = 4 * bh4;
        let lossless = self.f.base_q_idx == 0;
        let has_chroma = self.b.has_chroma;
        let avail_u = self.b.avail_u;
        let avail_l = self.b.avail_l;
        let vis_w = bw.min(self.f.width.saturating_sub(c * 4));
        let vis_h = bh.min(self.f.height.saturating_sub(r * 4));

        // 0. If encoding an inter frame and block >= 8×8, evaluate P-frame inter candidates.
        let mut inter_flag_zero_bits = 0.0;
        let mut best_inter: Option<(BlockDecision, f64, Snapshot<S>)> = None;
        if self.f.is_inter_frame {
            let above_ref = if avail_u {
                self.f.ref_frames[self.f.mi(r - 1, c)]
            } else {
                [INTRA_FRAME, NONE]
            };
            let left_ref = if avail_l {
                self.f.ref_frames[self.f.mi(r, c - 1)]
            } else {
                [INTRA_FRAME, NONE]
            };
            let is_inter_ctx = inter::is_inter_ctx(
                avail_u,
                avail_l,
                above_ref[0] <= INTRA_FRAME,
                left_ref[0] <= INTRA_FRAME,
            );
            inter_flag_zero_bits = sym_bits(&self.cdf.is_inter[is_inter_ctx], 0);
            if bw4 >= 2 && bh4 >= 2 && !self.f.active_single_refs.is_empty() {
                let entry_snap = self.snapshot_region(r, c, bw4, bh4);
                let inter_flag_one_bits = sym_bits(&self.cdf.is_inter[is_inter_ctx], 1);
                if let Some((dec, inter_rd, inter_snap_opt)) = self.evaluate_inter_candidates(
                    &entry_snap,
                    above_ref,
                    left_ref,
                    inter_flag_one_bits,
                    vis_w,
                    vis_h,
                ) {
                    let Some(inter_snap) = inter_snap_opt else {
                        self.finalize_block_state(&dec);
                        return (dec, inter_rd);
                    };
                    self.restore_region(r, c, bw4, bh4, &entry_snap);
                    best_inter = Some((dec, inter_rd, inter_snap));
                } else {
                    self.restore_region(r, c, bw4, bh4, &entry_snap);
                }
                self.init_block(r, c, size);
            }
        }

        let y_mode_cdf = if self.f.is_inter_frame {
            self.cdf.y_mode[usize::from(SIZE_GROUP[size])]
        } else {
            let above_y = if avail_u {
                self.f.y_modes[self.f.mi(r - 1, c)]
            } else {
                DC_PRED
            };
            let left_y = if avail_l {
                self.f.y_modes[self.f.mi(r, c - 1)]
            } else {
                DC_PRED
            };
            let above_ctx = usize::from(INTRA_MODE_CONTEXT[usize::from(above_y)]);
            let left_ctx = usize::from(INTRA_MODE_CONTEXT[usize::from(left_y)]);
            self.cdf.intra_frame_y_mode[above_ctx][left_ctx]
        };

        // 1. Pre-screen luma intra modes with fast Hadamard SATD.
        let candidate_y_modes = match self.f.speed {
            SpeedPreset::Fast => FAST_Y_MODES,
            SpeedPreset::Medium | SpeedPreset::Thorough | SpeedPreset::Slow => ALL_Y_MODES,
        };
        let lambda_satd = self.lambda.sqrt() * 2.5;
        let mut y_candidates: Vec<(u8, i32, Option<u8>, f64)> = Vec::with_capacity(14);
        let max_x = self.f.mi_cols * 4;
        let max_y = self.f.mi_rows * 4;
        let screen_w = bw.min(64);
        let screen_h = bh.min(64);
        let screen_tx = usize::from(
            MAX_TX_SIZE_RECT[if bw > 64 || bh > 64 {
                BLOCK_64X64
            } else {
                size
            }],
        );
        for &mode in candidate_y_modes {
            self.b.y_mode = mode;
            self.b.angle_delta_y = 0;
            self.b.filter_intra_mode = None;
            self.predict_luma_for_screen(screen_tx, max_x, max_y);
            let s = satd(
                &self.f.source[0],
                c * 4,
                r * 4,
                &self.f.planes[0],
                screen_w,
                screen_h,
            );
            let mode_bits = sym_bits(&y_mode_cdf, usize::from(mode));
            y_candidates.push((mode, 0, None, s as f64 + lambda_satd * mode_bits));
        }
        y_candidates.sort_by(|a, b| a.3.total_cmp(&b.3));
        let top_k = match self.f.speed {
            SpeedPreset::Fast => 1,
            SpeedPreset::Medium | SpeedPreset::Thorough => {
                if size >= BLOCK_16X16
                    || (y_candidates.len() >= 2 && y_candidates[0].3 * 1.01 < y_candidates[1].3)
                {
                    1
                } else {
                    2
                }
            }
            SpeedPreset::Slow => 3,
        };
        y_candidates.truncate(top_k);

        // Refine angle_delta for the top directional mode and try filter_intra (enabled on Slow
        // only) on DC.
        if self.f.speed != SpeedPreset::Fast {
            if size >= BLOCK_8X8 && predict::is_directional(y_candidates[0].0) {
                let top_dir = y_candidates[0].0;
                let mut best_ad = (0i32, y_candidates[0].3);
                for delta in -3..=3 {
                    if delta == 0 {
                        continue;
                    }
                    self.b.y_mode = top_dir;
                    self.b.angle_delta_y = delta;
                    self.b.filter_intra_mode = None;
                    self.predict_luma_for_screen(screen_tx, max_x, max_y);
                    let s = satd(
                        &self.f.source[0],
                        c * 4,
                        r * 4,
                        &self.f.planes[0],
                        screen_w,
                        screen_h,
                    );
                    let angles = &self.cdf.angle_delta[usize::from(top_dir) - 1];
                    let mode_bits = sym_bits(&y_mode_cdf, usize::from(top_dir))
                        + sym_bits(angles, (delta + 3) as usize);
                    let cost = s as f64 + lambda_satd * mode_bits;
                    if cost < best_ad.1 {
                        best_ad = (delta, cost);
                    }
                }
                if best_ad.0 != 0 {
                    // Without a clear gain, the angle of the mode itself stays the second choice.
                    let refined = (top_dir, best_ad.0, None, best_ad.1);
                    let replaced = std::mem::replace(&mut y_candidates[0], refined);
                    if best_ad.1 > 0.9 * replaced.3 {
                        y_candidates.insert(1, replaced);
                    }
                }
            }
            if self.f.filter_intra && bw.max(bh) <= 32 {
                let mut best_fi: Option<(u8, f64)> = None;
                for fi in 0..5u8 {
                    self.b.y_mode = DC_PRED;
                    self.b.angle_delta_y = 0;
                    self.b.filter_intra_mode = Some(fi);
                    self.predict_luma_for_screen(screen_tx, max_x, max_y);
                    let s = satd(
                        &self.f.source[0],
                        c * 4,
                        r * 4,
                        &self.f.planes[0],
                        screen_w,
                        screen_h,
                    );
                    let fi_bits = sym_bits(&y_mode_cdf, usize::from(DC_PRED)) + 3.0;
                    let cost = s as f64 + lambda_satd * fi_bits;
                    if best_fi.is_none_or(|b| cost < b.1) {
                        best_fi = Some((fi, cost));
                    }
                }
                if let Some((fi, cost)) = best_fi {
                    y_candidates.push((DC_PRED, 0, Some(fi), cost));
                }
            }
        }

        if self.f.repeats.is_some() {
            inter_flag_zero_bits = sym_bits(&self.cdf.intrabc, 0);
            let limit = if lossless {
                f64::INFINITY
            } else {
                0.5 * y_candidates[0].3
            };
            if let Some((dv, vector_bits)) = self.find_copy((vis_w, vis_h), limit) {
                let entry_snap = self.snapshot_region(r, c, bw4, bh4);
                self.init_block(r, c, size);
                self.b.segment_id = self.f.seg_for(r, c);
                if let Some((dec, rd)) = self.evaluate_copy(dv, vector_bits, (vis_w, vis_h)) {
                    let snap = self.snapshot_region(r, c, bw4, bh4);
                    best_inter = Some((dec, rd, snap));
                }
                self.restore_region(r, c, bw4, bh4, &entry_snap);
                self.put_snap(entry_snap);
                self.init_block(r, c, size);
                self.b.segment_id = self.f.seg_for(r, c);
            }
        }

        let mut y_candidates: Vec<_> = y_candidates
            .into_iter()
            .map(|(mode, ad, fi, _)| (mode, ad, fi, None))
            .collect();
        let palette_ctx = self.f.screen_content.then(|| {
            let (row, col) = (r - self.row_start, c - self.col_start);
            self.palettes.ctx(row, col, avail_u, avail_l)
        });
        let palette_flag = palette_ctx
            .filter(|_| palette_size(size))
            .map(|ctx| self.cdf.palette_y_mode[palette_size_ctx(size)][ctx]);
        let mut palette_cost = f64::INFINITY;
        if palette_flag.is_some() {
            if let Some((palette, bits, cost)) = self.search_palette(false) {
                palette_cost = cost;
                y_candidates.push((DC_PRED, 0, None, Some((Arc::new(palette), bits))));
            }
        }

        // 2. Full RD evaluation of top luma (mode, tx_size, tx_type) candidates.
        let max_rect = usize::from(MAX_TX_SIZE_RECT[size]);
        let max_tx_depth = if lossless || !self.f.tx_mode_select || size == BLOCK_4X4 {
            0
        } else if MAX_TX_DEPTH[size] == 1 {
            1
        } else if self.f.speed == SpeedPreset::Slow {
            2
        } else if size > BLOCK_32X32 || (bw != bh && !lossless) {
            0
        } else {
            1
        };

        // Medium gives up a block of 32x32 whose first try has a larger error, as its quarters
        // nearly always do better. On the graphics of 5 pictures, 95% of these blocks are given up
        // for files 0.1% larger.
        let hasty = self.f.speed == SpeedPreset::Medium && !lossless && !self.f.is_inter_frame;
        let far = if hasty && size == BLOCK_32X32 {
            self.far_error() * (vis_w * vis_h) as f64
        } else {
            f64::INFINITY
        };
        let close_copy = matches!(&best_inter, Some((dec, ..)) if dec.luma_mse <= self.far_error());
        let single_luma = y_candidates.len() == 1 && max_tx_depth == 0;
        let blk_snap = (!single_luma).then(|| self.snapshot_luma(r, c, bw4, bh4));
        let mut best_luma_rd = f64::INFINITY;
        let mut best_luma_sse = 0u64;
        let mut best_y_mode = DC_PRED;
        let mut best_ad_y = 0;
        let mut best_fi = None;
        let mut best_palette = None;
        let mut best_tx_size = if lossless { 0 } else { max_rect };
        let mut best_tx_depth = 0usize;
        let mut best_y_txbs: Vec<TxBlock> = Vec::new();
        let mut best_y_snap: Option<Snapshot<S>> = None;

        for (cand_idx, (y_mode, ad_y, fi_mode, palette)) in y_candidates.into_iter().enumerate() {
            let mut cur_tx = if lossless { 0 } else { max_rect };
            for depth in 0..=max_tx_depth {
                if depth > 0 {
                    cur_tx = usize::from(SPLIT_TX_SIZE[cur_tx]);
                }
                if !single_luma && (cand_idx > 0 || depth > 0) {
                    self.restore_luma(r, c, bw4, bh4, blk_snap.as_ref().unwrap());
                }
                self.b.y_mode = y_mode;
                self.b.angle_delta_y = ad_y;
                self.b.filter_intra_mode = fi_mode;
                self.b.palettes[0] = palette.as_ref().map(|(p, _)| Arc::clone(p));
                self.b.tx_size = cur_tx;
                self.b.tx_depth = depth;
                let (txbs, coeff_bits) = self.analyse_luma();
                let (sse, psy) = block_sse_psy(
                    &self.f.source[0],
                    &self.f.planes[0],
                    c * 4,
                    r * 4,
                    vis_w,
                    vis_h,
                );
                let mut header_bits = sym_bits(&y_mode_cdf, usize::from(y_mode));
                if size >= BLOCK_8X8 && predict::is_directional(y_mode) {
                    header_bits += sym_bits(
                        &self.cdf.angle_delta[usize::from(y_mode) - 1],
                        (ad_y + 3) as usize,
                    );
                }
                if let Some(cdf) = palette_flag.filter(|_| y_mode == DC_PRED) {
                    header_bits += sym_bits(&cdf, usize::from(palette.is_some()));
                }
                if let Some((_, bits)) = &palette {
                    header_bits += bits;
                } else if self.f.filter_intra && y_mode == DC_PRED && bw.max(bh) <= 32 {
                    header_bits +=
                        sym_bits(&self.cdf.filter_intra[size], usize::from(fi_mode.is_some()));
                    if let Some(m) = fi_mode {
                        header_bits += sym_bits(&self.cdf.filter_intra_mode, usize::from(m));
                    }
                }
                if !lossless && size > BLOCK_4X4 && self.f.tx_mode_select {
                    let tx_ctx = self.tx_size_ctx();
                    let cdf = match MAX_TX_DEPTH[size] {
                        4 => &self.cdf.tx_64x64[tx_ctx][..],
                        3 => &self.cdf.tx_32x32[tx_ctx][..],
                        2 => &self.cdf.tx_16x16[tx_ctx][..],
                        _ => &self.cdf.tx_8x8[tx_ctx][..],
                    };
                    header_bits += sym_bits(cdf, depth);
                }
                let psy_cost = 0.5 * self.lambda.sqrt() * (psy as f64);
                let rd = sse as f64 + psy_cost + self.lambda * (header_bits + coeff_bits);
                if rd < best_luma_rd {
                    best_luma_rd = rd;
                    best_luma_sse = sse;
                    best_y_mode = y_mode;
                    best_ad_y = ad_y;
                    best_fi = fi_mode;
                    best_palette.clone_from(&self.b.palettes[0]);
                    best_tx_size = cur_tx;
                    best_tx_depth = depth;
                    best_y_txbs = txbs;
                    if !single_luma {
                        if let Some(old) = best_y_snap.replace(self.snapshot_luma(r, c, bw4, bh4)) {
                            self.put_snap(old);
                        }
                    }
                }
                let first = cand_idx == 0 && depth == 0;
                if first && sse as f64 > far && !close_copy && palette_cost > rd {
                    return (BlockDecision::default(), f64::INFINITY);
                }
                // A block of 32x32 that is far from the source will be split.
                let coarse = size == BLOCK_32X32
                    && best_luma_sse as f64 > 0.02 * self.q_step_sq * (vis_w * vis_h) as f64;
                if self.f.speed == SpeedPreset::Medium
                    && (cand_idx > 0 || coarse || best_y_txbs.iter().all(|t| t.eob == 0))
                {
                    break;
                }
            }
        }

        if let Some(snap) = blk_snap {
            self.put_snap(snap);
        }
        if let Some(snap) = best_y_snap {
            self.restore_luma(r, c, bw4, bh4, &snap);
            self.put_snap(snap);
        }
        self.b.y_mode = best_y_mode;
        self.b.angle_delta_y = best_ad_y;
        self.b.filter_intra_mode = best_fi;
        self.b.palettes[0] = best_palette;
        self.b.tx_size = best_tx_size;
        self.b.tx_depth = best_tx_depth;

        // 3. Select chroma mode (including CfL) with luma reconstruction finalized.
        let mut all_txbs = best_y_txbs;
        let mut chroma_rd = 0.0;
        let mut best_uv_mode = DC_PRED;
        let mut best_ad_uv = 0;
        let mut best_uv_palette = None;
        let mut best_cfl_u = 0i32;
        let mut best_cfl_v = 0i32;
        if has_chroma {
            let cfl_allowed = if lossless {
                SUBSAMPLED_SIZE[size][self.f.sub_x][self.f.sub_y] == BLOCK_4X4 as u8
            } else {
                bw.max(bh) <= 32
            };
            let ym = usize::from(best_y_mode);
            let mut uv_cdf = [0u16; 16];
            {
                let s = if cfl_allowed {
                    &self.cdf.uv_mode_cfl_allowed[ym][..]
                } else {
                    &self.cdf.uv_mode_cfl_not_allowed[ym][..]
                };
                uv_cdf[..s.len()].copy_from_slice(s);
            }

            let (cw, ch) = ((bw >> self.f.sub_x).max(4), (bh >> self.f.sub_y).max(4));
            let (cx0, cy0) = ((c >> self.f.sub_x) * 4, (r >> self.f.sub_y) * 4);
            let fw_uv = (self.f.width + self.f.sub_x) >> self.f.sub_x;
            let fh_uv = (self.f.height + self.f.sub_y) >> self.f.sub_y;
            let vis_cw = cw.min(fw_uv.saturating_sub(cx0));
            let vis_ch = ch.min(fh_uv.saturating_sub(cy0));

            let mut uv_candidates: Vec<(u8, i32)> = Vec::with_capacity(6);
            if self.f.speed == SpeedPreset::Fast {
                uv_candidates.push((DC_PRED, 0));
                if best_y_mode <= 12 && best_y_mode != DC_PRED {
                    uv_candidates.push((best_y_mode, 0));
                }
                if cfl_allowed {
                    uv_candidates.push((UV_CFL_PRED, 0));
                }
            } else {
                let uv_screen_tx = self.plane_tx_size(1);
                let uv_max_x = (self.f.mi_cols * 4) >> self.f.sub_x;
                let uv_max_y = (self.f.mi_rows * 4) >> self.f.sub_y;
                if cx0 < uv_max_x && cy0 < uv_max_y {
                    let sw = cw.min(usize::from(TX_WIDTH[uv_screen_tx]));
                    let sh = ch.min(usize::from(TX_HEIGHT[uv_screen_tx]));
                    let mut modes: Vec<(u8, i32)> = Vec::with_capacity(16);
                    if self.f.speed == SpeedPreset::Medium {
                        modes.extend([0, 1, 2, 9, 12].map(|m| (m, 0)));
                    } else {
                        modes.extend(ALL_UV_MODES.iter().map(|&m| (m, 0)));
                    }
                    if !modes.contains(&(best_y_mode, 0)) {
                        modes.push((best_y_mode, 0));
                    }
                    if best_ad_y != 0 {
                        modes.push((best_y_mode, best_ad_y));
                    }
                    let mut scored: Vec<_> = modes
                        .into_iter()
                        .map(|(mode, delta)| {
                            self.b.uv_mode = mode;
                            self.b.angle_delta_uv = delta;
                            let sad: u64 = (1..3)
                                .map(|p| {
                                    self.predict(
                                        p,
                                        cx0,
                                        cy0,
                                        uv_screen_tx,
                                        0,
                                        0,
                                        uv_max_x,
                                        uv_max_y,
                                    );
                                    let (source, plane) = (&self.f.source[p], &self.f.planes[p]);
                                    block_sad(source, cx0, cy0, plane, sw, sh)
                                })
                                .sum();
                            ((mode, delta), sad)
                        })
                        .collect();
                    scored.sort_by_key(|&(_, s)| s);
                    let keep = if self.f.speed == SpeedPreset::Medium {
                        1
                    } else {
                        3
                    };
                    uv_candidates.extend(scored.iter().take(keep).map(|&(m, _)| m));
                }
                if !uv_candidates.contains(&(DC_PRED, 0)) {
                    uv_candidates.push((DC_PRED, 0));
                }
                if cfl_allowed {
                    uv_candidates.push((UV_CFL_PRED, 0));
                }
            }

            let cfl_alphas = if uv_candidates.contains(&(UV_CFL_PRED, 0)) {
                let (au, av) = self.estimate_cfl_alphas();
                if au == 0 && av == 0 {
                    uv_candidates.retain(|&(m, _)| m != UV_CFL_PRED);
                }
                (au, av)
            } else {
                (0, 0)
            };

            let mut uv_candidates: Vec<_> = uv_candidates.into_iter().map(|m| (m, None)).collect();
            if palette_flag.is_some() {
                if let Some((palette, bits, _)) = self.search_palette(true) {
                    uv_candidates.push(((DC_PRED, 0), Some((Arc::new(palette), bits))));
                }
            }
            let single_uv = uv_candidates.len() == 1;
            let after_y_snap = (!single_uv).then(|| self.snapshot_chroma(r, c, bw4, bh4));
            let mut best_uv_rd = f64::INFINITY;
            let mut best_uv_txbs = Vec::new();
            let mut best_uv_snap: Option<Snapshot<S>> = None;
            let n_uv = uv_candidates.len();

            for (uv_idx, ((uv_mode, delta), palette)) in uv_candidates.into_iter().enumerate() {
                if !single_uv && uv_idx > 0 {
                    self.restore_chroma(r, c, bw4, bh4, after_y_snap.as_ref().unwrap());
                }
                self.b.uv_mode = uv_mode;
                self.b.angle_delta_uv = delta;
                self.b.palettes[1] = palette.as_ref().map(|(p, _)| Arc::clone(p));
                if uv_mode == UV_CFL_PRED {
                    self.b.cfl_alpha_u = cfl_alphas.0;
                    self.b.cfl_alpha_v = cfl_alphas.1;
                } else {
                    self.b.cfl_alpha_u = 0;
                    self.b.cfl_alpha_v = 0;
                }
                let (uv_txbs, uv_coeff_bits) = self.analyse_chroma();
                let sse_u = block_sse(
                    &self.f.source[1],
                    &self.f.planes[1],
                    cx0,
                    cy0,
                    vis_cw,
                    vis_ch,
                );
                let sse_v = block_sse(
                    &self.f.source[2],
                    &self.f.planes[2],
                    cx0,
                    cy0,
                    vis_cw,
                    vis_ch,
                );
                let mut uv_bits = sym_bits(&uv_cdf, usize::from(uv_mode)) + uv_coeff_bits;
                if palette_flag.is_some() && uv_mode == DC_PRED {
                    let ctx = usize::from(self.b.palettes[0].is_some());
                    let cdf = &self.cdf.palette_uv_mode[ctx];
                    uv_bits += sym_bits(cdf, usize::from(palette.is_some()));
                }
                uv_bits += palette.as_ref().map_or(0.0, |(_, bits)| *bits);
                if uv_mode == UV_CFL_PRED {
                    uv_bits += self.cfl_alpha_bits(self.b.cfl_alpha_u, self.b.cfl_alpha_v);
                }
                if size >= BLOCK_8X8 && predict::is_directional(uv_mode) {
                    let angles = &self.cdf.angle_delta[usize::from(uv_mode) - 1];
                    uv_bits += sym_bits(angles, (delta + 3) as usize);
                }
                let rd = (sse_u + sse_v) as f64 + self.lambda * uv_bits;
                if rd < best_uv_rd {
                    best_uv_rd = rd;
                    best_uv_mode = uv_mode;
                    best_ad_uv = delta;
                    best_uv_palette.clone_from(&self.b.palettes[1]);
                    best_cfl_u = self.b.cfl_alpha_u;
                    best_cfl_v = self.b.cfl_alpha_v;
                    best_uv_txbs = uv_txbs;
                    if !single_uv && uv_idx + 1 < n_uv {
                        if let Some(old) =
                            best_uv_snap.replace(self.snapshot_chroma(r, c, bw4, bh4))
                        {
                            self.put_snap(old);
                        }
                    } else if let Some(old) = best_uv_snap.take() {
                        self.put_snap(old);
                    }
                }
            }
            if let Some(snap) = after_y_snap {
                self.put_snap(snap);
            }
            if let Some(snap) = best_uv_snap {
                self.restore_chroma(r, c, bw4, bh4, &snap);
                self.put_snap(snap);
            }
            all_txbs.extend(best_uv_txbs);
            chroma_rd = best_uv_rd;
        }
        self.b.uv_mode = best_uv_mode;
        self.b.angle_delta_uv = best_ad_uv;
        self.b.palettes[1] = best_uv_palette;
        self.b.cfl_alpha_u = best_cfl_u;
        self.b.cfl_alpha_v = best_cfl_v;

        // 4. Write skip / mode / size arrays into FrameState and reorder `txbs` into decoder order.
        let skip = all_txbs.iter().all(|t| t.eob == 0);
        let skip_ctx = usize::from(avail_u && self.f.skips[self.f.mi(r - 1, c)])
            + usize::from(avail_l && self.f.skips[self.f.mi(r, c - 1)]);
        let skip_bits = sym_bits(&self.cdf.skip[skip_ctx], usize::from(skip));

        let intra_rd = best_luma_rd + chroma_rd + self.lambda * (skip_bits + inter_flag_zero_bits);
        if let Some((inter_dec, inter_rd, inter_snap)) = best_inter {
            if inter_rd < intra_rd {
                self.restore_region(r, c, bw4, bh4, &inter_snap);
                self.finalize_block_state(&inter_dec);
                return (inter_dec, inter_rd);
            }
        }

        let dec = BlockDecision {
            row: r,
            col: c,
            size,
            bw4,
            bh4,
            has_chroma,
            avail_u,
            avail_l,
            is_inter: false,
            ref_frame: [INTRA_FRAME, NONE],
            ref_mv_idx: 0,
            mvs: [[0, 0], [0, 0]],
            y_mode: best_y_mode,
            angle_delta_y: best_ad_y,
            uv_mode: best_uv_mode,
            cfl_alpha_u: best_cfl_u,
            cfl_alpha_v: best_cfl_v,
            angle_delta_uv: best_ad_uv,
            filter_intra_mode: best_fi,
            palettes: self.b.palettes.clone(),
            tx_size: best_tx_size,
            tx_depth: best_tx_depth,
            txbs: all_txbs,
            skip,
            skip_mode: false,
            comp_idx: 1,
            segment_id: self.b.segment_id,
            luma_mse: best_luma_sse as f64 / (vis_w * vis_h).max(1) as f64,
        };
        self.finalize_block_state(&dec);
        (dec, intra_rd)
    }

    /// The squared error of a sample over which a large block is not worth its trials.
    fn far_error(&self) -> f64 {
        self.lambda * if self.f.screen_content { 0.3 } else { 1.0 }
    }

    /// A palette to try for the current block, for U and V or for Y, with its bits and its cost
    /// without a residual.
    fn search_palette(&self, chroma: bool) -> Option<(Palette, f64, f64)> {
        let b = &self.b;
        let plane = usize::from(chroma);
        let (sx, sy) = self.f.sub(plane);
        let at = ((b.col >> sx) * 4, (b.row >> sy) * 4);
        let size = (((b.bw4 * 4) >> sx).max(4), ((b.bh4 * 4) >> sy).max(4));
        let coded = (
            size.0.min(((self.f.mi_cols * 4) >> sx) - at.0),
            size.1.min(((self.f.mi_rows * 4) >> sy) - at.1),
        );
        let planes = if chroma { 1..3 } else { 0..1 };
        let colors = Colors::new(&self.f.source[planes], at, size, coded)?;
        let (row, col) = (b.row - self.row_start, b.col - self.col_start);
        let cache = self.palettes.cache(plane, row, col, b.avail_u, b.avail_l);
        let size_ctx = palette_size_ctx(b.size);
        // The estimate misses a part of what the indices cost.
        colors.best_palette(self.lambda, &cache, |p| {
            1.15 * p.bits(&self.cdf, size_ctx, &cache, self.f.bit_depth)
        })
    }

    fn finalize_block_state(&mut self, dec: &BlockDecision) {
        if self.f.screen_content {
            let at = (dec.row - self.row_start, dec.col - self.col_start);
            let palettes = dec.palettes.each_ref().map(Option::as_deref);
            self.palettes.fill(at, (dec.bw4, dec.bh4), palettes);
        }
        if dec.skip {
            self.reset_block_context();
        } else {
            self.update_block_context(&dec.txbs);
        }
        let tx_u8 = dec.tx_size as u8;
        for row in dec.row..dec.row + dec.bh4 {
            let i = self.f.mi(row, dec.col);
            self.f.y_modes[i..i + dec.bw4].fill(dec.y_mode);
            if !dec.is_inter && dec.has_chroma {
                self.f.uv_modes[i..i + dec.bw4].fill(dec.uv_mode);
            }
            if self.f.has_vectors() {
                self.f.is_inters[i..i + dec.bw4].fill(dec.is_inter);
                if self.f.is_inter_frame {
                    self.f.skip_modes[i..i + dec.bw4].fill(dec.skip_mode);
                }
                self.f.ref_frames[i..i + dec.bw4].fill(dec.ref_frame);
                if self.f.enable_jnt_comp {
                    self.f.compound_idxs[i..i + dec.bw4].fill(dec.comp_idx);
                }
                if dec.is_inter {
                    self.f.mvs[i..i + dec.bw4].fill(dec.mvs);
                }
            }
            self.f.skips[i..i + dec.bw4].fill(dec.skip);
            self.f.mi_sizes[i..i + dec.bw4].fill(dec.size as u8);
            self.f.tx_sizes[i..i + dec.bw4].fill(tx_u8);
            self.f.lf_tx_sizes[0][i..i + dec.bw4].fill(tx_u8);
        }
        if dec.skip_mode {
            let sr0 = dec.row & 15;
            let sc0 = dec.col & 15;
            for row in &mut self.block_decoded[0][sr0 + 1..sr0 + 1 + dec.bh4] {
                row[sc0 + 1..sc0 + 1 + dec.bw4].fill(true);
            }
            if dec.has_chroma {
                for plane in 1..=2 {
                    let (sx, sy) = self.f.sub(plane);
                    let uv_size = usize::from(SUBSAMPLED_SIZE[dec.size][sx][sy]);
                    let mut uv_tx = usize::from(MAX_TX_SIZE_RECT[uv_size]);
                    if TX_WIDTH[uv_tx] == 64 || TX_HEIGHT[uv_tx] == 64 {
                        uv_tx = if TX_WIDTH[uv_tx] == 16 {
                            TX_16X32
                        } else if TX_HEIGHT[uv_tx] == 16 {
                            TX_32X16
                        } else {
                            3
                        };
                    }
                    let r0 = dec.row >> sy;
                    let c0 = dec.col >> sx;
                    let pw = (dec.bw4 >> sx).max(1);
                    let ph = (dec.bh4 >> sy).max(1);
                    let sr = (dec.row & 15) >> sy;
                    let sc = (dec.col & 15) >> sx;
                    for row in &mut self.block_decoded[plane][sr + 1..sr + 1 + ph] {
                        row[sc + 1..sc + 1 + pw].fill(true);
                    }
                    for dy in 0..ph {
                        let start = self.f.lf_mi(plane, r0 + dy, c0);
                        self.f.lf_tx_sizes[plane][start..start + pw].fill(uv_tx as u8);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_inter_candidates(
        &mut self,
        entry_snap: &RegionSnapshot<S>,
        above_ref: [i8; 2],
        left_ref: [i8; 2],
        is_inter_one_bits: f64,
        vis_w: usize,
        vis_h: usize,
    ) -> Option<(BlockDecision, f64, Option<Snapshot<S>>)> {
        let (r, c, size, bw4, bh4) = (self.b.row, self.b.col, self.b.size, self.b.bw4, self.b.bh4);
        let (bw, bh) = (4 * bw4, 4 * bh4);
        let has_chroma = self.b.has_chroma;
        let lossless = self.f.base_q_idx == 0;
        let tx_size = if lossless {
            0
        } else {
            usize::from(MAX_TX_SIZE_RECT[size])
        };
        let (sx, sy) = (self.f.sub_x, self.f.sub_y);
        let (cw, ch) = ((bw >> sx).max(4), (bh >> sy).max(4));
        let (cx0, cy0) = ((c >> sx) * 4, (r >> sy) * 4);
        let fw_uv = (self.f.width + sx) >> sx;
        let fh_uv = (self.f.height + sy) >> sy;
        let vis_cw = cw.min(fw_uv.saturating_sub(cx0));
        let vis_ch = ch.min(fh_uv.saturating_sub(cy0));
        let skip_mode_ctx = usize::from(self.b.avail_u && self.f.skip_modes[self.f.mi(r - 1, c)])
            + usize::from(self.b.avail_l && self.f.skip_modes[self.f.mi(r, c - 1)]);
        let skip_mode_allowed = self.f.skip_mode_frames.is_some() && bw4.min(bh4) >= 2;
        let skip_mode_zero_bits = if skip_mode_allowed {
            sym_bits(&self.cdf.skip_mode[skip_mode_ctx], 0)
        } else {
            0.0
        };
        let skip_ctx = usize::from(self.b.avail_u && self.f.skips[self.f.mi(r - 1, c)])
            + usize::from(self.b.avail_l && self.f.skips[self.f.mi(r, c - 1)]);
        let sign_bias = self.f.ref_frame_sign_bias;
        let reference_select = self.f.reference_select;
        let single_refs = self.f.active_single_refs.clone();
        let comp_pairs = self.f.active_comp_pairs.clone();

        let (clean_sm_mse, clean_inter_mse, intra_skip_mse) = match self.f.speed {
            SpeedPreset::Fast => (
                0.04 * self.q_step_sq,
                0.06 * self.q_step_sq,
                0.10 * self.q_step_sq,
            ),
            SpeedPreset::Medium | SpeedPreset::Thorough => (
                0.02 * self.q_step_sq,
                0.03 * self.q_step_sq,
                0.05 * self.q_step_sq,
            ),
            SpeedPreset::Slow => (
                0.01 * self.q_step_sq,
                0.015 * self.q_step_sq,
                0.025 * self.q_step_sq,
            ),
        };

        let above_cidx = if self.f.enable_jnt_comp && self.b.avail_u {
            self.f.compound_idxs[self.f.mi(r - 1, c)]
        } else {
            1
        };
        let left_cidx = if self.f.enable_jnt_comp && self.b.avail_l {
            self.f.compound_idxs[self.f.mi(r, c - 1)]
        } else {
            1
        };

        let eval_one = |this: &mut Self,
                        idx: usize,
                        best_rd: f64,
                        ref_frame: [i8; 2],
                        refs: [&RefBuffer; 2],
                        stack: &MvStack,
                        ref_bits: f64,
                        mode: u8,
                        ref_mv_idx: usize,
                        mvs: [[i32; 2]; 2],
                        comp_idx: u8,
                        comp_weights: Option<(i32, i32)>|
         -> (BlockDecision, f64, u64) {
            if idx > 0 {
                this.restore_region(r, c, bw4, bh4, entry_snap);
            }
            let compound = ref_frame[1] > INTRA_FRAME;
            this.b.is_inter = true;
            this.b.y_mode = mode;
            this.b.uv_mode = DC_PRED;
            this.b.filter_intra_mode = None;
            this.b.tx_size = tx_size;
            this.b.tx_depth = 0;

            if compound {
                inter::predict_compound_plane_weighted(
                    refs,
                    0,
                    sx,
                    sy,
                    c * 4,
                    r * 4,
                    bw,
                    bh,
                    mvs,
                    comp_weights,
                    &mut this.f.planes[0],
                );
            } else {
                inter::predict_inter_plane(
                    refs[0],
                    0,
                    sx,
                    sy,
                    c * 4,
                    r * 4,
                    bw,
                    bh,
                    mvs[0],
                    &mut this.f.planes[0],
                );
            }
            let mode_bits = inter::inter_mode_bits(&this.cdf, stack, compound, mode, ref_mv_idx);
            let pred_pos = if stack.count <= 1 { 0 } else { ref_mv_idx };
            let list0_new = matches!(mode, NEWMV | NEW_NEWMV | NEW_NEARESTMV | NEW_NEARMV);
            let list1_new = matches!(mode, NEW_NEWMV | NEAREST_NEWMV | NEAR_NEWMV);
            let mut mv_delta_bits = 0.0;
            if list0_new {
                let pred0 = stack.mvs[pred_pos][0];
                mv_delta_bits +=
                    inter::mv_bits(&this.cdf, [mvs[0][0] - pred0[0], mvs[0][1] - pred0[1]]);
            }
            if list1_new {
                let pred1 = stack.mvs[pred_pos][1];
                mv_delta_bits +=
                    inter::mv_bits(&this.cdf, [mvs[1][0] - pred1[0], mvs[1][1] - pred1[1]]);
            }
            let comp_idx_bits = if this.f.enable_jnt_comp && compound {
                let ctx = inter::compound_idx_ctx(
                    &this.f.ref_order_hints,
                    this.f.order_hint,
                    ref_frame,
                    this.b.avail_u,
                    this.b.avail_l,
                    above_ref,
                    left_ref,
                    above_cidx,
                    left_cidx,
                );
                sym_bits(&this.cdf.compound_idx[ctx], usize::from(comp_idx))
            } else {
                0.0
            };
            let hdr_bits = skip_mode_zero_bits
                + is_inter_one_bits
                + ref_bits
                + mode_bits
                + mv_delta_bits
                + comp_idx_bits;

            let split_tx = usize::from(SPLIT_TX_SIZE[tx_size]);
            let can_split_tx =
                this.f.tx_mode_select && !lossless && size > BLOCK_4X4 && split_tx != tx_size;
            let pred_y_backup = if can_split_tx {
                let mut buf = Vec::with_capacity(bw * bh);
                let p0 = &this.f.planes[0];
                for y in 0..bh {
                    let s = p0.idx(c * 4, r * 4 + y);
                    buf.extend_from_slice(&p0.data[s..s + bw]);
                }
                Some(buf)
            } else {
                None
            };
            let (mut luma_txbs, mut luma_bits) = this.analyse_luma();
            let mut sse_y = block_sse(
                &this.f.source[0],
                &this.f.planes[0],
                c * 4,
                r * 4,
                vis_w,
                vis_h,
            );
            let mut chosen_tx_size = tx_size;
            let mut chosen_tx_depth = 0usize;
            let luma_skip = luma_txbs.iter().all(|t| t.eob == 0);
            let luma_rd0 = sse_y as f64 + this.lambda * (hdr_bits + luma_bits);
            let try_split_tx = match this.f.speed {
                SpeedPreset::Fast => false,
                SpeedPreset::Medium | SpeedPreset::Thorough => {
                    !luma_skip && (best_rd.is_infinite() || luma_rd0 < best_rd * 1.2)
                }
                SpeedPreset::Slow => {
                    !luma_skip || (sse_y as f64 > (vis_w * vis_h) as f64 * 0.25 * this.q_step_sq)
                }
            };
            if try_split_tx && let Some(pred_y) = pred_y_backup {
                let split_penalty = 1.5;
                let rd0 = sse_y as f64 + this.lambda * luma_bits;
                let mut recon_y_backup = Vec::with_capacity(bw * bh);
                {
                    let p0 = &this.f.planes[0];
                    for y in 0..bh {
                        let s = p0.idx(c * 4, r * 4 + y);
                        recon_y_backup.extend_from_slice(&p0.data[s..s + bw]);
                    }
                }
                // Restore luma prediction and test split transform size (`tx_depth = 1`).
                {
                    let p0 = &mut this.f.planes[0];
                    for y in 0..bh {
                        let s = p0.idx(c * 4, r * 4 + y);
                        p0.data[s..s + bw].copy_from_slice(&pred_y[y * bw..(y + 1) * bw]);
                    }
                }
                this.b.tx_size = split_tx;
                this.b.tx_depth = 1;
                let (split_txbs, split_bits) = this.analyse_luma();
                let split_sse = block_sse(
                    &this.f.source[0],
                    &this.f.planes[0],
                    c * 4,
                    r * 4,
                    vis_w,
                    vis_h,
                );
                let rd1 = split_sse as f64 + this.lambda * (split_bits + split_penalty);
                if !split_txbs.iter().all(|t| t.eob == 0) && rd1 < rd0 {
                    luma_txbs = split_txbs;
                    luma_bits = split_bits + split_penalty;
                    sse_y = split_sse;
                    chosen_tx_size = split_tx;
                    chosen_tx_depth = 1;
                } else {
                    // Restore depth-0 luma reconstruction without re-running `analyse_luma`.
                    let p0 = &mut this.f.planes[0];
                    for y in 0..bh {
                        let s = p0.idx(c * 4, r * 4 + y);
                        p0.data[s..s + bw].copy_from_slice(&recon_y_backup[y * bw..(y + 1) * bw]);
                    }
                }
            }
            let luma_min_rd = sse_y as f64 + this.lambda * (hdr_bits + luma_bits);
            if !best_rd.is_infinite() && luma_min_rd >= best_rd {
                return (
                    BlockDecision {
                        row: r,
                        col: c,
                        size,
                        bw4,
                        bh4,
                        has_chroma,
                        avail_u: this.b.avail_u,
                        avail_l: this.b.avail_l,
                        is_inter: true,
                        ref_frame,
                        ref_mv_idx,
                        mvs,
                        y_mode: mode,
                        angle_delta_y: 0,
                        uv_mode: DC_PRED,
                        cfl_alpha_u: 0,
                        cfl_alpha_v: 0,
                        angle_delta_uv: 0,
                        filter_intra_mode: None,
                        palettes: [None, None],
                        tx_size: chosen_tx_size,
                        tx_depth: chosen_tx_depth,
                        txbs: Vec::new(),
                        skip: true,
                        skip_mode: false,
                        comp_idx,
                        segment_id: 0,
                        luma_mse: f64::INFINITY,
                    },
                    f64::INFINITY,
                    u64::MAX,
                );
            }
            let (mut all_txbs, mut coeff_bits) = (luma_txbs, luma_bits);
            let mut sse_uv = 0u64;
            if has_chroma {
                for plane in [1usize, 2usize] {
                    let plane_size = this.residual_size(size, plane);
                    let n4w = usize::from(NUM_4X4_BLOCKS_WIDE[plane_size]);
                    let n4h = usize::from(NUM_4X4_BLOCKS_HIGH[plane_size]);
                    let (mut cand_row, mut cand_col) = ((r >> sy) << sy, (c >> sx) << sx);
                    let (mut pred_w, mut pred_h) = ((4 * bw4) >> sx, (4 * bh4) >> sy);
                    if pred_w < n4w * 4 || pred_h < n4h * 4 {
                        let some_use_intra = (0..n4h << sy).any(|dr| {
                            (0..n4w << sx).any(|dc| {
                                let (rr, cc) = (cand_row + dr, cand_col + dc);
                                !(rr >= r && cc >= c)
                                    && this.f.ref_frames[this.f.mi(rr, cc)][0] == INTRA_FRAME
                            })
                        });
                        if some_use_intra {
                            (pred_w, pred_h) = (n4w * 4, n4h * 4);
                            (cand_row, cand_col) = (r, c);
                        }
                    }
                    for (dr, y) in (0..n4h * 4).step_by(pred_h).enumerate() {
                        for (dc, x) in (0..n4w * 4).step_by(pred_w).enumerate() {
                            let (rr, cc) = (cand_row + dr, cand_col + dc);
                            let (sub_refs, sub_mvs) = if rr >= r && cc >= c {
                                (ref_frame, mvs)
                            } else {
                                let mi = this.f.mi(rr, cc);
                                (this.f.ref_frames[mi], this.f.mvs[mi])
                            };
                            let sub_comp = sub_refs[1] > INTRA_FRAME;
                            let r0 = this.f.ref_frames_buf[sub_refs[0] as usize]
                                .as_deref()
                                .unwrap();
                            if sub_comp {
                                let r1 = this.f.ref_frames_buf[sub_refs[1] as usize]
                                    .as_deref()
                                    .unwrap();
                                let sub_w = if rr >= r && cc >= c {
                                    comp_weights
                                } else if this.f.enable_jnt_comp
                                    && this.f.compound_idxs[this.f.mi(rr, cc)] == 0
                                {
                                    Some(inter::distance_weights(
                                        &this.f.ref_order_hints,
                                        this.f.order_hint,
                                        sub_refs,
                                    ))
                                } else {
                                    None
                                };
                                inter::predict_compound_plane_weighted(
                                    [r0, r1],
                                    plane,
                                    sx,
                                    sy,
                                    cx0 + x,
                                    cy0 + y,
                                    pred_w,
                                    pred_h,
                                    sub_mvs,
                                    sub_w,
                                    &mut this.f.planes[plane],
                                );
                            } else {
                                inter::predict_inter_plane(
                                    r0,
                                    plane,
                                    sx,
                                    sy,
                                    cx0 + x,
                                    cy0 + y,
                                    pred_w,
                                    pred_h,
                                    sub_mvs[0],
                                    &mut this.f.planes[plane],
                                );
                            }
                        }
                    }
                }
                let (uv_txbs, uv_bits) = this.analyse_chroma();
                all_txbs.extend(uv_txbs);
                coeff_bits += uv_bits;
                sse_uv += block_sse(
                    &this.f.source[1],
                    &this.f.planes[1],
                    cx0,
                    cy0,
                    vis_cw,
                    vis_ch,
                );
                sse_uv += block_sse(
                    &this.f.source[2],
                    &this.f.planes[2],
                    cx0,
                    cy0,
                    vis_cw,
                    vis_ch,
                );
            }
            let skip = all_txbs.iter().all(|t| t.eob == 0);
            let skip_bits = sym_bits(&this.cdf.skip[skip_ctx], usize::from(skip));
            let total_bits = hdr_bits + coeff_bits + skip_bits;
            let rd = (sse_y + sse_uv) as f64 + this.lambda * total_bits;
            let final_tx_size = if skip { tx_size } else { chosen_tx_size };
            let final_tx_depth = if skip { 0 } else { chosen_tx_depth };
            let dec = BlockDecision {
                row: r,
                col: c,
                size,
                bw4,
                bh4,
                has_chroma,
                avail_u: this.b.avail_u,
                avail_l: this.b.avail_l,
                is_inter: true,
                ref_frame,
                ref_mv_idx,
                mvs,
                y_mode: mode,
                angle_delta_y: 0,
                uv_mode: DC_PRED,
                cfl_alpha_u: 0,
                cfl_alpha_v: 0,
                angle_delta_uv: 0,
                filter_intra_mode: None,
                palettes: [None, None],
                tx_size: final_tx_size,
                tx_depth: final_tx_depth,
                txbs: all_txbs,
                skip,
                skip_mode: false,
                comp_idx,
                segment_id: 0,
                luma_mse: sse_y as f64 / (vis_w * vis_h).max(1) as f64,
            };
            (dec, rd, sse_y + sse_uv)
        };

        let mut best: Option<(BlockDecision, f64, Snapshot<S>)> = None;
        let mut cand_idx = 0usize;
        let mut best_single_mv = [[0i32; 2]; 8];
        let lambda_sad = self.lambda.sqrt() * 2.0;

        // Evaluate zero-residual `skip_mode` first so clean bidirectional blocks exit immediately.
        if let Some(sm_frames) = self.f.skip_mode_frames
            && bw4.min(bh4) >= 2
            && let (Some(ref0), Some(ref1)) = (
                self.f.ref_frames_buf[sm_frames[0] as usize]
                    .as_ref()
                    .map(Arc::clone),
                self.f.ref_frames_buf[sm_frames[1] as usize]
                    .as_ref()
                    .map(Arc::clone),
            )
        {
            let sm_stack = {
                let grid = MiGrid {
                    mi_rows: self.f.mi_rows,
                    mi_cols: self.f.mi_cols,
                    mi_row0: self.f.mi_row0,
                    mi_col0: self.f.mi_col0,
                    mi_stride: self.f.mi_stride,
                    row_start: self.row_start,
                    row_end: self.row_end,
                    col_start: self.col_start,
                    col_end: self.col_end,
                    is_inters: &self.f.is_inters,
                    ref_frames: &self.f.ref_frames,
                    mvs: &self.f.mvs,
                    y_modes: &self.f.y_modes,
                    mi_sizes: &self.f.mi_sizes,
                };
                inter::find_mv_stack(&grid, r, c, bw4, bh4, sm_frames, &sign_bias)
            };
            let mvs = sm_stack.mvs[0];
            inter::predict_compound_plane(
                [&ref0, &ref1],
                0,
                sx,
                sy,
                c * 4,
                r * 4,
                bw,
                bh,
                mvs,
                &mut self.f.planes[0],
            );
            let sse_y = block_sse(
                &self.f.source[0],
                &self.f.planes[0],
                c * 4,
                r * 4,
                vis_w,
                vis_h,
            );
            let mut sse_uv = 0u64;
            if has_chroma {
                for plane in [1usize, 2usize] {
                    inter::predict_compound_plane(
                        [&ref0, &ref1],
                        plane,
                        sx,
                        sy,
                        cx0,
                        cy0,
                        cw,
                        ch,
                        mvs,
                        &mut self.f.planes[plane],
                    );
                }
                sse_uv += block_sse(
                    &self.f.source[1],
                    &self.f.planes[1],
                    cx0,
                    cy0,
                    vis_cw,
                    vis_ch,
                );
                sse_uv += block_sse(
                    &self.f.source[2],
                    &self.f.planes[2],
                    cx0,
                    cy0,
                    vis_cw,
                    vis_ch,
                );
            }
            let sm_bits = sym_bits(&self.cdf.skip_mode[skip_mode_ctx], 1);
            let sm_rd = (sse_y + sse_uv) as f64 + self.lambda * sm_bits;
            let sm_luma_mse = sse_y as f64 / (vis_w * vis_h).max(1) as f64;
            let dec = BlockDecision {
                row: r,
                col: c,
                size,
                bw4,
                bh4,
                has_chroma,
                avail_u: self.b.avail_u,
                avail_l: self.b.avail_l,
                is_inter: true,
                ref_frame: sm_frames,
                ref_mv_idx: 0,
                mvs,
                y_mode: NEAREST_NEARESTMV,
                angle_delta_y: 0,
                uv_mode: DC_PRED,
                cfl_alpha_u: 0,
                cfl_alpha_v: 0,
                angle_delta_uv: 0,
                filter_intra_mode: None,
                palettes: [None, None],
                tx_size,
                tx_depth: 0,
                txbs: Vec::new(),
                skip: true,
                skip_mode: true,
                comp_idx: 1,
                segment_id: 0,
                luma_mse: sm_luma_mse,
            };
            // Note: `sm_luma_mse` is a mean over the block; ensure no local sub-region is badly off
            // before skipping full MV/intra search, and require `dec.skip` at low MSE.
            if sm_luma_mse <= clean_sm_mse && sse_uv as f64 <= clean_sm_mse * (bw * bh) as f64 {
                return Some((dec, sm_rd, None));
            }
            let snap = self.snapshot_region(r, c, bw4, bh4);
            best = Some((dec, sm_rd, snap));
            cand_idx += 1;
        }

        for &rf in &single_refs {
            let Some(ref_buf) = self.f.ref_frames_buf[rf as usize].as_ref().map(Arc::clone) else {
                continue;
            };
            let stack: MvStack = {
                let grid = MiGrid {
                    mi_rows: self.f.mi_rows,
                    mi_cols: self.f.mi_cols,
                    mi_row0: self.f.mi_row0,
                    mi_col0: self.f.mi_col0,
                    mi_stride: self.f.mi_stride,
                    row_start: self.row_start,
                    row_end: self.row_end,
                    col_start: self.col_start,
                    col_end: self.col_end,
                    is_inters: &self.f.is_inters,
                    ref_frames: &self.f.ref_frames,
                    mvs: &self.f.mvs,
                    y_modes: &self.f.y_modes,
                    mi_sizes: &self.f.mi_sizes,
                };
                inter::find_mv_stack(&grid, r, c, bw4, bh4, [rf, NONE], &sign_bias)
            };
            let ref_bits = inter::ref_frames_bits(
                &self.cdf,
                reference_select,
                bw4,
                bh4,
                self.b.avail_u,
                self.b.avail_l,
                above_ref,
                left_ref,
                [rf, NONE],
            );

            let mut cands: Vec<(u8, usize, [i32; 2])> = Vec::with_capacity(4);
            cands.push((GLOBALMV, 0, [0, 0]));
            if stack.count > 0 {
                cands.push((NEARESTMV, 0, stack.mvs[0][0]));
            }
            if stack.count > 1 && stack.mvs[1][0] != stack.mvs[0][0] {
                cands.push((NEARMV, 1, stack.mvs[1][0]));
            }
            if self.f.speed == SpeedPreset::Slow && stack.count > 2 {
                cands.push((NEARMV, 2, stack.mvs[2][0]));
            }

            let mut rf_best = (f64::INFINITY, [0i32; 2]);
            for &(mode, ref_mv_idx, mv) in &cands {
                let best_rd_so_far = best.as_ref().map_or(f64::INFINITY, |b| b.1);
                let (dec, rd, _sse) = eval_one(
                    self,
                    cand_idx,
                    best_rd_so_far,
                    [rf, NONE],
                    [ref_buf.as_ref(), ref_buf.as_ref()],
                    &stack,
                    ref_bits,
                    mode,
                    ref_mv_idx,
                    [mv, [0, 0]],
                    1,
                    None,
                );
                cand_idx += 1;
                if rd < rf_best.0 {
                    rf_best = (rd, mv);
                }
                let clean_skip = mode != NEWMV && dec.skip && dec.luma_mse <= clean_inter_mse;
                if best.as_ref().is_none_or(|b| rd < b.1) {
                    if clean_skip {
                        return Some((dec, rd, None));
                    }
                    let snap = self.snapshot_region(r, c, bw4, bh4);
                    best = Some((dec, rd, snap));
                }
            }

            let pred_mv = if stack.count > 0 {
                stack.mvs[0][0]
            } else {
                [0, 0]
            };
            let est_mv = inter::estimate_mv(
                &self.f.source[0],
                &ref_buf,
                &self.cdf,
                self.f.mi_rows,
                self.f.mi_cols,
                r,
                c,
                bw4,
                bh4,
                &stack,
                pred_mv,
                self.f.global_mv_hints[rf as usize],
                lambda_sad,
                self.f.speed,
            );
            if est_mv != [0, 0]
                && (stack.count == 0 || est_mv != stack.mvs[0][0])
                && (stack.count <= 1 || est_mv != stack.mvs[1][0])
            {
                let best_rd_so_far = best.as_ref().map_or(f64::INFINITY, |b| b.1);
                let (dec, rd, _sse) = eval_one(
                    self,
                    cand_idx,
                    best_rd_so_far,
                    [rf, NONE],
                    [ref_buf.as_ref(), ref_buf.as_ref()],
                    &stack,
                    ref_bits,
                    NEWMV,
                    0,
                    [est_mv, [0, 0]],
                    1,
                    None,
                );
                cand_idx += 1;
                if rd < rf_best.0 {
                    rf_best = (rd, est_mv);
                }
                if best.as_ref().is_none_or(|b| rd < b.1) {
                    let snap = self.snapshot_region(r, c, bw4, bh4);
                    best = Some((dec, rd, snap));
                }
            }
            best_single_mv[rf as usize] = rf_best.1;
        }

        let skip_compound = match self.f.speed {
            SpeedPreset::Fast => best
                .as_ref()
                .is_some_and(|b| b.0.skip && b.0.luma_mse <= 0.15 * self.q_step_sq),
            SpeedPreset::Medium | SpeedPreset::Thorough => best
                .as_ref()
                .is_some_and(|b| b.0.skip && b.0.luma_mse <= 0.05 * self.q_step_sq),
            SpeedPreset::Slow => false,
        };
        if reference_select && bw4.min(bh4) >= 2 && !skip_compound {
            for &pair in &comp_pairs {
                let (Some(ref0), Some(ref1)) = (
                    self.f.ref_frames_buf[pair[0] as usize]
                        .as_ref()
                        .map(Arc::clone),
                    self.f.ref_frames_buf[pair[1] as usize]
                        .as_ref()
                        .map(Arc::clone),
                ) else {
                    continue;
                };
                let stack = {
                    let grid = MiGrid {
                        mi_rows: self.f.mi_rows,
                        mi_cols: self.f.mi_cols,
                        mi_row0: self.f.mi_row0,
                        mi_col0: self.f.mi_col0,
                        mi_stride: self.f.mi_stride,
                        row_start: self.row_start,
                        row_end: self.row_end,
                        col_start: self.col_start,
                        col_end: self.col_end,
                        is_inters: &self.f.is_inters,
                        ref_frames: &self.f.ref_frames,
                        mvs: &self.f.mvs,
                        y_modes: &self.f.y_modes,
                        mi_sizes: &self.f.mi_sizes,
                    };
                    inter::find_mv_stack(&grid, r, c, bw4, bh4, pair, &sign_bias)
                };
                let ref_bits = inter::ref_frames_bits(
                    &self.cdf,
                    reference_select,
                    bw4,
                    bh4,
                    self.b.avail_u,
                    self.b.avail_l,
                    above_ref,
                    left_ref,
                    pair,
                );
                let mut cands: Vec<(u8, usize, [[i32; 2]; 2])> = Vec::with_capacity(4);
                cands.push((GLOBAL_GLOBALMV, 0, [[0, 0], [0, 0]]));
                if stack.count > 0 {
                    cands.push((NEAREST_NEARESTMV, 0, stack.mvs[0]));
                }
                if stack.count > 1 && stack.mvs[1] != stack.mvs[0] {
                    cands.push((NEAR_NEARMV, 1, stack.mvs[1]));
                }
                let m0 = best_single_mv[pair[0] as usize];
                let m1 = best_single_mv[pair[1] as usize];
                if !cands.iter().any(|c| c.2 == [m0, m1]) {
                    let mode = if stack.count > 0 && m0 == stack.mvs[0][0] {
                        NEAREST_NEWMV
                    } else if stack.count > 0 && m1 == stack.mvs[0][1] {
                        NEW_NEARESTMV
                    } else {
                        NEW_NEWMV
                    };
                    cands.push((mode, 0, [m0, m1]));
                }
                let jnt_weights = self.f.enable_jnt_comp.then(|| {
                    inter::distance_weights(&self.f.ref_order_hints, self.f.order_hint, pair)
                });
                for &(mode, ref_mv_idx, mvs) in &cands {
                    let best_rd_so_far = best.as_ref().map_or(f64::INFINITY, |b| b.1);
                    let (dec, rd, _sse) = eval_one(
                        self,
                        cand_idx,
                        best_rd_so_far,
                        pair,
                        [ref0.as_ref(), ref1.as_ref()],
                        &stack,
                        ref_bits,
                        mode,
                        ref_mv_idx,
                        mvs,
                        1,
                        None,
                    );
                    cand_idx += 1;
                    if best.as_ref().is_none_or(|b| rd < b.1) {
                        let snap = self.snapshot_region(r, c, bw4, bh4);
                        best = Some((dec, rd, snap));
                    }
                    if let Some(w) = jnt_weights
                        && (self.f.speed != SpeedPreset::Fast || w != (9, 7))
                        && (self.f.speed == SpeedPreset::Slow || mode != GLOBAL_GLOBALMV)
                    {
                        let best_rd_so_far = best.as_ref().map_or(f64::INFINITY, |b| b.1);
                        let (dec, rd, _sse) = eval_one(
                            self,
                            cand_idx,
                            best_rd_so_far,
                            pair,
                            [ref0.as_ref(), ref1.as_ref()],
                            &stack,
                            ref_bits,
                            mode,
                            ref_mv_idx,
                            mvs,
                            0,
                            Some(w),
                        );
                        cand_idx += 1;
                        if best.as_ref().is_none_or(|b| rd < b.1) {
                            let snap = self.snapshot_region(r, c, bw4, bh4);
                            best = Some((dec, rd, snap));
                        }
                    }
                }
            }
        }

        if let Some((dec, rd, snap)) = best {
            if dec.skip && dec.luma_mse <= intra_skip_mse {
                self.restore_region(r, c, bw4, bh4, &snap);
                return Some((dec, rd, None));
            }
            return Some((dec, rd, Some(snap)));
        }
        None
    }

    /// The vector of the closest copy of an earlier block of the picture and its bits. `None` when
    /// its absolute differences and its bits cost more than `limit`, on the scale of the scores of
    /// the intra modes.
    fn find_copy(&self, vis: (usize, usize), limit: f64) -> Option<([i32; 2], f64)> {
        let repeats = Arc::clone(self.f.repeats.as_ref()?);
        let (r, c, size, bw4, bh4) = (self.b.row, self.b.col, self.b.size, self.b.bw4, self.b.bh4);
        if bw4.min(bh4) < 2 {
            return None;
        }
        let (rows, cols) = (self.row_start..self.row_end, self.col_start..self.col_end);
        let place = Place {
            row: r,
            col: c,
            bw4,
            bh4,
            rows: rows.clone(),
            cols: cols.clone(),
        };
        let grid = MiGrid {
            mi_rows: self.f.mi_rows,
            mi_cols: self.f.mi_cols,
            mi_row0: self.f.mi_row0,
            mi_col0: self.f.mi_col0,
            mi_stride: self.f.mi_stride,
            row_start: self.row_start,
            row_end: self.row_end,
            col_start: self.col_start,
            col_end: self.col_end,
            is_inters: &self.f.is_inters,
            ref_frames: &self.f.ref_frames,
            mvs: &self.f.mvs,
            y_modes: &self.f.y_modes,
            mi_sizes: &self.f.mi_sizes,
        };
        let copied = [INTRA_FRAME, NONE];
        let stack = inter::find_mv_stack(&grid, r, c, bw4, bh4, copied, &[false; 8]);
        let near = [stack.mvs[0][0], stack.mvs[1][0]];
        let pred = place.predicted(near);

        // The copy closest to the source, with the bits of its vector.
        let (source, rec) = (&self.f.source[0], &self.f.planes[0]);
        let bits_weight = 2.0 * self.lambda.sqrt();
        let mut best = (f64::INFINITY, [0; 2], 0.0);
        let near = near.map(|mv| mv.map(|v| v / 8));
        let near = near.into_iter().filter(|&dv| place.allows(dv));
        for dv in near.chain(repeats.vectors(&place)) {
            let diff = [dv[0] * 8 - pred[0], dv[1] * 8 - pred[1]];
            if diff.iter().any(|v| v.abs() > intrabc::LONGEST * 8) {
                continue;
            }
            let bits = intrabc::vector_bits(&self.cdf, diff);
            let mut cost = bits_weight * bits;
            let from = |at: usize, d: i32| (at as i32 * 4 + d) as usize;
            for y in 0..vis.1 {
                let s = &source.data[source.idx(c * 4, r * 4 + y)..][..vis.0];
                let p = &rec.data[rec.idx(from(c, dv[1]), from(r, dv[0]) + y)..][..vis.0];
                let sad: u32 = s
                    .iter()
                    .zip(p)
                    .map(|(s, p)| s.to_i32().abs_diff(p.to_i32()))
                    .sum();
                cost += f64::from(sad);
                if cost >= best.0 {
                    break;
                }
            }
            if cost < best.0 {
                best = (cost, dv, bits);
            }
        }
        let (cost, dv, vector_bits) = best;
        if dv == [0; 2] || cost > limit {
            return None;
        }
        if self.f.speed == SpeedPreset::Medium && size >= BLOCK_32X32 && limit < f64::INFINITY {
            let sad = (cost - bits_weight * vector_bits) / (vis.0 * vis.1) as f64;
            if sad * sad > self.far_error() {
                return None;
            }
        }
        Some((dv, vector_bits))
    }

    /// The current block as the copy at `dv`, left in the planes, and its cost.
    fn evaluate_copy(
        &mut self,
        dv: [i32; 2],
        vector_bits: f64,
        vis: (usize, usize),
    ) -> Option<(BlockDecision, f64)> {
        let (r, c, size, bw4, bh4) = (self.b.row, self.b.col, self.b.size, self.b.bw4, self.b.bh4);
        let (rows, cols) = (self.row_start..self.row_end, self.col_start..self.col_end);
        let max_tx = if self.f.base_q_idx == 0 {
            0
        } else {
            usize::from(MAX_TX_SIZE_RECT[size])
        };
        self.b.is_inter = true;
        self.b.y_mode = DC_PRED;
        self.b.uv_mode = DC_PRED;
        let planes = if self.b.has_chroma {
            self.f.num_planes
        } else {
            1
        };
        for plane in 0..planes {
            let (sx, sy) = self.f.sub(plane);
            intrabc::predict(
                &mut self.f.planes[plane],
                ((c * 4) >> sx, (r * 4) >> sy),
                ((bw4 * 4) >> sx, (bh4 * 4) >> sy),
                [(dv[0] * 16) >> sy, (dv[1] * 16) >> sx],
                (
                    (cols.start * 4) >> sx..(cols.end * 4) >> sx,
                    (rows.start * 4) >> sy..(rows.end * 4) >> sy,
                ),
                self.f.bit_depth,
            );
        }

        // Luma, with the largest transforms, then with smaller ones.
        let depths =
            1 + usize::from(self.f.tx_mode_select && usize::from(SPLIT_TX_SIZE[max_tx]) != max_tx);
        let predicted = self.snapshot_luma(r, c, bw4, bh4);
        let (mut rd, mut luma) = (f64::INFINITY, None);
        for depth in 0..depths {
            self.b.tx_depth = depth;
            self.b.tx_size = max_tx;
            if depth > 0 {
                self.b.tx_size = usize::from(SPLIT_TX_SIZE[max_tx]);
                self.restore_luma(r, c, bw4, bh4, &predicted);
            }
            let (txbs, bits) = self.analyse_luma();
            let (sse, psy) = block_sse_psy(
                &self.f.source[0],
                &self.f.planes[0],
                c * 4,
                r * 4,
                vis.0,
                vis.1,
            );
            let luma_rd = sse as f64
                + 0.5 * self.lambda.sqrt() * psy as f64
                + self.lambda * (bits + 1.5 * depth as f64);
            let empty = txbs.iter().all(|t| t.eob == 0);
            if luma_rd < rd {
                rd = luma_rd;
                let snap = self.snapshot_luma(r, c, bw4, bh4);
                if let Some((.., old)) = luma.replace((sse, txbs, depth, snap)) {
                    self.put_snap(old);
                }
            }
            if empty {
                break;
            }
        }
        self.put_snap(predicted);
        let (sse, mut txbs, depth, snap) = luma?;
        self.restore_luma(r, c, bw4, bh4, &snap);
        self.put_snap(snap);
        self.b.tx_depth = depth;
        self.b.tx_size = if depth > 0 {
            usize::from(SPLIT_TX_SIZE[max_tx])
        } else {
            max_tx
        };
        for t in txbs.iter() {
            // Chroma takes its transform types from luma.
            let (w4, h4) = (
                usize::from(TX_WIDTH[t.tx]) >> 2,
                usize::from(TX_HEIGHT[t.tx]) >> 2,
            );
            for row in 0..h4 {
                let i = self.f.mi((t.start_y >> 2) + row, t.start_x >> 2);
                self.f.tx_types[i..i + w4].fill(t.tx_type);
            }
        }
        if planes > 1 {
            let (uv, bits) = self.analyse_chroma();
            txbs.extend(uv);
            rd += self.lambda * bits;
            for plane in 1..planes {
                let (sx, sy) = self.f.sub(plane);
                rd += block_sse(
                    &self.f.source[plane],
                    &self.f.planes[plane],
                    (c * 4) >> sx,
                    (r * 4) >> sy,
                    vis.0.div_ceil(1 << sx),
                    vis.1.div_ceil(1 << sy),
                ) as f64;
            }
        }
        let skip = txbs.iter().all(|t| t.eob == 0);
        let (avail_u, avail_l) = (self.b.avail_u, self.b.avail_l);
        let skip_ctx = usize::from(avail_u && self.f.skips[self.f.mi(r - 1, c)])
            + usize::from(avail_l && self.f.skips[self.f.mi(r, c - 1)]);
        rd += self.lambda
            * (sym_bits(&self.cdf.intrabc, 1)
                + vector_bits
                + sym_bits(&self.cdf.skip[skip_ctx], usize::from(skip)));
        let dec = BlockDecision {
            row: r,
            col: c,
            size,
            bw4,
            bh4,
            has_chroma: self.b.has_chroma,
            avail_u,
            avail_l,
            is_inter: true,
            ref_frame: [INTRA_FRAME, NONE],
            ref_mv_idx: 0,
            mvs: [dv.map(|v| v * 8), [0; 2]],
            y_mode: DC_PRED,
            angle_delta_y: 0,
            uv_mode: DC_PRED,
            cfl_alpha_u: 0,
            cfl_alpha_v: 0,
            angle_delta_uv: 0,
            filter_intra_mode: None,
            palettes: [None, None],
            tx_size: if skip { max_tx } else { self.b.tx_size },
            tx_depth: if skip { 0 } else { depth },
            txbs,
            skip,
            skip_mode: false,
            comp_idx: 1,
            segment_id: self.b.segment_id,
            luma_mse: sse as f64 / (vis.0 * vis.1).max(1) as f64,
        };
        Some((dec, rd))
    }

    /// Predicts the luma block once for fast SATD mode pre-screening.
    fn predict_luma_for_screen(&mut self, tx: usize, max_x: usize, max_y: usize) {
        let b = &self.b;
        let sub_row = b.row & 15;
        let sub_col = b.col & 15;
        let step_x = usize::from(TX_WIDTH[tx]) >> 2;
        let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
        let flags = &self.block_decoded[0];
        let smooth_neighbour = self.f.edge_filter && self.filter_type(0);
        let intra = IntraBlock {
            x: b.col * 4,
            y: b.row * 4,
            log2w: u32::from(TX_WIDTH_LOG2[tx]),
            log2h: u32::from(TX_HEIGHT_LOG2[tx]),
            have_left: b.avail_l,
            have_above: b.avail_u,
            have_above_right: flags[sub_row][sub_col + step_x + 1],
            have_below_left: flags[sub_row + step_y + 1][sub_col],
            mode: b.y_mode,
            angle_delta: b.angle_delta_y,
            filter_intra_mode: b.filter_intra_mode,
            edge_filter: self.f.edge_filter,
            smooth_neighbour,
            max_x: max_x - 1,
            max_y: max_y - 1,
            bit_depth: self.f.bit_depth,
        };
        predict::predict_intra(&mut self.f.planes[0], &intra, &mut self.scratch);
    }

    fn tx_size_ctx(&self) -> usize {
        let max_rect = usize::from(MAX_TX_SIZE_RECT[self.b.size]);
        let (r, c) = (self.b.row, self.b.col);
        let above_w = if self.b.avail_u {
            let i = self.f.mi(r - 1, c);
            if self.f.has_vectors() && self.f.is_inters[i] {
                4 * NUM_4X4_BLOCKS_WIDE[usize::from(self.f.mi_sizes[i])]
            } else {
                TX_WIDTH[usize::from(self.f.tx_sizes[i])]
            }
        } else {
            0
        };
        let left_h = if self.b.avail_l {
            let i = self.f.mi(r, c - 1);
            if self.f.has_vectors() && self.f.is_inters[i] {
                4 * NUM_4X4_BLOCKS_HIGH[usize::from(self.f.mi_sizes[i])]
            } else {
                TX_HEIGHT[usize::from(self.f.tx_sizes[i])]
            }
        } else {
            0
        };
        usize::from(above_w >= TX_WIDTH[max_rect]) + usize::from(left_h >= TX_HEIGHT[max_rect])
    }

    fn analyse_luma(&mut self) -> (Vec<TxBlock>, f64) {
        let mut out = Vec::new();
        let mut total_bits = 0.0;
        let size = self.b.size;
        let tx = self.b.tx_size;
        let step_x = usize::from(TX_WIDTH[tx]) >> 2;
        let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
        let num4x4_w = usize::from(NUM_4X4_BLOCKS_WIDE[size]);
        let num4x4_h = usize::from(NUM_4X4_BLOCKS_HIGH[size]);
        let base_x = self.b.col * 4;
        let base_y = self.b.row * 4;
        if self.b.is_inter && self.b.tx_depth > 0 {
            let max_tx = usize::from(MAX_TX_SIZE_RECT[size]);
            let max_x = usize::from(TX_WIDTH[max_tx]) >> 2;
            let max_y = usize::from(TX_HEIGHT[max_tx]) >> 2;
            for ry in (0..num4x4_h).step_by(max_y) {
                for rx in (0..num4x4_w).step_by(max_x) {
                    for y in (ry..(ry + max_y).min(num4x4_h)).step_by(step_y) {
                        for x in (rx..(rx + max_x).min(num4x4_w)).step_by(step_x) {
                            if let Some((t, bits)) =
                                self.transform_block(0, base_x, base_y, tx, x, y)
                            {
                                self.b.max_luma_w = base_x + (x + step_x) * 4;
                                self.b.max_luma_h = base_y + (y + step_y) * 4;
                                out.push(t);
                                total_bits += bits;
                            }
                        }
                    }
                }
            }
            return (out, total_bits);
        }
        for y in (0..num4x4_h).step_by(step_y) {
            for x in (0..num4x4_w).step_by(step_x) {
                if let Some((t, bits)) = self.transform_block(0, base_x, base_y, tx, x, y) {
                    self.b.max_luma_w = base_x + (x + step_x) * 4;
                    self.b.max_luma_h = base_y + (y + step_y) * 4;
                    out.push(t);
                    total_bits += bits;
                }
            }
        }
        (out, total_bits)
    }

    fn analyse_chroma(&mut self) -> (Vec<TxBlock>, f64) {
        let mut out = Vec::new();
        let mut total_bits = 0.0;
        let size = self.b.size;
        for plane in 1..=2 {
            let tx = self.plane_tx_size(plane);
            let step_x = usize::from(TX_WIDTH[tx]) >> 2;
            let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
            let plane_size = self.residual_size(size, plane);
            let num4x4_w = usize::from(NUM_4X4_BLOCKS_WIDE[plane_size]);
            let num4x4_h = usize::from(NUM_4X4_BLOCKS_HIGH[plane_size]);
            let (sx, sy) = self.f.sub(plane);
            let base_x = (self.b.col >> sx) * 4;
            let base_y = (self.b.row >> sy) * 4;
            for y in (0..num4x4_h).step_by(step_y) {
                for x in (0..num4x4_w).step_by(step_x) {
                    if let Some((t, bits)) = self.transform_block(plane, base_x, base_y, tx, x, y) {
                        out.push(t);
                        total_bits += bits;
                    }
                }
            }
        }
        (out, total_bits)
    }

    fn update_block_context(&mut self, txbs: &[TxBlock]) {
        for t in txbs {
            let (plane, tx) = (t.plane, t.tx);
            let (x4, y4) = (t.start_x >> 2, t.start_y >> 2);
            let (w4, h4) = (
                usize::from(TX_WIDTH[tx]) >> 2,
                usize::from(TX_HEIGHT[tx]) >> 2,
            );
            let (cul, dc_cat) = if t.eob == 0 {
                (0u8, 0u8)
            } else {
                let cul: u32 = scan(tx, t.tx_type)[..t.eob]
                    .iter()
                    .map(|&p| t.levels[usize::from(p)].unsigned_abs())
                    .sum();
                let dc = t.levels[0];
                let cat = if dc < 0 {
                    1
                } else if dc > 0 {
                    2
                } else {
                    0
                };
                (cul.min(63) as u8, cat)
            };
            let (sx, sy) = self.f.sub(plane);
            let ax = x4 - (self.col_start >> sx);
            let ly = y4 - (self.row_start >> sy);
            self.above_level[plane][ax..ax + w4].fill(cul);
            self.above_dc[plane][ax..ax + w4].fill(dc_cat);
            self.left_level[plane][ly..ly + h4].fill(cul);
            self.left_dc[plane][ly..ly + h4].fill(dc_cat);
        }
    }

    fn reset_block_context(&mut self) {
        let b = &self.b;
        for plane in 0..1 + 2 * usize::from(b.has_chroma) {
            let (sx, sy) = self.f.sub(plane);
            let c0 = (b.col - self.col_start) >> sx;
            let r0 = (b.row - self.row_start) >> sy;
            let cw = (b.bw4 >> sx).max(1);
            let ch = (b.bh4 >> sy).max(1);
            for i in c0..c0 + cw {
                self.above_level[plane][i] = 0;
                self.above_dc[plane][i] = 0;
            }
            for i in r0..r0 + ch {
                self.left_level[plane][i] = 0;
                self.left_dc[plane][i] = 0;
            }
        }
    }

    /// `get_plane_residual_size()`.
    fn residual_size(&self, size: usize, plane: usize) -> usize {
        let (sx, sy) = self.f.sub(plane);
        usize::from(SUBSAMPLED_SIZE[size][sx][sy])
    }

    /// `get_tx_size()`.
    fn plane_tx_size(&self, plane: usize) -> usize {
        if self.f.base_q_idx == 0 {
            return 0; // TX_4X4 (`ONLY_4X4`)
        }
        if plane == 0 {
            return self.b.tx_size;
        }
        let uv = usize::from(MAX_TX_SIZE_RECT[self.residual_size(self.b.size, plane)]);
        if TX_WIDTH[uv] == 64 || TX_HEIGHT[uv] == 64 {
            if TX_WIDTH[uv] == 16 {
                return TX_16X32;
            }
            if TX_HEIGHT[uv] == 16 {
                return TX_32X16;
            }
            return 3; // TX_32X32
        }
        uv
    }

    fn transform_block(
        &mut self,
        plane: usize,
        base_x: usize,
        base_y: usize,
        tx: usize,
        x: usize,
        y: usize,
    ) -> Option<(TxBlock, f64)> {
        let start_x = base_x + 4 * x;
        let start_y = base_y + 4 * y;
        let (sx, sy) = self.f.sub(plane);
        let row = (start_y << sy) >> 2;
        let col = (start_x << sx) >> 2;
        let (sub_row, sub_col) = ((row & 15) >> sy, (col & 15) >> sx);
        let step_x = usize::from(TX_WIDTH[tx]) >> 2;
        let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
        let max_x = (self.f.mi_cols * 4) >> sx;
        let max_y = (self.f.mi_rows * 4) >> sy;
        if start_x >= max_x || start_y >= max_y {
            return None;
        }
        if !self.b.is_inter {
            self.predict(plane, start_x, start_y, tx, x, y, max_x, max_y);
        }

        self.load_residual(plane, start_x, start_y, tx);
        let at = (plane, start_x, start_y, tx);
        let searched =
            plane == 0 && self.f.base_q_idx > 0 && self.f.tx_mode_select && self.tx_set(tx) > 0;
        let tx_type = if plane > 0 && self.f.base_q_idx > 0 {
            self.chroma_tx_type(tx, start_x >> 2, start_y >> 2)
        } else {
            DCT_DCT
        };
        let eob = self.quantize(plane, tx, tx_type);
        let others = if searched && eob > 0 {
            self.other_tx_types(tx, eob)
        } else {
            &[]
        };
        let (t, bits) = if others.is_empty() {
            self.finish_block(at, tx_type, eob)
        } else {
            // An estimate picks the two best types, which then get their exact costs. On 48
            // pictures, three gave files of the same size, and one gave files 0.3% larger.
            let (error, bits) = self.estimated_cost(plane, tx, tx_type, eob);
            let mut best = [
                (error + self.lambda * bits, tx_type, eob),
                (f64::INFINITY, tx_type, 0),
            ];
            self.swap_kept(0);
            for &tx_type in others {
                let eob = self.quantize(plane, tx, tx_type);
                let (error, bits) = self.estimated_cost(plane, tx, tx_type, eob);
                let cost = error + self.lambda * bits;
                if cost < best[1].0 {
                    self.swap_kept(1);
                    best[1] = (cost, tx_type, eob);
                    if cost < best[0].0 {
                        best.swap(0, 1);
                        self.kept.swap(0, 1);
                    }
                }
            }
            self.swap_kept(0);
            let first = self.finish_block(at, best[0].1, best[0].2);
            if best[1].0 > 1.07 * best[0].0 {
                first
            } else {
                let error = self.estimated_cost(plane, tx, best[0].1, first.0.eob).0;
                let cost = error + self.lambda * first.1;
                self.swap_kept(1);
                let second = self.finish_block(at, best[1].1, best[1].2);
                let error = self.estimated_cost(plane, tx, best[1].1, second.0.eob).0;
                if error + self.lambda * second.1 < cost {
                    second
                } else {
                    first
                }
            }
        };
        if t.eob > 0 {
            self.reconstruct(&t);
        }

        for row in &mut self.block_decoded[plane][sub_row + 1..sub_row + 1 + step_y] {
            row[sub_col + 1..sub_col + 1 + step_x].fill(true);
        }
        for i in 0..step_y {
            if plane == 0 {
                let s = self.f.mi(row + i, col);
                self.f.tx_types[s..s + step_x].fill(t.tx_type);
            }
            let start = self.f.lf_mi(plane, (row >> sy) + i, col >> sx);
            self.f.lf_tx_sizes[plane][start..start + step_x].fill(tx as u8);
        }
        Some((t, bits))
    }

    /// The transform types to try after `DCT_DCT`, which gave `eob` coefficients.
    fn other_tx_types(&self, tx: usize, eob: usize) -> &'static [u8] {
        let set = self.tx_set(tx);
        if self.b.is_inter {
            match (set, self.f.speed, eob <= 2) {
                (3, _, _) if self.f.screen_content => &[IDTX],
                (3, _, _) => &[],
                (1 | 2, SpeedPreset::Slow, _) => &[1, 2, 3, IDTX],
                (_, _, true) => &[1, IDTX],
                (_, _, false) => &[1, 2, 3, IDTX],
            }
        } else {
            match (self.f.every_tx_type, set) {
                // Those with the same columns together.
                (true, 1) if self.f.screen_content => &[10, 2, 1, 3, IDTX, 11],
                (true, 1) => &[10, 2, 1, 3, 11],
                (true, _) if self.f.screen_content => &[2, 1, 3, IDTX],
                (true, _) => &[2, 1, 3],
                (false, _) if eob > 8 && TX_WIDTH[tx].max(TX_HEIGHT[tx]) <= 8 => &[1],
                (false, _) => &[],
            }
        }
    }

    /// Exchanges the coefficients and the levels with those kept at `i`.
    fn swap_kept(&mut self, i: usize) {
        let [coeffs, levels] = &mut self.kept[i];
        std::mem::swap(&mut self.coeff_buf, coeffs);
        std::mem::swap(&mut self.dequant_buf, levels);
    }

    #[inline]
    fn qm_slice(&self, plane: usize, tx: usize, tx_type: u8) -> Option<&'static [u8]> {
        let levels = self.f.qmatrix?;
        let p = usize::from(plane > 0);
        let lvl = usize::from(levels[p]);
        if self.f.base_q_idx == 0 || lvl >= 15 || tx_type >= IDTX {
            return None;
        }
        Some(&QUANTIZER_MATRIX[lvl][p][usize::from(QM_OFFSET[tx])..])
    }

    #[inline]
    fn block_lambda(&self) -> f64 {
        self.seg_lambdas[usize::from(self.b.segment_id)]
    }

    fn tx_type_bits(&self, tx: usize, tx_type: u8) -> f64 {
        let set = self.tx_set(tx);
        if set == 0 {
            return 0.0;
        }
        let sqr = usize::from(TX_SIZE_SQR[tx]);
        if self.b.is_inter {
            match set {
                1 => {
                    let s = TX_TYPE_INTER_INV_SET1
                        .iter()
                        .position(|&tt| tt == tx_type)
                        .unwrap_or(0);
                    sym_bits(&self.cdf.inter_tx_type_set1[sqr], s)
                }
                2 => {
                    let s = TX_TYPE_INTER_INV_SET2
                        .iter()
                        .position(|&tt| tt == tx_type)
                        .unwrap_or(0);
                    sym_bits(&self.cdf.inter_tx_type_set2, s)
                }
                _ => {
                    let s = TX_TYPE_INTER_INV_SET3
                        .iter()
                        .position(|&tt| tt == tx_type)
                        .unwrap_or(0);
                    sym_bits(&self.cdf.inter_tx_type_set3[sqr], s)
                }
            }
        } else {
            let dir = match self.b.filter_intra_mode {
                Some(m) => FILTER_INTRA_MODE_TO_INTRA_DIR[usize::from(m)],
                None => self.b.y_mode,
            };
            let dir = usize::from(dir);
            if set == 1 {
                let s = TX_TYPE_INTRA_INV_SET1
                    .iter()
                    .position(|&tt| tt == tx_type)
                    .unwrap_or(0);
                sym_bits(&self.cdf.intra_tx_type_set1[sqr][dir], s)
            } else {
                let s = TX_TYPE_INTRA_INV_SET2
                    .iter()
                    .position(|&tt| tt == tx_type)
                    .unwrap_or(0);
                sym_bits(&self.cdf.intra_tx_type_set2[sqr][dir], s)
            }
        }
    }

    fn dc_sign_ctx(&self, plane: usize, tx: usize, x4: usize, y4: usize) -> usize {
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let (sx, sy) = self.f.sub(plane);
        let (max_x4, max_y4) = (self.f.mi_cols >> sx, self.f.mi_rows >> sy);
        let (cx0, ry0) = (self.col_start >> sx, self.row_start >> sy);
        let weight = |s: u8| match s {
            1 => -1,
            2 => 1,
            _ => 0,
        };
        let dc_sign: i32 = (x4..x4 + w4)
            .filter(|&x| x < max_x4)
            .map(|x| weight(self.above_dc[plane][x - cx0]))
            .chain(
                (y4..y4 + h4)
                    .filter(|&y| y < max_y4)
                    .map(|y| weight(self.left_dc[plane][y - ry0])),
            )
            .sum();
        match dc_sign {
            ..0 => 1,
            0 => 0,
            _ => 2,
        }
    }

    /// Trellis rate-distortion optimized quantization (RDOQ) over `scan_order[..eob]`.
    #[allow(clippy::too_many_arguments)]
    fn rdoq_trellis(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        tx: usize,
        tx_type: u8,
        eob: usize,
    ) -> (usize, f64) {
        let (dc_q, ac_q, shift) = self.quantizer(tx);
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let rect = u32::from(log2w.abs_diff(log2h) == 1);
        let rs = u32::from(TRANSFORM_ROW_SHIFT[tx]);
        let sse_scale =
            ((1usize << (log2w + log2h)) as f64) / ((1u64 << (10 + 2 * rs + rect)) as f64);
        // Lower than `self.lambda`: dropping coefficients blurs more than the squared error says.
        let lambda = if self.f.base_q_idx >= 120 {
            0.14 * self.block_lambda()
        } else {
            0.28 * self.block_lambda()
        };
        let order = Order::of(tx, tx_type);
        let places = &order.places[..eob];
        let tx_ctx = usize::from(TX_SIZE_SQR[tx] + TX_SIZE_SQR_UP[tx]).div_ceil(2);
        let ptype = usize::from(plane > 0);
        let class = tx_class(tx_type);
        self.rdoq_coded[..order.coded].fill(0);

        let all_zero_ctx = self.all_zero_ctx(plane, tx, start_x >> 2, start_y >> 2);
        let skip_bits_0 = sym_bits(&self.cdf.txb_skip[tx_ctx][all_zero_ctx], 0);
        let skip_bits_1 = sym_bits(&self.cdf.txb_skip[tx_ctx][all_zero_ctx], 1);
        let tx_type_bits = if plane == 0 {
            self.tx_type_bits(tx, tx_type)
        } else {
            0.0
        };
        let dc_ctx = self.dc_sign_ctx(plane, tx, start_x >> 2, start_y >> 2);
        let eob_pt_cdf = eob_pt_cdf(&self.cdf, tx, ptype, class);
        let area = order.places.len();
        let qm = self.qm_slice(plane, tx, tx_type);
        let costs = self.trellis_costs[tx_ctx][ptype]
            .get_or_insert_with(|| Box::new(TrellisCosts::new(&self.cdf, tx_ctx, ptype)));
        let mut total_d_zero = 0.0f64;
        for (i, place) in places.iter().enumerate().rev() {
            let p = usize::from(place.pos);
            let c_raw = self.coeff_buf[p];
            let c_abs = f64::from(c_raw.unsigned_abs()) * (1.0 / 16.0);
            let d0 = sse_scale * c_abs * c_abs;
            self.rdoq_d_zero[i] = d0;
            total_d_zero += d0;

            let (base_ctx, br_ctx) = order.contexts(place, &self.rdoq_coded[..]);
            let base_cost = &costs.base[base_ctx];

            let l_init = self.dequant_buf[p].unsigned_abs();

            let mut q = if p == 0 { dc_q } else { ac_q };
            if let Some(m) = qm {
                q = (q * u32::from(m[p]) + 16) >> 5;
            }
            let sign_bits = if p == 0 {
                sym_bits(&self.cdf.dc_sign[ptype][dc_ctx], usize::from(c_raw < 0))
            } else {
                1.0
            };

            let rd_of = |level: u32, br_bits: f64| {
                let deq = f64::from((level.wrapping_mul(q) & 0xFF_FFFF) >> shift);
                let diff = c_abs - deq;
                let bits = base_cost[level.min(3) as usize] + sign_bits + br_bits;
                sse_scale * diff * diff + lambda * bits
            };
            let zero_rd = d0 + lambda * base_cost[0];
            let (best_rd, best_l) = if l_init <= 2 {
                // Computing the two others even when they are not candidates costs less than
                // the branches, which are hard to predict.
                let one_rd = rd_of(1, 0.0);
                let two_rd = rd_of(2, 0.0);
                let one = l_init >= 1 && one_rd < zero_rd;
                let (rd, level) = if one { (one_rd, 1) } else { (zero_rd, 0) };
                let two = l_init == 2 && two_rd < rd;
                if two { (two_rd, 2) } else { (rd, level) }
            } else {
                let high = |level: u32| {
                    if level > 2 {
                        costs.high(br_ctx, level)
                    } else {
                        0.0
                    }
                };
                let lower_rd = rd_of(l_init - 1, high(l_init - 1));
                let rd = rd_of(l_init, high(l_init));
                if rd < lower_rd {
                    (rd, l_init)
                } else {
                    (lower_rd, l_init - 1)
                }
            };

            self.rdoq_rd_kept[i] = best_rd;
            let base_bits = base_cost[best_l.min(3) as usize];
            self.rdoq_bits[i] = match best_l {
                0 => base_bits,
                1 | 2 => base_bits + sign_bits,
                _ => base_bits + sign_bits + costs.high(br_ctx, best_l),
            };
            self.dequant_buf[p] = if c_raw < 0 {
                -(best_l as i32)
            } else {
                best_l as i32
            };
            self.rdoq_coded[usize::from(place.at)] = Order::packed(best_l);
            // Unused for a level of 0, which cannot be the last.
            let last = (best_l.min(3) as usize).max(1);
            self.rdoq_eob_diff[i] =
                costs.base_eob[eob_ctx(i + 1, area)][last - 1] - base_cost[last];
        }

        let mut best_rd = total_d_zero + lambda * skip_bits_1;
        let mut best_eob = 0usize;
        let mut best_bits = skip_bits_1;
        let mut prefix_bits = 0.0f64;
        let mut prefix_rd = 0.0f64;
        let mut prefix_d0 = 0.0f64;
        for (k, place) in places.iter().enumerate() {
            prefix_rd += self.rdoq_rd_kept[k];
            prefix_d0 += self.rdoq_d_zero[k];
            prefix_bits += self.rdoq_bits[k];
            if self.dequant_buf[usize::from(place.pos)] != 0 {
                let cand_eob = k + 1;
                let eob_pt = eob_pt(cand_eob);
                let mut eob_bits = skip_bits_0
                    + tx_type_bits
                    + sym_bits(eob_pt_cdf, eob_pt - 1)
                    + self.rdoq_eob_diff[k];
                if eob_pt >= 3 {
                    let extra = cand_eob - ((1 << (eob_pt - 2)) + 1);
                    eob_bits += costs.extra[eob_pt - 3][(extra >> (eob_pt - 3)) & 1];
                    eob_bits += (eob_pt - 3) as f64;
                }
                let cand_rd = prefix_rd + (total_d_zero - prefix_d0) + lambda * eob_bits;
                if cand_rd < best_rd {
                    best_rd = cand_rd;
                    best_eob = cand_eob;
                    best_bits = prefix_bits + eob_bits;
                }
            }
        }
        for place in &places[best_eob..] {
            self.dequant_buf[usize::from(place.pos)] = 0;
        }
        (best_eob, best_bits)
    }

    /// The squared error of the levels in `dequant_buf`, and about their bits, by a linear fit on
    /// graphics.
    fn estimated_cost(&self, plane: usize, tx: usize, tx_type: u8, eob: usize) -> (f64, f64) {
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let rect = u32::from(log2w.abs_diff(log2h) == 1);
        let shifts = 18 + 2 * u32::from(TRANSFORM_ROW_SHIFT[tx]) + rect;
        let scale = (1u32 << (log2w + log2h)) as f32 / (1u32 << shifts) as f32;
        let (dc_q, ac_q, shift) = self.quantizer(tx);
        let error = |coeff: i32, level: i32, base: u32, weight: u8| {
            let step = (base * u32::from(weight) + 16) >> 5;
            let value = (level.unsigned_abs().wrapping_mul(step) >> shift) << 4;
            let error = coeff.unsigned_abs() as f32 - value as f32;
            error * error
        };
        // Eight sums, which the compiler makes vectors of.
        let mut errors = [0f32; 8];
        let (mut nonzero, mut lengths) = ([0; 8], [0; 8]);
        let n = 1usize << (log2w.min(5) + log2h.min(5));
        let coeffs = self.coeff_buf[..n].as_chunks::<8>().0;
        let levels = self.dequant_buf[..n].as_chunks::<8>().0;
        let mut add = |coeffs: &[i32; 8], levels: &[i32; 8], weights: &[u8; 8]| {
            for i in 0..8 {
                errors[i] += error(coeffs[i], levels[i], ac_q, weights[i]);
                nonzero[i] += u32::from(levels[i] != 0);
                lengths[i] += 32 - levels[i].unsigned_abs().leading_zeros();
            }
        };
        // 32 is a weight of 1.
        let mut dc_weight = 32;
        if let Some(weights) = self.qm_slice(plane, tx, tx_type) {
            dc_weight = weights[0];
            let weights = weights.as_chunks::<8>().0;
            for ((coeffs, levels), weights) in coeffs.iter().zip(levels).zip(weights) {
                add(coeffs, levels, weights);
            }
        } else {
            for (coeffs, levels) in coeffs.iter().zip(levels) {
                add(coeffs, levels, &[32; 8]);
            }
        }
        let (coeff, level) = (self.coeff_buf[0], self.dequant_buf[0]);
        let dc = error(coeff, level, dc_q, dc_weight) - error(coeff, level, ac_q, dc_weight);
        let nonzero: u32 = nonzero.iter().sum();
        let lengths: u32 = lengths.iter().sum();
        let bits = 1.7 * f64::from(nonzero) + f64::from(lengths) + 0.4 * eob as f64 + 5.0;
        (f64::from(scale * (errors.iter().sum::<f32>() + dc)), bits)
    }

    /// The bits of `t` with the CDFs of the current superblock.
    fn txb_bits(&mut self, t: &TxBlock) -> f64 {
        let (plane, tx, eob) = (t.plane, t.tx, t.eob);
        let tx_ctx = usize::from(TX_SIZE_SQR[tx] + TX_SIZE_SQR_UP[tx]).div_ceil(2);
        let ptype = usize::from(plane > 0);
        let ctx = self.all_zero_ctx(plane, tx, t.start_x >> 2, t.start_y >> 2);
        let mut bits = sym_bits(&self.cdf.txb_skip[tx_ctx][ctx], usize::from(eob == 0));
        if eob == 0 {
            return bits;
        }
        if plane == 0 && self.f.base_q_idx > 0 {
            bits += self.tx_type_bits(tx, t.tx_type);
        }
        let class = tx_class(t.tx_type);
        let costs = self.trellis_costs[tx_ctx][ptype]
            .get_or_insert_with(|| Box::new(TrellisCosts::new(&self.cdf, tx_ctx, ptype)));
        let eob_pt = eob_pt(eob);
        bits += sym_bits(eob_pt_cdf(&self.cdf, tx, ptype, class), eob_pt - 1);
        if eob_pt >= 3 {
            let extra = eob - ((1 << (eob_pt - 2)) + 1);
            bits += costs.extra[eob_pt - 3][(extra >> (eob_pt - 3)) & 1] + (eob_pt - 3) as f64;
        }
        let order = Order::of(tx, t.tx_type);
        let coded = &mut self.rdoq_coded[..order.coded];
        coded.fill(0);
        for (row, levels) in coded
            .chunks_exact_mut(order.stride)
            .zip(t.levels.chunks(order.stride - 4))
        {
            for (packed, level) in row.iter_mut().zip(levels) {
                *packed = Order::packed(level.unsigned_abs());
            }
        }
        for (i, place) in order.places[..eob].iter().enumerate().rev() {
            let (base_ctx, br_ctx) = order.contexts(place, coded);
            let level = t.levels[usize::from(place.pos)].unsigned_abs();
            bits += if i + 1 == eob {
                costs.base_eob[eob_ctx(eob, order.places.len())][level.min(3) as usize - 1]
            } else {
                costs.base[base_ctx][level.min(3) as usize]
            };
            if level > 0 {
                // The sign.
                bits += 1.0;
                if level > 2 {
                    bits += costs.high(br_ctx, level);
                }
            }
        }
        bits
    }

    fn filter_type(&self, plane: usize) -> bool {
        let b = &self.b;
        let (sx, sy) = (self.f.sub_x == 1, self.f.sub_y == 1);
        let smooth = |r: usize, c: usize| {
            let i = self.f.mi(r, c);
            if plane == 0 {
                is_smooth(self.f.y_modes[i])
            } else {
                (!self.f.has_vectors() || !self.f.is_inters[i]) && is_smooth(self.f.uv_modes[i])
            }
        };
        let mut above = false;
        if if plane == 0 {
            b.avail_u
        } else {
            b.avail_u_chroma
        } {
            let (mut r, mut c) = (b.row - 1, b.col);
            if plane > 0 {
                if sx && b.col & 1 == 0 {
                    c += 1;
                }
                if sy && b.row & 1 == 1 {
                    r -= 1;
                }
            }
            above = smooth(r, c);
        }
        let mut left = false;
        if if plane == 0 {
            b.avail_l
        } else {
            b.avail_l_chroma
        } {
            let (mut r, mut c) = (b.row, b.col - 1);
            if plane > 0 {
                if sx && b.col & 1 == 1 {
                    c -= 1;
                }
                if sy && b.row & 1 == 0 {
                    r += 1;
                }
            }
            left = smooth(r, c);
        }
        above || left
    }

    #[allow(clippy::too_many_arguments)]
    fn predict(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        tx: usize,
        x: usize,
        y: usize,
        max_x: usize,
        max_y: usize,
    ) {
        let b = &self.b;
        if let Some(palette) = &b.palettes[usize::from(plane > 0)] {
            palette.predict(
                &mut self.f.planes[plane],
                plane == 2,
                (start_x - 4 * x, start_y - 4 * y),
                (4 * x, 4 * y),
                (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx])),
            );
            return;
        }
        let is_cfl = plane > 0 && b.uv_mode == UV_CFL_PRED;
        let mode = match plane {
            0 => b.y_mode,
            _ if is_cfl => DC_PRED,
            _ => b.uv_mode,
        };
        let (sx, sy) = self.f.sub(plane);
        let (sub_row, sub_col) = (
            (((start_y << sy) >> 2) & 15) >> sy,
            (((start_x << sx) >> 2) & 15) >> sx,
        );
        let step_x = usize::from(TX_WIDTH[tx]) >> 2;
        let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
        let flags = &self.block_decoded[plane];
        let smooth_neighbour = self.f.edge_filter && self.filter_type(plane);
        let intra = IntraBlock {
            x: start_x,
            y: start_y,
            log2w: u32::from(TX_WIDTH_LOG2[tx]),
            log2h: u32::from(TX_HEIGHT_LOG2[tx]),
            have_left: (if plane == 0 {
                b.avail_l
            } else {
                b.avail_l_chroma
            }) || x > 0,
            have_above: (if plane == 0 {
                b.avail_u
            } else {
                b.avail_u_chroma
            }) || y > 0,
            have_above_right: flags[sub_row][sub_col + step_x + 1],
            have_below_left: flags[sub_row + step_y + 1][sub_col],
            mode,
            angle_delta: if plane == 0 {
                b.angle_delta_y
            } else {
                b.angle_delta_uv
            },
            filter_intra_mode: if plane == 0 {
                b.filter_intra_mode
            } else {
                None
            },
            edge_filter: self.f.edge_filter,
            smooth_neighbour,
            max_x: max_x - 1,
            max_y: max_y - 1,
            bit_depth: self.f.bit_depth,
        };
        predict::predict_intra(&mut self.f.planes[plane], &intra, &mut self.scratch);
        if is_cfl {
            self.predict_cfl(plane, start_x, start_y, tx);
        }
    }

    fn cfl_luma_ac(
        &self,
        start_x: usize,
        start_y: usize,
        log2w: u32,
        log2h: u32,
    ) -> (Vec<i32>, i32) {
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let (sx, sy) = (self.f.sub_x, self.f.sub_y);
        let luma = &self.f.planes[0];
        let mut l = vec![0i32; w * h];
        let (x, y) = (start_x << sx, start_y << sy);
        let cols = w.min((self.b.max_luma_w - x) >> sx);
        for (i, row) in l.chunks_exact_mut(w).enumerate() {
            let y = (y + (i << sy)).min(self.b.max_luma_h - (1 << sy));
            let top = &luma.data[luma.idx(x, y)..][..cols << sx];
            let bottom = &luma.data[luma.idx(x, y + sy)..][..cols << sx];
            let (row, rest) = row.split_at_mut(cols);
            if sx == 1 {
                for ((l, top), bottom) in row
                    .iter_mut()
                    .zip(top.chunks_exact(2))
                    .zip(bottom.chunks_exact(2))
                {
                    *l = [top[0], top[1], bottom[0], bottom[1]]
                        .map(Sample::to_i32)
                        .iter()
                        .sum::<i32>()
                        * 2;
                }
            } else {
                for (l, &v) in row.iter_mut().zip(top) {
                    *l = v.to_i32() << 3;
                }
            }
            rest.fill(row[cols - 1]);
        }
        let sum: i32 = l.iter().sum();
        let n = log2w + log2h;
        let avg = (sum + (1 << (n - 1))) >> n;
        for v in &mut l {
            *v -= avg;
        }
        (l, avg)
    }

    /// The predict chroma from luma process (mirror of `decode.rs:predict_cfl`).
    fn predict_cfl(&mut self, plane: usize, start_x: usize, start_y: usize, tx: usize) {
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, _) = (1usize << log2w, 1usize << log2h);
        let alpha = if plane == 1 {
            self.b.cfl_alpha_u
        } else {
            self.b.cfl_alpha_v
        };
        let (ac, _) = self.cfl_luma_ac(start_x, start_y, log2w, log2h);
        let max = (1 << self.f.bit_depth) - 1;
        let out = &mut self.f.planes[plane];
        let start = out.idx(start_x, start_y);
        for (out, row) in out.data[start..]
            .chunks_mut(out.stride)
            .zip(ac.chunks_exact(w))
        {
            for (out, &diff) in out[..w].iter_mut().zip(row) {
                let scaled = alpha * diff;
                let scaled = (scaled + 32 - i32::from(scaled < 0)) >> 6;
                *out = S::from_i32_clamped(out.to_i32() + scaled, max);
            }
        }
    }

    fn estimate_cfl_alphas(&mut self) -> (i32, i32) {
        let tx = self.plane_tx_size(1);
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let (sx, sy) = (self.f.sub_x, self.f.sub_y);
        let start_x = (self.b.col >> sx) * 4;
        let start_y = (self.b.row >> sy) * 4;
        let max_x = ((self.f.mi_cols * 4) >> sx) - 1;
        let max_y = ((self.f.mi_rows * 4) >> sy) - 1;

        // Predict DC for U & V first without alpha modulation.
        self.b.uv_mode = 0; // temporary DC_PRED for DC prediction helper
        let saved_u = self.b.cfl_alpha_u;
        let saved_v = self.b.cfl_alpha_v;
        self.b.cfl_alpha_u = 0;
        self.b.cfl_alpha_v = 0;
        self.predict(1, start_x, start_y, tx, 0, 0, max_x + 1, max_y + 1);
        self.predict(2, start_x, start_y, tx, 0, 0, max_x + 1, max_y + 1);
        self.b.uv_mode = UV_CFL_PRED;
        self.b.cfl_alpha_u = saved_u;
        self.b.cfl_alpha_v = saved_v;

        let (ac, _) = self.cfl_luma_ac(start_x, start_y, log2w, log2h);
        let denom: i64 = ac.iter().map(|&d| i64::from(d) * i64::from(d)).sum();
        if denom == 0 {
            return (0, 0);
        }
        let fit_plane = |plane: usize| -> i32 {
            let src = &self.f.source[plane];
            let dc = &self.f.planes[plane];
            let mut num = 0i64;
            for y in 0..h {
                for x in 0..w {
                    let res = src.at(start_x + x, start_y + y) - dc.at(start_x + x, start_y + y);
                    num += i64::from(res) * i64::from(ac[y * w + x]);
                }
            }
            ((64.0 * num as f64 / denom as f64).round() as i32).clamp(-16, 16)
        };
        (fit_plane(1), fit_plane(2))
    }

    fn cfl_alpha_bits(&self, au: i32, av: i32) -> f64 {
        let sign = |a: i32| match a {
            ..0 => 1usize,
            0 => 0usize,
            _ => 2usize,
        };
        let (su, sv) = (sign(au), sign(av));
        let signs = su * 3 + sv - 1;
        let mut bits = sym_bits(&self.cdf.cfl_sign, signs);
        if su != 0 {
            let ctx = (su.max(1) - 1) * 3 + sv;
            bits += sym_bits(&self.cdf.cfl_alpha[ctx], au.unsigned_abs() as usize - 1);
        }
        if sv != 0 {
            let ctx = (sv.max(1) - 1) * 3 + su;
            bits += sym_bits(&self.cdf.cfl_alpha[ctx], av.unsigned_abs() as usize - 1);
        }
        bits
    }

    /// `get_tx_set()`.
    fn tx_set(&self, tx: usize) -> usize {
        let (sqr, sqr_up) = (TX_SIZE_SQR[tx], TX_SIZE_SQR_UP[tx]);
        if sqr_up > 3 {
            0
        } else if self.b.is_inter {
            if self.f.reduced_tx_set || sqr_up == 3 {
                3
            } else if sqr == 2 {
                2
            } else {
                1
            }
        } else if sqr_up == 3 {
            0
        } else if self.f.reduced_tx_set || sqr == 2 {
            2
        } else {
            1
        }
    }

    /// `compute_tx_type()` of a chroma block.
    fn chroma_tx_type(&self, tx: usize, x4: usize, y4: usize) -> u8 {
        if TX_SIZE_SQR_UP[tx] > 3 {
            return DCT_DCT;
        }
        if self.b.is_inter {
            let x = self.b.col.max(x4 << self.f.sub_x);
            let y = self.b.row.max(y4 << self.f.sub_y);
            let tx_type = self.f.tx_types[self.f.mi(y, x)];
            return if TX_TYPE_IN_SET_INTER[self.tx_set(tx)][usize::from(tx_type)] == 1 {
                tx_type
            } else {
                DCT_DCT
            };
        }
        let tx_type = MODE_TO_TXFM[usize::from(self.b.uv_mode)];
        if TX_TYPE_IN_SET_INTRA[self.tx_set(tx)][usize::from(tx_type)] == 1 {
            tx_type
        } else {
            DCT_DCT
        }
    }

    /// The `dc_q`, `ac_q` and shift of the dequantization of a transform block.
    fn quantizer(&self, tx: usize) -> (u32, u32, u32) {
        let table = ((self.f.bit_depth - 8) >> 1) as usize;
        let q = if let Some(deltas) = self.f.seg_q_deltas {
            (i32::from(self.f.base_q_idx) + i32::from(deltas[usize::from(self.b.segment_id)]))
                .clamp(1, 255) as usize
        } else {
            usize::from(self.f.base_q_idx)
        };
        (
            u32::from(DC_QLOOKUP[table][q]),
            u32::from(AC_QLOOKUP[table][q]),
            match tx {
                3 | 9 | 10 | 17 | 18 => 1,
                4 | 11 | 12 => 2,
                _ => 0,
            },
        )
    }

    /// Puts in `resid_buf` the difference between the source and the prediction.
    fn load_residual(&mut self, plane: usize, start_x: usize, start_y: usize, tx: usize) {
        let (w, h) = (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx]));
        let src = &self.f.source[plane];
        let rec = &self.f.planes[plane];
        self.fwd.new_residual();
        let residual = &mut self.resid_buf[..w * h];
        for i in 0..h {
            let s_row = &src.data[src.idx(start_x, start_y + i)..][..w];
            let r_row = &rec.data[rec.idx(start_x, start_y + i)..][..w];
            let out_row = &mut residual[i * w..][..w];
            for j in 0..w {
                out_row[j] = s_row[j].to_i32() - r_row[j].to_i32();
            }
        }
    }

    /// Puts the coefficients of `resid_buf` in `coeff_buf` and their levels in `dequant_buf`, then
    /// gives the number of coefficients to code.
    fn quantize(&mut self, plane: usize, tx: usize, tx_type: u8) -> usize {
        let (w, h) = (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx]));
        let (tw, th) = (w.min(32), h.min(32));
        let (dc_q, ac_q, shift) = self.quantizer(tx);
        let qm = self.qm_slice(plane, tx, tx_type);
        let residual = &self.resid_buf[..w * h];
        let coeff_len = tw * th;
        let order = Order::of(tx, tx_type);
        if self.f.base_q_idx == 0 {
            let wht = fwht4x4(residual);
            self.dequant_buf[..wht.len()].copy_from_slice(&wht);
            return order.eob(&wht);
        }
        let coeffs = &mut self.coeff_buf[..coeff_len];
        self.fwd.transform_q4(tx, tx_type, residual, coeffs);
        let max_level = (1u64 << 19) as i32;
        let mut any_nz = false;
        let dequant_buf = &mut self.dequant_buf[..coeff_len];
        let (q_mult, q_dz_mult, q_div_mult) = if self.b.is_inter && self.f.is_inter_frame {
            (6u64, 16u64, 96u64)
        } else {
            (5u64, 36u64, 80u64)
        };
        let dc_q64 = u64::from(dc_q);
        let ac_q64 = u64::from(ac_q);
        let dc_dz = q_dz_mult * dc_q64;
        let ac_dz = q_dz_mult * ac_q64;
        let q_step = |pos: usize, qm: Option<&[u8]>| -> u64 {
            let base = if pos == 0 { dc_q } else { ac_q };
            u64::from(match qm {
                Some(m) => (base * u32::from(m[pos]) + 16) >> 5,
                None => base,
            })
        };
        if let Some(m) = qm {
            if self.f.bit_depth == 8 {
                let slot = usize::from(self.b.is_inter) * 8 + usize::from(self.b.segment_id);
                if !self.qm_ac_recip[slot].1 {
                    let ac_q32 = ac_q;
                    let q_div_mult64 = q_div_mult;
                    for mi in 1..=64u32 {
                        let step = u64::from((ac_q32 * mi + 16) >> 5).max(1);
                        self.qm_ac_recip[slot].0[mi as usize] =
                            (1u64 << 40).div_ceil(q_div_mult64 * step) as u32;
                    }
                    self.qm_ac_recip[slot].1 = true;
                }
                let recips = &self.qm_ac_recip[slot].0;
                let q_mult32 = q_mult as u32;
                let q_dz_mult32 = q_dz_mult as u32;
                if let Some((&c0, rest_c)) = coeffs.split_first() {
                    let step0 = q_step(0, Some(m));
                    let dz0 = q_dz_mult * step0;
                    let div0 = q_div_mult * step0;
                    let num0 = q_mult * (u64::from(c0.unsigned_abs()) << shift) + dz0;
                    let mag0 = (num0 / div0).min(max_level as u64) as i32;
                    let l0 = if c0 < 0 { -mag0 } else { mag0 };
                    any_nz |= l0 != 0;
                    dequant_buf[0] = l0;
                    for (&c_q4, (&mi, dst)) in
                        rest_c.iter().zip(m[1..].iter().zip(&mut dequant_buf[1..]))
                    {
                        let mi = usize::from(mi).min(64);
                        let step = (ac_q * mi as u32 + 16) >> 5;
                        let dz32 = q_dz_mult32 * step;
                        let recip = recips[mi];
                        let num = q_mult32 * (c_q4.unsigned_abs() << shift) + dz32;
                        let mag =
                            (((u64::from(num) * u64::from(recip)) >> 40) as i32).min(max_level);
                        let l = if c_q4 < 0 { -mag } else { mag };
                        any_nz |= l != 0;
                        *dst = l;
                    }
                }
            } else {
                for i in 0..coeff_len {
                    let c_q4 = coeffs[i];
                    let step = q_step(i, Some(m));
                    let dz = q_dz_mult * step;
                    let div = q_div_mult * step;
                    let abs_q4 = u64::from(c_q4.unsigned_abs());
                    let num = q_mult * (abs_q4 << shift) + dz;
                    let mag = (num / div).min(max_level as u64) as i32;
                    let l = if c_q4 < 0 { -mag } else { mag };
                    any_nz |= l != 0;
                    dequant_buf[i] = l;
                }
            }
        } else if self.f.bit_depth == 8 {
            // In 8-bit, `num < 2^23` and `div in [320, 175_488]`, so both `num` and the 40-bit
            // reciprocal fit in `u32`, letting LLVM emit NEON `umull` (32x32->64) vector ops.
            let q_mult32 = q_mult as u32;
            let dc_dz32 = dc_dz as u32;
            let ac_dz32 = ac_dz as u32;
            let dc_recip = (1u64 << 40).div_ceil(q_div_mult * dc_q64) as u32;
            let ac_recip = (1u64 << 40).div_ceil(q_div_mult * ac_q64) as u32;
            if let Some((&c0, rest_c)) = coeffs.split_first() {
                let abs_q4 = c0.unsigned_abs();
                let num = q_mult32 * (abs_q4 << shift) + dc_dz32;
                let mag = (((u64::from(num) * u64::from(dc_recip)) >> 40) as i32).min(max_level);
                let l = if c0 < 0 { -mag } else { mag };
                any_nz |= l != 0;
                dequant_buf[0] = l;
                for (&c_q4, dst) in rest_c.iter().zip(&mut dequant_buf[1..]) {
                    let abs_q4 = c_q4.unsigned_abs();
                    let num = q_mult32 * (abs_q4 << shift) + ac_dz32;
                    let mag =
                        (((u64::from(num) * u64::from(ac_recip)) >> 40) as i32).min(max_level);
                    let l = if c_q4 < 0 { -mag } else { mag };
                    any_nz |= l != 0;
                    *dst = l;
                }
            }
        } else {
            let dc_div = u128::from(q_div_mult * dc_q64);
            let ac_div = u128::from(q_div_mult * ac_q64);
            let dc_recip = (1u128 << 64).div_ceil(dc_div);
            let ac_recip = (1u128 << 64).div_ceil(ac_div);
            if let Some((&c0, rest_c)) = coeffs.split_first() {
                let abs_q4 = u64::from(c0.unsigned_abs());
                let num = q_mult * (abs_q4 << shift) + dc_dz;
                let mag =
                    (((u128::from(num) * dc_recip) >> 64) as u64).min(max_level as u64) as i32;
                let l = if c0 < 0 { -mag } else { mag };
                any_nz |= l != 0;
                dequant_buf[0] = l;
                for (&c_q4, dst) in rest_c.iter().zip(&mut dequant_buf[1..]) {
                    let abs_q4 = u64::from(c_q4.unsigned_abs());
                    let num = q_mult * (abs_q4 << shift) + ac_dz;
                    let mag =
                        (((u128::from(num) * ac_recip) >> 64) as u64).min(max_level as u64) as i32;
                    let l = if c_q4 < 0 { -mag } else { mag };
                    any_nz |= l != 0;
                    *dst = l;
                }
            }
        }
        if any_nz { order.eob(dequant_buf) } else { 0 }
    }

    /// Makes a block at `(plane, start_x, start_y, tx)` of the result of
    /// [`quantize`](Self::quantize), with its bits.
    fn finish_block(
        &mut self,
        (plane, start_x, start_y, tx): (usize, usize, usize, usize),
        tx_type: u8,
        mut eob: usize,
    ) -> (TxBlock, f64) {
        let trellis = match self.f.speed {
            SpeedPreset::Slow => eob > 1,
            SpeedPreset::Medium => {
                plane == 0 && eob >= if self.f.base_q_idx >= 120 { 2 } else { 6 }
            }
            SpeedPreset::Fast | SpeedPreset::Thorough => false,
        };
        let mut bits = None;
        if trellis && self.f.base_q_idx > 0 {
            let (last, cost) = self.rdoq_trellis(plane, start_x, start_y, tx, tx_type, eob);
            (eob, bits) = (last, Some(cost));
        }
        let reach = Order::of(tx, tx_type).reach[eob];
        let t = TxBlock {
            plane,
            start_x,
            start_y,
            tx,
            // An empty block has no type in the file, and chroma takes its types from luma.
            tx_type: if eob == 0 { DCT_DCT } else { tx_type },
            eob,
            levels: self.dequant_buf[..usize::from(reach)].to_vec(),
        };
        let bits = bits.unwrap_or_else(|| self.txb_bits(&t));
        (t, bits)
    }

    /// The decoder's reconstruct process for the levels of `t`.
    fn reconstruct(&mut self, t: &TxBlock) {
        let tx = t.tx;
        let bd = self.f.bit_depth;
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let (tw, th) = (w.min(32), h.min(32));
        let max = (1 << bd) - 1;
        let (dc_q, ac_q, shift) = self.quantizer(tx);
        let qm = self.qm_slice(t.plane, tx, t.tx_type);
        let limit = 1i32 << (7 + bd);
        let dequant = &mut self.dequant_buf[..tw * th];
        dequant[t.levels.len()..].fill(0);
        if let Some(m) = qm {
            for (i, (&l, dst)) in t.levels.iter().zip(dequant.iter_mut()).enumerate() {
                let base = if i == 0 { dc_q } else { ac_q };
                let step = (base * u32::from(m[i]) + 16) >> 5;
                let value = ((l.unsigned_abs().wrapping_mul(step) & 0xFF_FFFF) >> shift) as i32;
                *dst = if l < 0 {
                    (-value).max(-limit)
                } else {
                    value.min(limit - 1)
                };
            }
        } else if let Some((&l0, rest_l)) = t.levels.split_first() {
            let v0 = ((l0.unsigned_abs().wrapping_mul(dc_q) & 0xFF_FFFF) >> shift) as i32;
            dequant[0] = if l0 < 0 {
                (-v0).max(-limit)
            } else {
                v0.min(limit - 1)
            };
            for (&l, dst) in rest_l.iter().zip(&mut dequant[1..]) {
                let value = ((l.unsigned_abs().wrapping_mul(ac_q) & 0xFF_FFFF) >> shift) as i32;
                *dst = if l < 0 {
                    (-value).max(-limit)
                } else {
                    value.min(limit - 1)
                };
            }
        }
        let out = &mut self.f.planes[t.plane];
        let lossless = self.f.base_q_idx == 0;
        if t.eob == 1 && !lossless && t.tx_type == DCT_DCT {
            let mut dc = i64::from(dequant[0]);
            let round2 = |v: i64, n: u32| if n == 0 { v } else { (v + (1 << (n - 1))) >> n };
            if log2w.abs_diff(log2h) == 1 {
                dc = round2(dc * 2896, 12);
            }
            dc = round2(dc * 2896, 12);
            let col_range = (bd + 6).max(16);
            let (lo, hi) = (-(1i64 << (col_range - 1)), (1i64 << (col_range - 1)) - 1);
            dc = round2(dc, u32::from(TRANSFORM_ROW_SHIFT[tx])).clamp(lo, hi);
            dc = round2(dc * 2896, 12);
            let dc = round2(dc, 4) as i32;
            for i in 0..h {
                let idx = out.idx(t.start_x, t.start_y + i);
                for px in &mut out.data[idx..][..w] {
                    *px = S::from_i32_clamped(px.to_i32() + dc, max);
                }
            }
            return;
        }
        let residual = &mut self.resid_buf[..w * h];
        inverse_2d_into(
            dequant,
            th,
            log2w,
            log2h,
            t.tx_type,
            lossless,
            u32::from(TRANSFORM_ROW_SHIFT[tx]),
            bd,
            residual,
        );
        for i in 0..h {
            let idx = out.idx(t.start_x, t.start_y + i);
            let out_row = &mut out.data[idx..][..w];
            let res_row = &residual[i * w..][..w];
            for (dst, &r) in out_row.iter_mut().zip(res_row) {
                *dst = S::from_i32_clamped(dst.to_i32() + r, max);
            }
        }
    }

    fn all_zero_ctx(&self, plane: usize, tx: usize, x4: usize, y4: usize) -> usize {
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let (sx, sy) = self.f.sub(plane);
        let (max_x4, max_y4) = (self.f.mi_cols >> sx, self.f.mi_rows >> sy);
        let (cx0, ry0) = (self.col_start >> sx, self.row_start >> sy);
        let (w, h) = (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx]));
        let bsize = self.residual_size(self.b.size, plane);
        let bw = 4 * usize::from(NUM_4X4_BLOCKS_WIDE[bsize]);
        let bh = 4 * usize::from(NUM_4X4_BLOCKS_HIGH[bsize]);
        let above = (x4..x4 + w4).filter(|&x| x < max_x4);
        let left = (y4..y4 + h4).filter(|&y| y < max_y4);
        if plane == 0 {
            let top = above
                .map(|x| self.above_level[0][x - cx0])
                .max()
                .unwrap_or(0);
            let left = left.map(|y| self.left_level[0][y - ry0]).max().unwrap_or(0);
            if bw == w && bh == h {
                0
            } else if top == 0 && left == 0 {
                1
            } else if top == 0 || left == 0 {
                2 + usize::from(top.max(left) > 3)
            } else if top.max(left) <= 3 {
                4
            } else if top.min(left) <= 3 {
                5
            } else {
                6
            }
        } else {
            let a = above.fold(0, |acc, x| {
                acc | self.above_level[plane][x - cx0] | self.above_dc[plane][x - cx0]
            });
            let l = left.fold(0, |acc, y| {
                acc | self.left_level[plane][y - ry0] | self.left_dc[plane][y - ry0]
            });
            7 + usize::from(a != 0) + usize::from(l != 0) + if bw * bh > w * h { 3 } else { 0 }
        }
    }
}

/// Stage 3 entropy emitter for one analyzed tile.
pub(crate) struct TileEmitter<'a> {
    f: &'a mut EmitState,
    enc: SymbolEncoder,
    cdf: Box<Cdfs>,
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
    above_level: [Vec<u8>; 3],
    above_dc: [Vec<u8>; 3],
    left_level: [Vec<u8>; 3],
    left_dc: [Vec<u8>; 3],
    palettes: Neighbours,
    b: Block,
    enable_cdef: bool,
    cdef_bits: u8,
    cdef_idx: &'a [i8],
    cdef_stride: usize,
    cdef_emitted: Vec<bool>,
    restoration: Option<LrParams>,
    lr_units: &'a [Vec<LrUnit>; 3],
    ref_lr_wiener: [[[i32; 3]; 2]; 3],
    ref_sgr_xqd: [[i32; 2]; 3],
    lr_emitted: [Vec<bool>; 3],
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_tile(
    tile: &AnalyzedTile,
    f: &mut EmitState,
    cdef_bits: u8,
    cdef_idx: &[i8],
    cdef_stride: usize,
    restoration: Option<LrParams>,
    lr_units: &[Vec<LrUnit>; 3],
    init_cdf: Option<&Cdfs>,
) -> (Vec<u8>, Box<Cdfs>) {
    let mut emitter = TileEmitter::new(
        (tile.row_start, tile.row_end),
        (tile.col_start, tile.col_end),
        f,
        cdef_bits,
        cdef_idx,
        cdef_stride,
        restoration,
        lr_units,
        init_cdf,
    );
    let mut cur_r = usize::MAX;
    for &(r, c, ref node) in &tile.superblocks {
        if r != cur_r {
            cur_r = r;
            emitter.start_row();
        }
        emitter.emit_lr(r, c);
        emitter.emit_partition(node);
        crate::progress::tick();
    }
    let bytes = emitter.enc.finish();
    (bytes, emitter.cdf)
}

impl<'a> TileEmitter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        rows: (usize, usize),
        cols: (usize, usize),
        f: &'a mut EmitState,
        cdef_bits: u8,
        cdef_idx: &'a [i8],
        cdef_stride: usize,
        restoration: Option<LrParams>,
        lr_units: &'a [Vec<LrUnit>; 3],
        init_cdf: Option<&Cdfs>,
    ) -> Self {
        let above = (cols.1 - cols.0).next_multiple_of(32) + 32;
        let left = (rows.1 - rows.0).next_multiple_of(32) + 32;
        let enable_cdef = f.base_q_idx > 0 && !cdef_idx.is_empty();
        let lr_emitted = std::array::from_fn(|p| vec![false; lr_units[p].len()]);
        Self {
            enc: SymbolEncoder::new(false),
            cdf: init_cdf
                .cloned()
                .map(Box::new)
                .unwrap_or_else(|| Cdfs::new(q_ctx(f.base_q_idx))),
            row_start: rows.0,
            row_end: rows.1,
            col_start: cols.0,
            col_end: cols.1,
            above_level: std::array::from_fn(|_| vec![0; above]),
            above_dc: std::array::from_fn(|_| vec![0; above]),
            left_level: std::array::from_fn(|_| vec![0; left]),
            left_dc: std::array::from_fn(|_| vec![0; left]),
            palettes: if f.screen_content {
                Neighbours::new(above, left)
            } else {
                Neighbours::default()
            },
            b: Block::default(),
            enable_cdef,
            cdef_bits,
            cdef_idx,
            cdef_stride,
            cdef_emitted: vec![false; cdef_idx.len().max(1)],
            restoration,
            lr_units,
            ref_lr_wiener: [[[3, -7, 15]; 2]; 3],
            ref_sgr_xqd: [[-32, 31]; 3],
            lr_emitted,
            f,
        }
    }

    /// Starts a row of superblocks.
    fn start_row(&mut self) {
        for p in 0..3 {
            self.left_level[p].fill(0);
            self.left_dc[p].fill(0);
        }
    }

    fn is_inside(&self, row: isize, col: isize) -> bool {
        col >= self.col_start as isize
            && col < self.col_end as isize
            && row >= self.row_start as isize
            && row < self.row_end as isize
    }

    fn emit_lr(&mut self, r: usize, c: usize) {
        let Some(lr) = self.restoration else {
            return;
        };
        let (sx_frame, sy_frame) = (self.f.sub_x == 1, self.f.sub_y == 1);
        for plane in 0..self.f.num_planes {
            let frame_type = lr.types[plane];
            if frame_type == 0 {
                continue;
            }
            let (sx, sy) = self.f.sub(plane);
            let unit = usize::from(lr.unit_size(plane, sx_frame, sy_frame));
            let pw = (self.f.width + sx) >> sx;
            let ph = (self.f.height + sy) >> sy;
            let unit_cols = ((pw + (unit >> 1)) / unit).max(1);
            let unit_rows = ((ph + (unit >> 1)) / unit).max(1);
            let row_start = (r * (4 >> sy)).div_ceil(unit);
            let row_end = unit_rows.min(((r + 16) * (4 >> sy)).div_ceil(unit));
            let col_start = (c * (4 >> sx)).div_ceil(unit);
            let col_end = unit_cols.min(((c + 16) * (4 >> sx)).div_ceil(unit));
            for ur in row_start..row_end {
                for uc in col_start..col_end {
                    let index = ur * unit_cols + uc;
                    if self.lr_emitted[plane][index] {
                        continue;
                    }
                    self.lr_emitted[plane][index] = true;
                    let u = self.lr_units[plane][index];
                    match frame_type {
                        2 => self
                            .enc
                            .symbol(&mut self.cdf.use_wiener, usize::from(u.kind == 1)),
                        3 => self
                            .enc
                            .symbol(&mut self.cdf.use_sgrproj, usize::from(u.kind == 2)),
                        _ => self
                            .enc
                            .symbol(&mut self.cdf.restoration_type, usize::from(u.kind)),
                    }
                    if u.kind == 1 {
                        const MIN: [i32; 3] = [-5, -23, -17];
                        const MAX: [i32; 3] = [10, 8, 46];
                        const K: [u32; 3] = [1, 2, 3];
                        for pass in 0..2 {
                            for j in usize::from(plane > 0)..3 {
                                let r = self.ref_lr_wiener[plane][pass][j];
                                let v = u.wiener[pass][j];
                                self.enc.signed_subexp(MIN[j], MAX[j] + 1, K[j], r, v);
                                self.ref_lr_wiener[plane][pass][j] = v;
                            }
                        }
                    } else if u.kind == 2 {
                        const MIN: [i32; 2] = [-96, -32];
                        const MAX: [i32; 2] = [31, 95];
                        self.enc.literal(4, u32::from(u.sgr_set));
                        let set = usize::from(u.sgr_set);
                        for i in 0..2 {
                            let val = if heifer_av1_dec::spec_tables::SGR_PARAMS[set][i * 2] != 0 {
                                let v = u.sgr_xqd[i];
                                self.enc.signed_subexp(
                                    MIN[i],
                                    MAX[i] + 1,
                                    4,
                                    self.ref_sgr_xqd[plane][i],
                                    v,
                                );
                                v
                            } else if i == 1 {
                                ((1 << 7) - self.ref_sgr_xqd[plane][0]).clamp(MIN[i], MAX[i])
                            } else {
                                0
                            };
                            self.ref_sgr_xqd[plane][i] = val;
                        }
                    }
                }
            }
        }
    }

    fn emit_partition(&mut self, node: &PartitionNode) {
        match node {
            PartitionNode::Leaf(b) => self.emit_block(b),
            PartitionNode::Branch {
                r,
                c,
                bsize,
                partition,
                write_symbol,
                has_rows,
                has_cols,
                children,
            } => {
                if *write_symbol {
                    let bsl = MI_WIDTH_LOG2[*bsize];
                    let avail_u = self.is_inside(*r as isize - 1, *c as isize);
                    let avail_l = self.is_inside(*r as isize, *c as isize - 1);
                    let f = &*self.f;
                    let above =
                        avail_u && MI_WIDTH_LOG2[usize::from(f.mi_sizes[f.mi(*r - 1, *c)])] < bsl;
                    let left =
                        avail_l && MI_HEIGHT_LOG2[usize::from(f.mi_sizes[f.mi(*r, *c - 1)])] < bsl;
                    let ctx = usize::from(left) * 2 + usize::from(above);
                    if *has_rows && *has_cols {
                        match bsl {
                            1 => self.enc.symbol(&mut self.cdf.partition_w8[ctx], *partition),
                            2 => self
                                .enc
                                .symbol(&mut self.cdf.partition_w16[ctx], *partition),
                            3 => self
                                .enc
                                .symbol(&mut self.cdf.partition_w32[ctx], *partition),
                            4 => self
                                .enc
                                .symbol(&mut self.cdf.partition_w64[ctx], *partition),
                            _ => self
                                .enc
                                .symbol(&mut self.cdf.partition_w128[ctx], *partition),
                        }
                    } else {
                        let p = partition_cdf(&self.cdf, bsl, ctx);
                        let prob = |i: usize| i32::from(p[i]) - i32::from(p[i - 1]);
                        let mut psum = if *has_cols {
                            prob(PARTITION_VERT)
                                + prob(PARTITION_SPLIT)
                                + prob(PARTITION_HORZ_A)
                                + prob(PARTITION_VERT_A)
                                + prob(PARTITION_VERT_B)
                        } else {
                            prob(PARTITION_HORZ)
                                + prob(PARTITION_SPLIT)
                                + prob(PARTITION_HORZ_A)
                                + prob(PARTITION_HORZ_B)
                                + prob(PARTITION_VERT_A)
                        };
                        psum += prob(if *has_cols {
                            PARTITION_VERT_4
                        } else {
                            PARTITION_HORZ_4
                        });
                        let cdf = [((1 << 15) - psum) as u16, 1 << 15, 0];
                        self.enc
                            .symbol_fixed(&cdf, usize::from(*partition == PARTITION_SPLIT));
                    }
                }
                for child in children {
                    self.emit_partition(child);
                }
            }
        }
    }

    fn emit_block(&mut self, b: &BlockDecision) {
        self.b = Block {
            row: b.row,
            col: b.col,
            size: b.size,
            bw4: b.bw4,
            bh4: b.bh4,
            has_chroma: b.has_chroma,
            avail_u: b.avail_u,
            avail_l: b.avail_l,
            is_inter: b.is_inter,
            y_mode: b.y_mode,
            angle_delta_y: b.angle_delta_y,
            uv_mode: b.uv_mode,
            cfl_alpha_u: b.cfl_alpha_u,
            cfl_alpha_v: b.cfl_alpha_v,
            angle_delta_uv: b.angle_delta_uv,
            filter_intra_mode: b.filter_intra_mode,
            tx_size: b.tx_size,
            tx_depth: b.tx_depth,
            ..Block::default()
        };
        let skip = b.skip_mode || b.txbs.iter().all(|t| t.eob == 0);
        let (r, c, size, bw4, bh4) = (b.row, b.col, b.size, b.bw4, b.bh4);

        // 0. skip_mode (inter frames with skip_mode_frames)
        if self.f.skip_mode_frames.is_some() && bw4.min(bh4) >= 2 {
            let sm_ctx = {
                let f = &*self.f;
                usize::from(b.avail_u && f.skip_modes[f.mi(r - 1, c)])
                    + usize::from(b.avail_l && f.skip_modes[f.mi(r, c - 1)])
            };
            self.enc
                .symbol(&mut self.cdf.skip_mode[sm_ctx], usize::from(b.skip_mode));
        }

        if b.skip_mode {
            for row in r..r + bh4 {
                let i = self.f.mi(row, c);
                self.f.y_modes[i..i + bw4].fill(b.y_mode);
                self.f.is_inters[i..i + bw4].fill(true);
                self.f.skip_modes[i..i + bw4].fill(true);
                self.f.ref_frames[i..i + bw4].fill(b.ref_frame);
                self.f.mvs[i..i + bw4].fill(b.mvs);
                self.f.tx_sizes[i..i + bw4].fill(b.tx_size as u8);
                self.f.skips[i..i + bw4].fill(true);
                self.f.mi_sizes[i..i + bw4].fill(size as u8);
            }
            for plane in 0..1 + 2 * usize::from(b.has_chroma) {
                let (sx, sy) = self.f.sub(plane);
                let c0 = (b.col - self.col_start) >> sx;
                let r0 = (b.row - self.row_start) >> sy;
                let cw = (b.bw4 >> sx).max(1);
                let ch = (b.bh4 >> sy).max(1);
                for i in c0..c0 + cw {
                    self.above_level[plane][i] = 0;
                    self.above_dc[plane][i] = 0;
                }
                for i in r0..r0 + ch {
                    self.left_level[plane][i] = 0;
                    self.left_dc[plane][i] = 0;
                }
            }
            return;
        }

        // 1. skip
        let skip_ctx = {
            let f = &*self.f;
            usize::from(b.avail_u && f.skips[f.mi(r - 1, c)])
                + usize::from(b.avail_l && f.skips[f.mi(r, c - 1)])
        };
        self.enc
            .symbol(&mut self.cdf.skip[skip_ctx], usize::from(skip));

        // 1b. intra_segment_id() when segmentation is enabled (`seg_id_pre_skip` is false).
        if self.f.seg_q_deltas.is_some() {
            let (pred, seg_ctx) = {
                let f = &*self.f;
                let get = |row: usize, col: usize| i32::from(f.segment_ids[f.mi(row, col)]);
                let prev_ul = if b.avail_u && b.avail_l {
                    get(r - 1, c - 1)
                } else {
                    -1
                };
                let prev_u = if b.avail_u { get(r - 1, c) } else { -1 };
                let prev_l = if b.avail_l { get(r, c - 1) } else { -1 };
                let pred = if prev_u == -1 {
                    prev_l.max(0)
                } else if prev_l == -1 || prev_ul == prev_u {
                    prev_u
                } else {
                    prev_l
                };
                let ctx = if prev_ul < 0 {
                    0
                } else if prev_ul == prev_u && prev_ul == prev_l {
                    2
                } else if prev_ul == prev_u || prev_ul == prev_l || prev_u == prev_l {
                    1
                } else {
                    0
                };
                (pred, ctx)
            };
            let seg_id = if skip {
                pred as u8
            } else {
                let v = neg_interleave(i32::from(b.segment_id), pred, 8) as usize;
                self.enc.symbol(&mut self.cdf.segment_id[seg_ctx], v);
                b.segment_id
            };
            for row in r..r + bh4 {
                let i = self.f.mi(row, c);
                self.f.segment_ids[i..i + bw4].fill(seg_id);
            }
        }

        // 2. read_cdef() right after read_skip()
        if !skip && self.enable_cdef {
            let sb = (r >> 4) * self.cdef_stride + (c >> 4);
            if !self.cdef_emitted[sb] {
                self.cdef_emitted[sb] = true;
                self.enc
                    .literal(u32::from(self.cdef_bits), self.cdef_idx[sb].max(0) as u32);
            }
        }

        // 3. inter / intra mode info
        let bw = 4 * bw4;
        let bh = 4 * bh4;
        if self.f.block_copy {
            self.enc
                .symbol(&mut self.cdf.intrabc, usize::from(b.is_inter));
        }
        if self.f.block_copy && b.is_inter {
            let grid = MiGrid {
                mi_rows: self.f.mi_rows,
                mi_cols: self.f.mi_cols,
                mi_row0: self.f.mi_row0,
                mi_col0: self.f.mi_col0,
                mi_stride: self.f.mi_stride,
                row_start: self.row_start,
                row_end: self.row_end,
                col_start: self.col_start,
                col_end: self.col_end,
                is_inters: &self.f.is_inters,
                ref_frames: &self.f.ref_frames,
                mvs: &self.f.mvs,
                y_modes: &self.f.y_modes,
                mi_sizes: &self.f.mi_sizes,
            };
            let stack = inter::find_mv_stack(&grid, r, c, bw4, bh4, b.ref_frame, &[false; 8]);
            let place = Place {
                row: r,
                col: c,
                bw4,
                bh4,
                rows: self.row_start..self.row_end,
                cols: self.col_start..self.col_end,
            };
            let pred = place.predicted([stack.mvs[0][0], stack.mvs[1][0]]);
            let diff = [b.mvs[0][0] - pred[0], b.mvs[0][1] - pred[1]];
            intrabc::write_vector(&mut self.enc, &mut self.cdf, diff);
        } else if self.f.is_inter_frame {
            let above_ref = if b.avail_u {
                self.f.ref_frames[self.f.mi(r - 1, c)]
            } else {
                [INTRA_FRAME, NONE]
            };
            let left_ref = if b.avail_l {
                self.f.ref_frames[self.f.mi(r, c - 1)]
            } else {
                [INTRA_FRAME, NONE]
            };
            let ctx = inter::is_inter_ctx(
                b.avail_u,
                b.avail_l,
                above_ref[0] <= INTRA_FRAME,
                left_ref[0] <= INTRA_FRAME,
            );
            self.enc
                .symbol(&mut self.cdf.is_inter[ctx], usize::from(b.is_inter));
            if b.is_inter {
                inter::encode_ref_frames(
                    &mut self.enc,
                    &mut self.cdf,
                    self.f.reference_select,
                    bw4,
                    bh4,
                    b.avail_u,
                    b.avail_l,
                    above_ref,
                    left_ref,
                    b.ref_frame,
                );
                let stack = {
                    let grid = MiGrid {
                        mi_rows: self.f.mi_rows,
                        mi_cols: self.f.mi_cols,
                        mi_row0: self.f.mi_row0,
                        mi_col0: self.f.mi_col0,
                        mi_stride: self.f.mi_stride,
                        row_start: self.row_start,
                        row_end: self.row_end,
                        col_start: self.col_start,
                        col_end: self.col_end,
                        is_inters: &self.f.is_inters,
                        ref_frames: &self.f.ref_frames,
                        mvs: &self.f.mvs,
                        y_modes: &self.f.y_modes,
                        mi_sizes: &self.f.mi_sizes,
                    };
                    inter::find_mv_stack(
                        &grid,
                        r,
                        c,
                        bw4,
                        bh4,
                        b.ref_frame,
                        &self.f.ref_frame_sign_bias,
                    )
                };
                let compound = b.ref_frame[1] > INTRA_FRAME;
                inter::encode_inter_mode(
                    &mut self.enc,
                    &mut self.cdf,
                    &stack,
                    compound,
                    b.y_mode,
                    b.ref_mv_idx,
                );
                let pred_pos = if stack.count <= 1 { 0 } else { b.ref_mv_idx };
                if matches!(b.y_mode, NEWMV | NEW_NEWMV | NEW_NEARESTMV | NEW_NEARMV) {
                    let pred0 = stack.mvs[pred_pos][0];
                    inter::write_mv(
                        &mut self.enc,
                        &mut self.cdf,
                        [b.mvs[0][0] - pred0[0], b.mvs[0][1] - pred0[1]],
                    );
                }
                if compound && matches!(b.y_mode, NEW_NEWMV | NEAREST_NEWMV | NEAR_NEWMV) {
                    let pred1 = stack.mvs[pred_pos][1];
                    inter::write_mv(
                        &mut self.enc,
                        &mut self.cdf,
                        [b.mvs[1][0] - pred1[0], b.mvs[1][1] - pred1[1]],
                    );
                }
                if self.f.enable_jnt_comp && compound {
                    let above_cidx = if b.avail_u {
                        self.f.compound_idxs[self.f.mi(r - 1, c)]
                    } else {
                        1
                    };
                    let left_cidx = if b.avail_l {
                        self.f.compound_idxs[self.f.mi(r, c - 1)]
                    } else {
                        1
                    };
                    let ctx = inter::compound_idx_ctx(
                        &self.f.ref_order_hints,
                        self.f.order_hint,
                        b.ref_frame,
                        b.avail_u,
                        b.avail_l,
                        above_ref,
                        left_ref,
                        above_cidx,
                        left_cidx,
                    );
                    self.enc
                        .symbol(&mut self.cdf.compound_idx[ctx], usize::from(b.comp_idx));
                }
            } else {
                self.enc.symbol(
                    &mut self.cdf.y_mode[usize::from(SIZE_GROUP[size])],
                    usize::from(b.y_mode),
                );
            }
        } else {
            let (above, left) = {
                let f = &*self.f;
                let a = if b.avail_u {
                    f.y_modes[f.mi(r - 1, c)]
                } else {
                    DC_PRED
                };
                let l = if b.avail_l {
                    f.y_modes[f.mi(r, c - 1)]
                } else {
                    DC_PRED
                };
                (
                    usize::from(INTRA_MODE_CONTEXT[usize::from(a)]),
                    usize::from(INTRA_MODE_CONTEXT[usize::from(l)]),
                )
            };
            self.enc.symbol(
                &mut self.cdf.intra_frame_y_mode[above][left],
                usize::from(b.y_mode),
            );
        }

        if !b.is_inter {
            if size >= BLOCK_8X8 && predict::is_directional(b.y_mode) {
                self.enc.symbol(
                    &mut self.cdf.angle_delta[usize::from(b.y_mode) - 1],
                    (b.angle_delta_y + 3) as usize,
                );
            }

            // 4. uv_mode + cfl + angle_delta_uv
            if b.has_chroma {
                let uv = usize::from(b.uv_mode);
                let ym = usize::from(b.y_mode);
                let cfl_allowed = if self.f.base_q_idx == 0 {
                    SUBSAMPLED_SIZE[size][self.f.sub_x][self.f.sub_y] == BLOCK_4X4 as u8
                } else {
                    bw.max(bh) <= 32
                };
                if cfl_allowed {
                    self.enc.symbol(&mut self.cdf.uv_mode_cfl_allowed[ym], uv);
                } else {
                    self.enc
                        .symbol(&mut self.cdf.uv_mode_cfl_not_allowed[ym], uv);
                }
                if b.uv_mode == UV_CFL_PRED {
                    let sign = |a: i32| match a {
                        ..0 => 1usize,
                        0 => 0usize,
                        _ => 2usize,
                    };
                    let (su, sv) = (sign(b.cfl_alpha_u), sign(b.cfl_alpha_v));
                    self.enc.symbol(&mut self.cdf.cfl_sign, su * 3 + sv - 1);
                    if su != 0 {
                        let ctx = (su.max(1) - 1) * 3 + sv;
                        self.enc.symbol(
                            &mut self.cdf.cfl_alpha[ctx],
                            b.cfl_alpha_u.unsigned_abs() as usize - 1,
                        );
                    }
                    if sv != 0 {
                        let ctx = (sv.max(1) - 1) * 3 + su;
                        self.enc.symbol(
                            &mut self.cdf.cfl_alpha[ctx],
                            b.cfl_alpha_v.unsigned_abs() as usize - 1,
                        );
                    }
                }
                if size >= BLOCK_8X8 && predict::is_directional(b.uv_mode) {
                    self.enc.symbol(
                        &mut self.cdf.angle_delta[usize::from(b.uv_mode) - 1],
                        (b.angle_delta_uv + 3) as usize,
                    );
                }
            }

            // 5. palette_mode_info()
            if self.f.screen_content && palette_size(size) {
                self.write_palette_info(b);
            }

            // 6. filter_intra_mode_info()
            if self.f.filter_intra
                && b.y_mode == DC_PRED
                && b.palettes[0].is_none()
                && bw.max(bh) <= 32
            {
                self.enc.symbol(
                    &mut self.cdf.filter_intra[size],
                    usize::from(b.filter_intra_mode.is_some()),
                );
                if let Some(m) = b.filter_intra_mode {
                    self.enc
                        .symbol(&mut self.cdf.filter_intra_mode, usize::from(m));
                }
            }
        }

        // 7. palette_tokens()
        for palette in b.palettes.iter().flatten() {
            palette.write_indices(&mut self.enc, &mut self.cdf);
        }

        // 8. read_block_tx_size()
        if self.f.base_q_idx > 0 && size > BLOCK_4X4 && self.f.tx_mode_select {
            if b.is_inter {
                if !skip {
                    let max = usize::from(MAX_TX_SIZE_RECT[size]);
                    let (w4, h4) = (
                        usize::from(TX_WIDTH[max]) >> 2,
                        usize::from(TX_HEIGHT[max]) >> 2,
                    );
                    for sr in (r..r + bh4).step_by(h4) {
                        for sc in (c..c + bw4).step_by(w4) {
                            self.write_var_tx_size(
                                sr, sc, max, 0, b.tx_depth, b.avail_u, b.avail_l, r, c, size,
                            );
                        }
                    }
                }
            } else {
                let max_rect = usize::from(MAX_TX_SIZE_RECT[size]);
                let above_w = if b.avail_u {
                    let i = self.f.mi(r - 1, c);
                    if self.f.has_vectors() && self.f.is_inters[i] {
                        4 * NUM_4X4_BLOCKS_WIDE[usize::from(self.f.mi_sizes[i])]
                    } else {
                        TX_WIDTH[usize::from(self.f.tx_sizes[i])]
                    }
                } else {
                    0
                };
                let left_h = if b.avail_l {
                    let i = self.f.mi(r, c - 1);
                    if self.f.has_vectors() && self.f.is_inters[i] {
                        4 * NUM_4X4_BLOCKS_HIGH[usize::from(self.f.mi_sizes[i])]
                    } else {
                        TX_HEIGHT[usize::from(self.f.tx_sizes[i])]
                    }
                } else {
                    0
                };
                let ctx = usize::from(above_w >= TX_WIDTH[max_rect])
                    + usize::from(left_h >= TX_HEIGHT[max_rect]);
                match MAX_TX_DEPTH[size] {
                    4 => self.enc.symbol(&mut self.cdf.tx_64x64[ctx], b.tx_depth),
                    3 => self.enc.symbol(&mut self.cdf.tx_32x32[ctx], b.tx_depth),
                    2 => self.enc.symbol(&mut self.cdf.tx_16x16[ctx], b.tx_depth),
                    _ => self.enc.symbol(&mut self.cdf.tx_8x8[ctx], b.tx_depth),
                }
            }
        }

        // 9. Update neighbor state before residual coding (exact decoder order).
        if self.f.screen_content {
            let at = (r - self.row_start, c - self.col_start);
            let palettes = b.palettes.each_ref().map(Option::as_deref);
            self.palettes.fill(at, (bw4, bh4), palettes);
        }
        for row in r..r + bh4 {
            let i = self.f.mi(row, c);
            self.f.y_modes[i..i + bw4].fill(b.y_mode);
            if !b.is_inter && b.has_chroma {
                self.f.uv_modes[i..i + bw4].fill(b.uv_mode);
            }
            if self.f.has_vectors() {
                self.f.is_inters[i..i + bw4].fill(b.is_inter);
                if self.f.is_inter_frame {
                    self.f.skip_modes[i..i + bw4].fill(false);
                }
                self.f.ref_frames[i..i + bw4].fill(b.ref_frame);
                if self.f.enable_jnt_comp {
                    self.f.compound_idxs[i..i + bw4].fill(b.comp_idx);
                }
                if b.is_inter {
                    self.f.mvs[i..i + bw4].fill(b.mvs);
                }
            }
            if !(b.is_inter
                && !skip
                && self.f.base_q_idx > 0
                && self.f.tx_mode_select
                && size > BLOCK_4X4)
            {
                self.f.tx_sizes[i..i + bw4].fill(b.tx_size as u8);
            }
            self.f.skips[i..i + bw4].fill(skip);
            self.f.mi_sizes[i..i + bw4].fill(size as u8);
        }

        // 10. coeffs
        if skip {
            for plane in 0..1 + 2 * usize::from(b.has_chroma) {
                let (sx, sy) = self.f.sub(plane);
                let c0 = (b.col - self.col_start) >> sx;
                let r0 = (b.row - self.row_start) >> sy;
                let cw = (b.bw4 >> sx).max(1);
                let ch = (b.bh4 >> sy).max(1);
                for i in c0..c0 + cw {
                    self.above_level[plane][i] = 0;
                    self.above_dc[plane][i] = 0;
                }
                for i in r0..r0 + ch {
                    self.left_level[plane][i] = 0;
                    self.left_dc[plane][i] = 0;
                }
            }
        } else {
            for t in &b.txbs {
                self.write_coeffs(t);
            }
        }
    }

    /// `palette_mode_info()`.
    fn write_palette_info(&mut self, b: &BlockDecision) {
        let size_ctx = palette_size_ctx(b.size);
        let (row, col) = (b.row - self.row_start, b.col - self.col_start);
        let [y, uv] = &b.palettes;
        let bd = self.f.bit_depth;
        if b.y_mode == DC_PRED {
            let ctx = self.palettes.ctx(row, col, b.avail_u, b.avail_l);
            let cdf = &mut self.cdf.palette_y_mode[size_ctx][ctx];
            self.enc.symbol(cdf, usize::from(y.is_some()));
        }
        if let Some(y) = y {
            let cache = self.palettes.cache(0, row, col, b.avail_u, b.avail_l);
            y.write_colors(&mut self.enc, &mut self.cdf, size_ctx, &cache, bd);
        }
        if b.has_chroma && b.uv_mode == DC_PRED {
            let cdf = &mut self.cdf.palette_uv_mode[usize::from(y.is_some())];
            self.enc.symbol(cdf, usize::from(uv.is_some()));
        }
        if let Some(uv) = uv {
            let cache = self.palettes.cache(1, row, col, b.avail_u, b.avail_l);
            uv.write_colors(&mut self.enc, &mut self.cdf, size_ctx, &cache, bd);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_var_tx_size(
        &mut self,
        row: usize,
        col: usize,
        tx: usize,
        depth: usize,
        target_depth: usize,
        avail_u: bool,
        avail_l: bool,
        b_row: usize,
        b_col: usize,
        size: usize,
    ) {
        if row >= self.f.mi_rows || col >= self.f.mi_cols {
            return;
        }
        let split = depth < target_depth && tx != 0 && depth < 2;
        if tx != 0 && depth < 2 {
            let above_w = if row == b_row {
                if !avail_u {
                    64
                } else {
                    let i = self.f.mi(row - 1, col);
                    if self.f.skips[i] && self.f.is_inters[i] {
                        4 * usize::from(NUM_4X4_BLOCKS_WIDE[usize::from(self.f.mi_sizes[i])])
                    } else {
                        usize::from(TX_WIDTH[usize::from(self.f.tx_sizes[i])])
                    }
                }
            } else {
                usize::from(TX_WIDTH[usize::from(self.f.tx_sizes[self.f.mi(row - 1, col)])])
            };
            let left_h = if col == b_col {
                if !avail_l {
                    64
                } else {
                    let i = self.f.mi(row, col - 1);
                    if self.f.skips[i] && self.f.is_inters[i] {
                        4 * usize::from(NUM_4X4_BLOCKS_HIGH[usize::from(self.f.mi_sizes[i])])
                    } else {
                        usize::from(TX_HEIGHT[usize::from(self.f.tx_sizes[i])])
                    }
                }
            } else {
                usize::from(TX_HEIGHT[usize::from(self.f.tx_sizes[self.f.mi(row, col - 1)])])
            };
            let above = above_w < usize::from(TX_WIDTH[tx]);
            let left = left_h < usize::from(TX_HEIGHT[tx]);
            let bw = 4 * usize::from(NUM_4X4_BLOCKS_WIDE[size]);
            let bh = 4 * usize::from(NUM_4X4_BLOCKS_HIGH[size]);
            let max_sq = (bw.max(bh).min(64).ilog2() - 2) as usize;
            let ctx = usize::from(usize::from(TX_SIZE_SQR_UP[tx]) != max_sq) * 3
                + (4 - max_sq) * 6
                + usize::from(above)
                + usize::from(left);
            self.enc
                .symbol(&mut self.cdf.txfm_split[ctx], usize::from(split));
        }
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        if split {
            let sub = usize::from(SPLIT_TX_SIZE[tx]);
            let (step_w, step_h) = (
                usize::from(TX_WIDTH[sub]) >> 2,
                usize::from(TX_HEIGHT[sub]) >> 2,
            );
            for i in (0..h4).step_by(step_h) {
                for j in (0..w4).step_by(step_w) {
                    self.write_var_tx_size(
                        row + i,
                        col + j,
                        sub,
                        depth + 1,
                        target_depth,
                        avail_u,
                        avail_l,
                        b_row,
                        b_col,
                        size,
                    );
                }
            }
        } else {
            for i in 0..h4 {
                let start = self.f.mi(row + i, col);
                self.f.tx_sizes[start..start + w4].fill(tx as u8);
            }
        }
    }

    fn residual_size(&self, size: usize, plane: usize) -> usize {
        let (sx, sy) = self.f.sub(plane);
        usize::from(SUBSAMPLED_SIZE[size][sx][sy])
    }

    fn all_zero_ctx(&self, plane: usize, tx: usize, x4: usize, y4: usize) -> usize {
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let (sx, sy) = self.f.sub(plane);
        let (max_x4, max_y4) = (self.f.mi_cols >> sx, self.f.mi_rows >> sy);
        let (cx0, ry0) = (self.col_start >> sx, self.row_start >> sy);
        let (w, h) = (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx]));
        let bsize = self.residual_size(self.b.size, plane);
        let bw = 4 * usize::from(NUM_4X4_BLOCKS_WIDE[bsize]);
        let bh = 4 * usize::from(NUM_4X4_BLOCKS_HIGH[bsize]);
        let above = (x4..x4 + w4).filter(|&x| x < max_x4);
        let left = (y4..y4 + h4).filter(|&y| y < max_y4);
        if plane == 0 {
            let top = above
                .map(|x| self.above_level[0][x - cx0])
                .max()
                .unwrap_or(0);
            let left = left.map(|y| self.left_level[0][y - ry0]).max().unwrap_or(0);
            if bw == w && bh == h {
                0
            } else if top == 0 && left == 0 {
                1
            } else if top == 0 || left == 0 {
                2 + usize::from(top.max(left) > 3)
            } else if top.max(left) <= 3 {
                4
            } else if top.min(left) <= 3 {
                5
            } else {
                6
            }
        } else {
            let a = above.fold(0, |acc, x| {
                acc | self.above_level[plane][x - cx0] | self.above_dc[plane][x - cx0]
            });
            let l = left.fold(0, |acc, y| {
                acc | self.left_level[plane][y - ry0] | self.left_dc[plane][y - ry0]
            });
            7 + usize::from(a != 0) + usize::from(l != 0) + if bw * bh > w * h { 3 } else { 0 }
        }
    }

    fn dc_sign_ctx(&self, plane: usize, tx: usize, x4: usize, y4: usize) -> usize {
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let (sx, sy) = self.f.sub(plane);
        let (max_x4, max_y4) = (self.f.mi_cols >> sx, self.f.mi_rows >> sy);
        let (cx0, ry0) = (self.col_start >> sx, self.row_start >> sy);
        let weight = |s: u8| match s {
            1 => -1,
            2 => 1,
            _ => 0,
        };
        let dc_sign: i32 = (x4..x4 + w4)
            .filter(|&x| x < max_x4)
            .map(|x| weight(self.above_dc[plane][x - cx0]))
            .chain(
                (y4..y4 + h4)
                    .filter(|&y| y < max_y4)
                    .map(|y| weight(self.left_dc[plane][y - ry0])),
            )
            .sum();
        match dc_sign {
            ..0 => 1,
            0 => 0,
            _ => 2,
        }
    }

    fn tx_set(&self, tx: usize) -> usize {
        let (sqr, sqr_up) = (TX_SIZE_SQR[tx], TX_SIZE_SQR_UP[tx]);
        if sqr_up > 3 {
            0
        } else if self.b.is_inter {
            if self.f.reduced_tx_set || sqr_up == 3 {
                3
            } else if sqr == 2 {
                2
            } else {
                1
            }
        } else if sqr_up == 3 {
            0
        } else if self.f.reduced_tx_set || sqr == 2 {
            2
        } else {
            1
        }
    }

    fn write_coeffs(&mut self, t: &TxBlock) {
        let (plane, tx) = (t.plane, t.tx);
        let (x4, y4) = (t.start_x >> 2, t.start_y >> 2);
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let tx_ctx = usize::from(TX_SIZE_SQR[tx] + TX_SIZE_SQR_UP[tx]).div_ceil(2);
        let ptype = usize::from(plane > 0);
        let ctx = self.all_zero_ctx(plane, tx, x4, y4);
        self.enc
            .symbol(&mut self.cdf.txb_skip[tx_ctx][ctx], usize::from(t.eob == 0));
        let mut cul_level = 0u32;
        let mut dc_category = 0u8;
        if t.eob > 0 {
            if plane == 0 {
                self.write_tx_type(tx, t.tx_type);
            }
            let class = tx_class(t.tx_type);
            let scan = &scan(tx, t.tx_type)[..t.eob];
            let multisize = u32::from(TX_WIDTH_LOG2[tx].min(5) + TX_HEIGHT_LOG2[tx].min(5)) - 4;
            let ctx = usize::from(class != TX_CLASS_2D);
            let eob = t.eob;
            let eob_pt = if eob <= 2 {
                eob
            } else {
                (eob - 1).ilog2() as usize + 2
            };
            let s = eob_pt - 1;
            let c = &mut self.cdf;
            match multisize {
                0 => self.enc.symbol(&mut c.eob_pt_16[ptype][ctx], s),
                1 => self.enc.symbol(&mut c.eob_pt_32[ptype][ctx], s),
                2 => self.enc.symbol(&mut c.eob_pt_64[ptype][ctx], s),
                3 => self.enc.symbol(&mut c.eob_pt_128[ptype][ctx], s),
                4 => self.enc.symbol(&mut c.eob_pt_256[ptype][ctx], s),
                5 => self.enc.symbol(&mut c.eob_pt_512[ptype], s),
                _ => self.enc.symbol(&mut c.eob_pt_1024[ptype], s),
            }
            if eob_pt >= 3 {
                let extra = eob - ((1 << (eob_pt - 2)) + 1);
                self.enc.symbol(
                    &mut c.eob_extra[tx_ctx][ptype][eob_pt - 3],
                    extra >> (eob_pt - 3) & 1,
                );
                for i in 1..eob_pt - 2 {
                    self.enc.bool(extra >> (eob_pt - 3 - i) & 1 == 1);
                }
            }
            let bwl = u32::from(TX_WIDTH_LOG2[usize::from(ADJUSTED_TX_SIZE[tx])]);
            let txh = 1usize << TX_HEIGHT_LOG2[usize::from(ADJUSTED_TX_SIZE[tx])];
            let txw = 1usize << bwl;
            let stride = txw + 4;
            let mut coded = vec![0u8; stride * (txh + 4)];
            let abs = |pos: usize| t.levels[pos].unsigned_abs();
            let eob_ctx = {
                let area = txh * txw;
                let c = eob - 1;
                if c == 0 {
                    0
                } else if c <= area / 8 {
                    1
                } else if c <= area / 4 {
                    2
                } else {
                    3
                }
            };
            for (i, &pos) in scan.iter().enumerate().rev() {
                let p = usize::from(pos);
                let (row, col) = (p >> bwl, p & (txw - 1));
                let level = abs(p).min(15);
                let at = |r: usize, c: usize| u32::from(coded[(row + r) * stride + col + c]);
                let (close, far, first) = match class {
                    TX_CLASS_2D => (
                        [(0, 1), (1, 0), (1, 1)],
                        [(0, 2), (2, 0)],
                        row < 2 && col < 2,
                    ),
                    TX_CLASS_HORIZ => ([(0, 1), (1, 0), (0, 2)], [(0, 3), (0, 4)], col == 0),
                    _ => ([(0, 1), (1, 0), (2, 0)], [(3, 0), (4, 0)], row == 0),
                };
                if i == eob - 1 {
                    self.enc.symbol(
                        &mut c.coeff_base_eob[tx_ctx][ptype][eob_ctx],
                        level.min(3) as usize - 1,
                    );
                } else {
                    let mag: u32 = close
                        .iter()
                        .chain(&far)
                        .map(|&(r, c)| at(r, c).min(3))
                        .sum();
                    let ctx = ((mag + 1) >> 1).min(4) as usize;
                    let ctx = match class {
                        TX_CLASS_2D if p == 0 => 0,
                        TX_CLASS_2D => {
                            ctx + usize::from(COEFF_BASE_CTX_OFFSET[tx][row.min(4)][col.min(4)])
                        }
                        TX_CLASS_HORIZ => ctx + usize::from(COEFF_BASE_POS_CTX_OFFSET[col.min(2)]),
                        _ => ctx + usize::from(COEFF_BASE_POS_CTX_OFFSET[row.min(2)]),
                    };
                    self.enc
                        .symbol4(&mut c.coeff_base[tx_ctx][ptype][ctx], level.min(3) as usize);
                }
                if level > 2 {
                    let mag: u32 = close.iter().map(|&(r, c)| at(r, c)).sum();
                    let mag = ((mag + 1) >> 1).min(6) as usize;
                    let ctx = match (p, first) {
                        (0, _) => mag,
                        (_, true) => mag + 7,
                        _ => mag + 14,
                    };
                    let cdf = &mut c.coeff_br[tx_ctx.min(3)][ptype][ctx];
                    let mut rest = level - 3;
                    for _ in 0..4 {
                        let br = rest.min(3);
                        self.enc.symbol4(cdf, br as usize);
                        rest -= br;
                        if br < 3 {
                            break;
                        }
                    }
                }
                coded[row * stride + col] = level as u8;
            }
            let dc_ctx = self.dc_sign_ctx(plane, tx, x4, y4);
            for &pos in scan {
                let p = usize::from(pos);
                let v = t.levels[p];
                if v == 0 {
                    continue;
                }
                let q = v.unsigned_abs();
                if p == 0 {
                    self.enc
                        .symbol(&mut self.cdf.dc_sign[ptype][dc_ctx], usize::from(v < 0));
                    dc_category = if v < 0 { 1 } else { 2 };
                } else {
                    self.enc.bool(v < 0);
                }
                if q > 14 {
                    let x = q - 14;
                    let length = 32 - x.leading_zeros();
                    for _ in 1..length {
                        self.enc.bool(false);
                    }
                    self.enc.bool(true);
                    self.enc.literal(length - 1, x);
                }
                cul_level += q;
            }
            cul_level = cul_level.min(63);
        }
        let (sx, sy) = self.f.sub(plane);
        let ax = x4 - (self.col_start >> sx);
        let ly = y4 - (self.row_start >> sy);
        self.above_level[plane][ax..ax + w4].fill(cul_level as u8);
        self.above_dc[plane][ax..ax + w4].fill(dc_category);
        self.left_level[plane][ly..ly + h4].fill(cul_level as u8);
        self.left_dc[plane][ly..ly + h4].fill(dc_category);
    }

    fn write_tx_type(&mut self, tx: usize, tx_type: u8) {
        let set = self.tx_set(tx);
        if set == 0 || self.f.base_q_idx == 0 {
            return;
        }
        let sqr = usize::from(TX_SIZE_SQR[tx]);
        if self.b.is_inter {
            match set {
                1 => {
                    let s = TX_TYPE_INTER_INV_SET1
                        .iter()
                        .position(|&t| t == tx_type)
                        .expect("transform type in inter set 1");
                    self.enc.symbol(&mut self.cdf.inter_tx_type_set1[sqr], s);
                }
                2 => {
                    let s = TX_TYPE_INTER_INV_SET2
                        .iter()
                        .position(|&t| t == tx_type)
                        .expect("transform type in inter set 2");
                    self.enc.symbol(&mut self.cdf.inter_tx_type_set2, s);
                }
                _ => {
                    let s = TX_TYPE_INTER_INV_SET3
                        .iter()
                        .position(|&t| t == tx_type)
                        .expect("transform type in inter set 3");
                    self.enc.symbol(&mut self.cdf.inter_tx_type_set3[sqr], s);
                }
            }
            return;
        }
        let dir = match self.b.filter_intra_mode {
            Some(m) => FILTER_INTRA_MODE_TO_INTRA_DIR[usize::from(m)],
            None => self.b.y_mode,
        };
        let dir = usize::from(dir);
        if set == 1 {
            let s = TX_TYPE_INTRA_INV_SET1.iter().position(|&t| t == tx_type);
            let s = s.expect("transform type in set 1");
            self.enc
                .symbol(&mut self.cdf.intra_tx_type_set1[sqr][dir], s);
        } else {
            let s = TX_TYPE_INTRA_INV_SET2.iter().position(|&t| t == tx_type);
            let s = s.expect("transform type in set 2");
            self.enc
                .symbol(&mut self.cdf.intra_tx_type_set2[sqr][dir], s);
        }
    }
}
