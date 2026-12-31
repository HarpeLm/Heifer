//! Slice segment data: coding tree units, coding units, transform trees and residuals
//! (H.265 §7.3.8), decoded with CABAC (context selection in §9.3.4.2).
//!
//! This module only *parses*: decoded blocks are handed to a [`Sink`], which will perform the
//! reconstruction (prediction, inverse transform, filters). Parsing still needs a few derived
//! values that depend on previously decoded blocks: intra prediction modes (for the most
//! probable mode list and the coefficient scan order), coding tree depths (for contexts),
//! and luma QPs (prediction of the QP from neighbours).

use std::hint::select_unpredictable;
use std::ops::Range;

use crate::bitreader::BitReader;
use crate::cabac::ArithmeticDecoder;
use crate::contexts::{Contexts, ctx};
use crate::inter::{self, Motion, MotionSource, PartMode, PuGeom, SliceRefs};
use crate::params::{Pps, Sps};
use crate::scan::{CtbLayout, ScanType, is_before, scan_index, scan_order, sub_places};
use crate::slice::{SliceHeader, SliceType};
use crate::{Cancel, Error};

mod palette;

/// Normative 4×4 `ctxIdxMap` lookup (H.265 Table 9-39) indexed by `(y << 2) | x`.
const TABLE_9_39: [u8; 16] = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8];

/// Raster position `(y << 2) | x` of each 4×4 scan position for Diagonal (0), Horizontal (1),
/// and Vertical (2) scan orders (§6.5.3–§6.5.5).
const fn sub_raster_4(scan: usize) -> [u8; 16] {
    match scan {
        0 => {
            let mut out = [0u8; 16];
            let mut i = 0;
            let (mut x, mut y): (i16, i16) = (0, 0);
            while i < 16 {
                while y >= 0 {
                    if x < 4 && y < 4 {
                        out[i] = ((y as u8) << 2) | (x as u8);
                        i += 1;
                    }
                    y -= 1;
                    x += 1;
                }
                y = x;
                x = 0;
            }
            out
        }
        1 => [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        _ => [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15],
    }
}

/// 4×4 `sig_coeff_flag` context offsets (Table 9-39) reindexed directly by `[scan][scan_pos]`.
const SIG_4X4_SCAN: [[u8; 16]; 3] = {
    let mut out = [[0u8; 16]; 3];
    let mut s = 0;
    while s < 3 {
        let sr = sub_raster_4(s);
        let mut n = 0;
        while n < 16 {
            out[s][n] = TABLE_9_39[(sr[n] & 15) as usize];
            n += 1;
        }
        s += 1;
    }
    out
};

/// Evaluates the local `sigCtx` class (`0..=2`) from H.265 §9.3.4.2.5 eq. (9-24)–(9-27) for all
/// 16 scan positions of a 4×4 sub-block and packs 2 bits per scan position into a `u32` register.
const fn pack_sig_classes(scan: usize, prev_csbf: u8) -> u32 {
    let sr = sub_raster_4(scan);
    let mut bits = 0u32;
    let mut n = 0;
    while n < 16 {
        let r = sr[n];
        let xp = r & 3;
        let yp = r >> 2;
        let class: u32 = match prev_csbf {
            0 => {
                if xp + yp == 0 {
                    2
                } else if xp + yp < 3 {
                    1
                } else {
                    0
                }
            }
            1 => {
                if yp == 0 {
                    2
                } else if yp == 1 {
                    1
                } else {
                    0
                }
            }
            2 => {
                if xp == 0 {
                    2
                } else if xp == 1 {
                    1
                } else {
                    0
                }
            }
            _ => 2,
        };
        bits |= class << (n * 2);
        n += 1;
    }
    bits
}

/// Precomputed 2-bit-per-position `sigCtx` class masks indexed by `[scan][prev_csbf]`.
const SIG_CLASS_PACKED: [[u32; 4]; 3] = [
    [
        pack_sig_classes(0, 0),
        pack_sig_classes(0, 1),
        pack_sig_classes(0, 2),
        pack_sig_classes(0, 3),
    ],
    [
        pack_sig_classes(1, 0),
        pack_sig_classes(1, 1),
        pack_sig_classes(1, 2),
        pack_sig_classes(1, 3),
    ],
    [
        pack_sig_classes(2, 0),
        pack_sig_classes(2, 1),
        pack_sig_classes(2, 2),
        pack_sig_classes(2, 3),
    ],
];

/// Base `ctxInc` offset for `sig_coeff_flag` in sub-blocks of 8×8 or larger TBs (§9.3.4.2.5).
#[inline]
fn sig_subblock_base(log2_size: u8, luma: bool, xs: usize, ys: usize, scan: ScanType) -> usize {
    if luma {
        let band = match (log2_size, scan) {
            (3, ScanType::Diagonal) => 9,
            (3, _) => 15,
            _ => 21,
        };
        band + if xs != 0 || ys != 0 { 3 } else { 0 }
    } else if log2_size == 3 {
        36
    } else {
        39
    }
}

/// SAO parameters of one CTB (§7.3.8.3), per colour component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SaoParams {
    /// `SaoTypeIdx`: 0 = off, 1 = band offset, 2 = edge offset.
    pub type_idx: [u8; 3],
    /// Signed and scaled SAO offsets (`SaoOffsetVal[1..=4]`, §7.4.9.3).
    pub offsets: [[i16; 4]; 3],
    /// `sao_band_position` (band offset).
    pub band_position: [u8; 3],
    /// `SaoEoClass` (edge offset): 0 = horizontal, 1 = vertical, 2 = 135°, 3 = 45°.
    pub eo_class: [u8; 3],
}

/// A transform block of one colour component, in decoding order. Emitted for every block,
/// including those without coded residual, because intra prediction is done per block.
#[derive(Debug)]
pub struct TransformBlock<'a> {
    /// Colour component: 0 = Y, 1 = Cb, 2 = Cr.
    pub c_idx: u8,
    /// Top-left position, in samples of this component.
    pub x: u32,
    /// Top-left position, in samples of this component.
    pub y: u32,
    /// Block size (log2), in samples of this component.
    pub log2_size: u8,
    /// Intra prediction mode (0 = planar, 1 = DC, 2..=34 = angular).
    pub intra_mode: u8,
    /// `TransCoeffLevel`, row-major (`[y * size + x]`), or `None` when the block has no residual.
    pub coeffs: Option<&'a [i32]>,
    /// `coeffs` are already scaled, by what [`Sink::scaling`] gave.
    pub scaled: bool,
    /// Number of columns and rows, from the top-left corner, that contain all the non-zero
    /// coefficients of `coeffs` (both at least 1 when `coeffs` is present).
    pub coeff_bounds: (u8, u8),
    /// `transform_skip_flag`.
    pub transform_skip: bool,
    /// `cu_transquant_bypass_flag` of the coding unit.
    pub transquant_bypass: bool,
    /// Explicit RDPCM of an inter block without transform (range extension): `Some(true)`
    /// accumulates the residual vertically, `Some(false)` horizontally.
    pub explicit_rdpcm: Option<bool>,
    /// The coding unit is inter predicted: the prediction is already in the picture, and the
    /// residual uses neither the DST nor implicit RDPCM.
    pub inter: bool,
    /// Luma QP of the coding unit (`QpY`).
    pub qp_y: i32,
    /// `CuQpOffsetCb` / `CuQpOffsetCr` (range extension), for chroma blocks.
    pub cu_qp_offset: i8,
    /// `ResScaleVal` for cross-component prediction (chroma, 4:4:4 only), 0 when unused.
    pub res_scale_val: i8,
}

/// How the levels of a block become coefficients (§8.6.4.1).
#[derive(Debug, Clone, Copy)]
pub struct Scaling<'a> {
    /// `ScalingFactor` of each coefficient, row-major. Empty if they are all 16, as they are anyway
    /// for a block of more than 4×4 with `transform_skip_flag`.
    pub factors: &'a [u8],
    /// `levelScale[qP % 6] << (qP / 6)`.
    pub scale: i64,
    /// `bdShift`, at least 1.
    pub shift: u32,
}

impl Scaling<'_> {
    /// Leaves the levels as they are.
    const NONE: Self = Scaling {
        factors: &[],
        scale: 1,
        shift: 4,
    };
}

/// A coding unit, emitted once fully parsed (after its transform blocks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodingUnit {
    /// Top-left luma position.
    pub x: u32,
    /// Top-left luma position.
    pub y: u32,
    /// `log2CbSize`.
    pub log2_size: u8,
    /// `PartMode` is `PART_NxN` (four prediction blocks).
    pub part_nxn: bool,
    /// `cu_transquant_bypass_flag`.
    pub transquant_bypass: bool,
    /// `pcm_flag`.
    pub pcm: bool,
    /// `CuPredMode` is `MODE_INTRA`.
    pub intra: bool,
    /// Final `QpY` of the coding unit.
    pub qp_y: i32,
}

/// An inter prediction block, emitted once its motion is known (before the residual of its
/// coding unit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredictionUnit {
    /// Top-left luma position.
    pub x: u32,
    /// Top-left luma position.
    pub y: u32,
    /// Width in luma samples.
    pub w: u32,
    /// Height in luma samples.
    pub h: u32,
    /// Motion vectors and reference indices.
    pub motion: Motion,
}

/// Receives the parsed content of a slice, in decoding order.
pub trait Sink {
    /// SAO parameters of a CTB.
    fn sao(&mut self, _ctb_x: u32, _ctb_y: u32, _params: &SaoParams) {}
    /// The next CTB is the first one of a row of its tile.
    fn start_row(&mut self, _ctb_y: u32) {}
    /// A row of CTBs is complete, in a picture of one tile.
    fn row_of_ctbs(&mut self, _ctb_y: u32) {}
    /// A transform block (prediction + optional residual).
    fn transform_block(&mut self, _tb: &TransformBlock<'_>) {}
    /// How to scale the levels of `tb`, not read yet, as they are read; `None` to receive them
    /// as they are.
    fn scaling(&self, _tb: &TransformBlock<'_>) -> Option<Scaling<'_>> {
        None
    }
    /// PCM samples of a coding unit (raw, at PCM bit depth), luma then Cb then Cr.
    fn pcm(&mut self, _cu_x: u32, _cu_y: u32, _log2_size: u8, _samples: [&[u16]; 3]) {}
    /// A coding unit is complete.
    fn coding_unit(&mut self, _cu: &CodingUnit) {}
    /// An inter prediction block.
    fn prediction_unit(&mut self, _pu: &PredictionUnit) {}
    /// Whether the residual of the transform blocks that follow is in another colour space
    /// (`tu_residual_act_flag`). Only called with pictures that may change it.
    fn colour_transform(&mut self, _on: bool) {}
    /// The samples of one component of a coding unit in palette mode, at the place of `tb`, which
    /// also tells how they are quantized. Its `log2_size` is that of the coding unit.
    fn palette(&mut self, _tb: &TransformBlock<'_>, _samples: &PaletteSamples<'_>) {}
}

/// The samples of a component of a coding unit in palette mode, row by row.
#[derive(Debug, Clone, Copy)]
pub struct PaletteSamples<'a> {
    /// Samples per row.
    pub width: usize,
    /// The samples, or their `palette_escape_val`.
    pub values: &'a [u32],
    /// Whether each value is a `palette_escape_val`.
    pub coded: &'a [bool],
}

/// Packed CABAC context table for [`Parser`]: each context is kept as `(state << 1) | mps`
/// so hot decoding paths avoid packing and unpacking [`crate::cabac::ContextModel`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct PackedContexts {
    models: [u8; ctx::COUNT],
    stat_coeff: [u8; 4],
}

impl PackedContexts {
    fn new_with_type(slice_qp_y: i32, init_type: u8) -> Self {
        let c = Contexts::new_with_type(slice_qp_y, init_type);
        let mut models = [0u8; ctx::COUNT];
        for (dst, src) in models.iter_mut().zip(c.models.iter()) {
            *dst = src.pack();
        }
        Self {
            models,
            stat_coeff: c.stat_coeff,
        }
    }
}

/// Per-picture parsing state, shared by all slice segments of a picture.
#[derive(Debug)]
pub struct Picture<'a> {
    /// Active SPS.
    pub sps: &'a Sps,
    /// Active PPS.
    pub pps: &'a Pps,
    /// CTB scan conversions and tiles.
    pub layout: CtbLayout,
    /// Whether the picture is a single tile: neighbours never cross a tile boundary.
    single_tile: bool,
    /// SAO parameters per CTB (raster order).
    pub sao: Vec<SaoParams>,
    /// Number of CTBs decoded so far.
    pub decoded_ctbs: u32,
    // Grids at 4×4 luma granularity.
    w4: usize,
    ct_depth: Vec<u8>,
    intra_mode: Vec<u8>,
    /// Empty if the SPS has no PCM.
    pcm: Vec<bool>,
    qp_y: Vec<i8>,
    /// `cu_skip_flag` of each 4×4 block, empty as `motion` before a slice with references.
    skip: Vec<bool>,
    /// Motion of each 4×4 block ([`Motion::NONE`] for intra blocks).
    pub motion: Vec<Motion>,
    /// Blocks before those of `motion`, that are not needed any more.
    first_moved: usize,
    wpp_saved: Option<PackedContexts>,
    ds_saved: Option<PackedContexts>,
    /// The palette predictors that go with `wpp_saved` and `ds_saved`.
    palettes_saved: [Vec<palette::Colour>; 2],
    slice_addr_rs: u32,
    /// Whether the CTBs around the current one are available: above left, above, above right, left.
    around: [bool; 4],
    /// `QpY` of the last coding unit, carried to dependent slice segments.
    last_qp_y: i32,
    /// Checked at each row of CTBs.
    pub(crate) cancel: Cancel,
    /// Whether the grids are those of this picture: see [`from_unset`](Self::from_unset).
    is_set: bool,
}

/// Reusable backing storage for [`Picture`], avoiding allocations across repeated picture decodes.
#[derive(Debug, Default)]
pub struct PictureBuffers {
    sao: Vec<SaoParams>,
    ct_depth: Vec<u8>,
    intra_mode: Vec<u8>,
    pcm: Vec<bool>,
    qp_y: Vec<i8>,
    skip: Vec<bool>,
    motion: Vec<Motion>,
}

/// What the parser reads of the row of CTBs above, when rows are decoded side by side: the last row
/// of 4×4 blocks, and the SAO parameters of the CTBs.
#[derive(Debug)]
pub(crate) struct AboveBlocks {
    depth: Vec<u8>,
    /// Empty in I slices, as `motion`.
    skip: Vec<bool>,
    motion: Vec<Motion>,
    sao: Vec<SaoParams>,
}

impl AboveBlocks {
    /// For rows of `w4` blocks and `ctbs` CTBs.
    pub(crate) fn new(w4: usize, ctbs: usize, inter: bool) -> Self {
        let moving = if inter { w4 } else { 0 };
        Self {
            depth: vec![0; w4],
            skip: vec![false; moving],
            motion: vec![Motion::NONE; moving],
            sao: vec![SaoParams::default(); ctbs],
        }
    }
}

impl<'a> Picture<'a> {
    /// Creates the state for a new picture.
    pub fn new(sps: &'a Sps, pps: &'a Pps) -> Self {
        Self::from_buffers(sps, pps, PictureBuffers::default())
    }

    /// Creates the state for a new picture, reusing heap allocations from `buf`.
    pub fn from_buffers(sps: &'a Sps, pps: &'a Pps, buf: PictureBuffers) -> Self {
        let mut picture = Self::from_unset(sps, pps, buf);
        picture.set_grids();
        picture
    }

    /// Like [`from_buffers`](Self::from_buffers), leaving its grids to the first slice segment
    /// decoded in order: a wavefront has its own.
    pub(crate) fn from_unset(sps: &'a Sps, pps: &'a Pps, buf: PictureBuffers) -> Self {
        let layout = CtbLayout::new(sps, pps);
        let single_tile = layout.col_bd.len() == 2 && layout.row_bd.len() == 2;
        let w4 = sps.pic_width_in_luma_samples.div_ceil(4) as usize;
        Self {
            sao: buf.sao,
            layout,
            single_tile,
            sps,
            pps,
            decoded_ctbs: 0,
            w4,
            ct_depth: buf.ct_depth,
            intra_mode: buf.intra_mode,
            pcm: buf.pcm,
            qp_y: buf.qp_y,
            skip: buf.skip,
            motion: buf.motion,
            first_moved: 0,
            wpp_saved: None,
            ds_saved: None,
            palettes_saved: Default::default(),
            slice_addr_rs: 0,
            around: [false; 4],
            last_qp_y: 0,
            cancel: Cancel::default(),
            is_set: false,
        }
    }

    fn set_grids(&mut self) {
        let n = self.w4 * self.sps.pic_height_in_luma_samples.div_ceil(4) as usize;
        let ctbs = (self.layout.width * self.layout.height) as usize;
        reset_grid(&mut self.sao, ctbs);
        reset_grid(&mut self.ct_depth, n);
        self.intra_mode.clear();
        self.intra_mode.resize(n, 1);
        reset_grid(&mut self.pcm, if self.sps.pcm.is_some() { n } else { 0 });
        reset_grid(&mut self.qp_y, n);
        self.skip.clear();
        self.motion.clear();
        self.first_moved = 0;
        self.is_set = true;
    }

    /// Forgets the motion that the row of CTBs from line `y0` on does not read: all but that of the
    /// line above. For a picture of one tile.
    fn forget_motion(&mut self, y0: u32) {
        let first = (y0 as usize >> 2).saturating_sub(1) * self.w4;
        let gone = (first - self.first_moved).min(self.motion.len());
        self.motion.drain(..gone);
        self.first_moved = first;
    }

    /// Releases the internal grid allocations for reuse by [`from_buffers`](Self::from_buffers).
    pub fn into_buffers(self) -> PictureBuffers {
        PictureBuffers {
            sao: self.sao,
            ct_depth: self.ct_depth,
            intra_mode: self.intra_mode,
            pcm: self.pcm,
            qp_y: self.qp_y,
            skip: self.skip,
            motion: self.motion,
        }
    }

    /// Copies the state that the row of CTBs below reads from CTB `cx`: the depth and the motion of
    /// its last coding units, and its SAO parameters.
    pub(crate) fn export_above(&self, cx: u32, above: &mut AboveBlocks) {
        let columns = self.above_columns(cx);
        let row = (2 * self.sps.ctb_size() as usize / 4 - 1) * self.w4;
        let row = row.min(self.ct_depth.len() - self.w4);
        above.depth[columns.clone()].copy_from_slice(&self.ct_depth[row..][columns.clone()]);
        if !self.motion.is_empty() {
            above.skip[columns.clone()].copy_from_slice(&self.skip[row..][columns.clone()]);
            above.motion[columns.clone()].copy_from_slice(&self.motion[row..][columns]);
        }
        above.sao[cx as usize] = self.sao[(self.layout.width + cx) as usize];
    }

    /// Puts what [`export_above`](Self::export_above) gave for CTB `cx` in the first row of CTBs.
    pub(crate) fn import_above(&mut self, cx: u32, above: &AboveBlocks) {
        let columns = self.above_columns(cx);
        let row = (self.sps.ctb_size() as usize / 4 - 1) * self.w4;
        self.ct_depth[row..][columns.clone()].copy_from_slice(&above.depth[columns.clone()]);
        if !self.motion.is_empty() {
            self.skip[row..][columns.clone()].copy_from_slice(&above.skip[columns.clone()]);
            self.motion[row..][columns.clone()].copy_from_slice(&above.motion[columns]);
        }
        self.sao[cx as usize] = above.sao[cx as usize];
    }

    fn above_columns(&self, cx: u32) -> Range<usize> {
        let size = self.sps.ctb_size() as usize / 4;
        let start = cx as usize * size;
        start..(start + size).min(self.w4)
    }

    /// Sets the address of the current slice.
    pub(crate) fn set_slice_address(&mut self, address: u32) {
        self.slice_addr_rs = address;
    }

    /// Whether all CTBs of the picture have been decoded.
    pub fn is_complete(&self) -> bool {
        self.decoded_ctbs == self.layout.width * self.layout.height
    }

    #[inline(always)]
    fn idx(&self, x: u32, y: u32) -> usize {
        (y as usize >> 2) * self.w4 + (x as usize >> 2)
    }

    #[inline]
    fn ctb_rs(&self, x: u32, y: u32) -> u32 {
        let l = self.sps.log2_ctb_size;
        (y >> l) * self.layout.width + (x >> l)
    }

    /// Availability of a neighbouring luma position (§6.4.1): inside the picture, already
    /// decoded, in the same slice and the same tile.
    #[inline]
    fn available(&self, x: u32, y: u32, xn: i64, yn: i64) -> bool {
        if xn < 0
            || yn < 0
            || xn >= i64::from(self.sps.pic_width_in_luma_samples)
            || yn >= i64::from(self.sps.pic_height_in_luma_samples)
        {
            return false;
        }
        let (xn, yn) = (xn as u32, yn as u32);
        let (ctb, ctb_n) = (self.ctb_rs(x, y), self.ctb_rs(xn, yn));
        if ctb == ctb_n {
            return is_before((xn >> 2, yn >> 2), (x >> 2, y >> 2), self.sps.log2_ctb_size);
        }
        // Slices are made of whole CTBs, decoded one after the other.
        let [ts, ts_n, start] =
            [ctb, ctb_n, self.slice_addr_rs].map(|rs| self.layout.rs_to_ts[rs as usize]);
        (start..ts).contains(&ts_n)
            && (self.single_tile || self.layout.tile_of_rs(ctb_n) == self.layout.tile_of_rs(ctb))
    }

    /// Keeps what [`available_near`](Self::available_near) needs for the blocks of a CTB.
    fn start_ctb(&mut self, x: u32, y: u32) {
        let size = i64::from(self.sps.ctb_size());
        self.around = [(-1, -1), (0, -1), (1, -1), (-1, 0)].map(|(dx, dy)| {
            self.available(x, y, i64::from(x) + dx * size, i64::from(y) + dy * size)
        });
    }

    /// [`available`](Self::available) for a position that touches the block at (`x`, `y`).
    #[inline(always)]
    fn available_near(&self, x: u32, y: u32, xn: i64, yn: i64) -> bool {
        let l = self.sps.log2_ctb_size;
        let (dx, dy) = ((xn >> l) - i64::from(x >> l), (yn >> l) - i64::from(y >> l));
        let known = if dx | dy == 0 {
            is_before((xn as u32 >> 2, yn as u32 >> 2), (x >> 2, y >> 2), l)
        } else {
            match (dx, dy) {
                (-1..=1, -1) => self.around[(dx + 1) as usize],
                (-1, 0) => self.around[3],
                _ => false,
            }
        };
        let available = known
            && xn < i64::from(self.sps.pic_width_in_luma_samples)
            && yn < i64::from(self.sps.pic_height_in_luma_samples);
        debug_assert_eq!(available, self.available(x, y, xn, yn));
        available
    }

    /// The unit on the left of (`x`, `y`), the start of a block, if it is available. Slices and tiles
    /// are made of whole CTBs: it always is in the same CTB.
    #[inline(always)]
    fn left_unit(&self, x: u32, y: u32) -> Option<usize> {
        (x & (self.sps.ctb_size() - 1) != 0 || self.around[3]).then(|| self.idx(x, y) - 1)
    }

    /// Like [`left_unit`](Self::left_unit), above.
    #[inline(always)]
    fn above_unit(&self, x: u32, y: u32) -> Option<usize> {
        (y & (self.sps.ctb_size() - 1) != 0 || self.around[1]).then(|| self.idx(x, y) - self.w4)
    }

    #[inline]
    fn fill<T: Copy>(
        grid_sel: fn(&mut Self) -> &mut Vec<T>,
        pic: &mut Self,
        x: u32,
        y: u32,
        size: u32,
        v: T,
    ) {
        let (w4, x4, y4, n4) = (
            pic.w4,
            x as usize >> 2,
            y as usize >> 2,
            (size as usize).div_ceil(4),
        );
        let columns = x4..(x4 + n4).min(w4);
        let rows = y4..rows_in(y4 + n4, w4, pic.qp_y.len());
        fill_units(grid_sel(pic), w4, columns, rows, v);
    }
}

/// The units of a grid of `len` down to the end of the row of CTBs of line `y`: grids of motion are
/// large, and clearing each row just before its blocks fill it keeps it in the cache.
#[inline]
pub(crate) fn units_down_to(y: u32, sps: &Sps, width: usize, len: usize) -> usize {
    let lines = (y | (sps.ctb_size() - 1)) + 1;
    ((lines >> 2) as usize * width).min(len)
}

/// `end`, or the rows of a grid of `len` units if it has fewer: divides only then.
#[inline]
pub(crate) fn rows_in(end: usize, width: usize, len: usize) -> usize {
    if end * width <= len { end } else { len / width }
}

/// Writes `v` in some columns and rows of `grid`, which is `width` wide.
pub(crate) fn fill_units<T: Copy>(
    grid: &mut [T],
    width: usize,
    columns: Range<usize>,
    rows: Range<usize>,
    v: T,
) {
    each_unit(grid, width, columns, rows, |unit| *unit = v);
}

/// Calls `f` on the units of some columns and rows of `grid`, which is `width` wide. The blocks are
/// small: a loop by size is faster than a call to fill each row.
#[inline(always)]
pub(crate) fn each_unit<T>(
    grid: &mut [T],
    width: usize,
    columns: Range<usize>,
    rows: Range<usize>,
    f: impl Fn(&mut T) + Copy,
) {
    #[inline(always)]
    fn each<const N: usize, T>(grid: &mut [T], width: usize, rows: usize, f: impl Fn(&mut T)) {
        let mut at = 0;
        for _ in 0..rows {
            let row: &mut [T; N] = grid[at..].first_chunk_mut().expect("the columns of a row");
            row.iter_mut().for_each(&f);
            at += width;
        }
    }
    if columns.is_empty() || rows.is_empty() {
        return;
    }
    let grid = &mut grid[rows.start * width + columns.start..];
    let (n, rows) = (columns.len(), rows.len());
    match n {
        1 => each::<1, T>(grid, width, rows, f),
        2 => each::<2, T>(grid, width, rows, f),
        4 => each::<4, T>(grid, width, rows, f),
        8 => each::<8, T>(grid, width, rows, f),
        16 => each::<16, T>(grid, width, rows, f),
        _ => grid
            .chunks_mut(width)
            .take(rows)
            .for_each(|row| row[..n].iter_mut().for_each(f)),
    }
}

/// Makes `grid` hold `n` default values. New memory comes zeroed from the system, which gives it
/// only once written: a wavefront leaves most grids of a picture alone.
pub(crate) fn reset_grid<T: Clone + Default>(grid: &mut Vec<T>, n: usize) {
    if grid.capacity() < n {
        *grid = vec![T::default(); n];
    } else {
        grid.clear();
        grid.resize(n, T::default());
    }
}

/// Changes the mark that the blocks of a slice leave in `marks`: 0 stands for none. Marks repeat
/// every 255 slices, once those of older slices, which no block looks for, are erased.
pub(crate) fn next_mark(mark: &mut u8, marks: &mut [u8]) {
    if *mark == u8::MAX {
        marks.fill(0);
        *mark = 0;
    }
    *mark += 1;
}

/// Result of parsing a slice segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceStats {
    /// Number of CTUs in the slice segment.
    pub ctus: u32,
    /// Byte position (in the slice data) right after the final `end_of_slice_segment_flag`.
    pub end_position: usize,
}

/// Parses the data of one slice segment. `data` is the RBSP after the slice header.
///
/// `refs` describes the reference pictures of a P or B slice; it is ignored for I slices.
pub fn decode_slice_segment(
    pic: &mut Picture<'_>,
    header: &SliceHeader,
    slice_qp_y: i32,
    data: &[u8],
    refs: Option<&SliceRefs<'_>>,
    sink: &mut impl Sink,
) -> Result<SliceStats, Error> {
    let refs = match header.slice_type {
        SliceType::I => None,
        SliceType::P | SliceType::B => {
            let refs = refs.ok_or(Error::Invalid("inter slice without reference pictures"))?;
            if refs.lists[0].len() < usize::from(header.num_ref_idx_l0_active_minus1) + 1
                || (header.slice_type == SliceType::B
                    && refs.lists[1].len() < usize::from(header.num_ref_idx_l1_active_minus1) + 1)
            {
                return Err(Error::Invalid(
                    "reference list shorter than the active references",
                ));
            }
            Some(*refs)
        }
    };
    if !pic.is_set {
        pic.set_grids();
    }
    if refs.is_some() && pic.skip.is_empty() {
        pic.skip.resize(pic.qp_y.len(), false);
    }
    let mut p = Parser::new(pic, header, slice_qp_y, data, refs)?;
    if header.dependent_slice_segment_flag {
        // QP prediction continues across the segments of a slice (§8.6.1).
        p.first_qg_in_substream = false;
        p.last_qp_y = p.pic.last_qp_y;
    }
    let stats = p.run(header, sink);
    p.pic.last_qp_y = p.last_qp_y;
    stats
}

struct Parser<'p, 'a> {
    pic: &'p mut Picture<'a>,
    sps: &'a Sps,
    pps: &'a Pps,
    data: &'p [u8],
    /// Start of the current substream in `data`.
    pos: usize,
    engine: ArithmeticDecoder<'p>,
    ctx: PackedContexts,
    slice_qp_y: i32,
    /// `initType` of the slice's CABAC initialization (§9.3.1).
    init_type: u8,
    qp_bd_offset: i32,
    is_cu_qp_delta_coded: bool,
    cu_qp_delta_val: i32,
    is_cu_chroma_qp_offset_coded: bool,
    cu_qp_offset: (i8, i8),
    qp_y_pred: i32,
    last_qp_y: i32,
    first_qg_in_substream: bool,
    /// Top-left corner of the current quantization group.
    current_qg: Option<(u32, u32)>,
    cu_transquant_bypass: bool,
    coeffs: Vec<i32>,
    /// Block size, columns and rows of the coefficients written in `coeffs` by the last
    /// `residual_coding`: everything outside is zero.
    coeff_bounds: (usize, usize, usize),
    sao_luma: bool,
    sao_chroma: bool,
    cu_chroma_qp_offset_enabled: bool,
    /// Reference pictures of a P or B slice; `None` for I slices.
    refs: Option<SliceRefs<'p>>,
    /// `MaxNumMergeCand`.
    max_num_merge_cand: usize,
    /// `num_ref_idx_lX_active_minus1 + 1` of each list; 0 for `RefPicList1` of a P slice.
    num_ref_idx: [usize; 2],
    /// `mvd_l1_zero_flag`.
    mvd_l1_zero: bool,
    /// Explicit RDPCM direction of the last `residual_coding`, if used.
    explicit_rdpcm: Option<bool>,
    /// Luma lines from `pic` to the picture whose row of CTBs it is: only motion vector prediction
    /// needs places of the whole picture.
    y_offset: i32,
    /// `PredictorPaletteEntries`.
    palette_predictor: Vec<palette::Colour>,
    /// `use_integer_mv_flag`.
    integer_mv: bool,
    /// The picture may be its own reference (`pps_curr_pic_ref_enabled_flag`).
    own_reference: bool,
}

impl<'p, 'a> Parser<'p, 'a> {
    fn new(
        pic: &'p mut Picture<'a>,
        header: &SliceHeader,
        slice_qp_y: i32,
        data: &'p [u8],
        refs: Option<SliceRefs<'p>>,
    ) -> Result<Self, Error> {
        let (sps, pps) = (pic.sps, pic.pps);
        let init_type = Contexts::init_type(header.slice_type, header.cabac_init_flag);
        let mut parser = Self {
            sps,
            pps,
            pic,
            data,
            pos: 0,
            engine: ArithmeticDecoder::new(data)?,
            ctx: PackedContexts::new_with_type(slice_qp_y, init_type),
            slice_qp_y,
            init_type,
            qp_bd_offset: 6 * (i32::from(sps.bit_depth_luma) - 8),
            is_cu_qp_delta_coded: false,
            cu_qp_delta_val: 0,
            is_cu_chroma_qp_offset_coded: false,
            cu_qp_offset: (0, 0),
            qp_y_pred: slice_qp_y,
            last_qp_y: slice_qp_y,
            first_qg_in_substream: true,
            current_qg: None,
            cu_transquant_bypass: false,
            coeffs: vec![0; 32 * 32],
            coeff_bounds: (0, 0, 0),
            sao_luma: header.slice_sao_luma_flag,
            sao_chroma: header.slice_sao_chroma_flag,
            cu_chroma_qp_offset_enabled: header.cu_chroma_qp_offset_enabled_flag,
            refs,
            max_num_merge_cand: 5 - usize::from(header.five_minus_max_num_merge_cand),
            num_ref_idx: [
                usize::from(header.num_ref_idx_l0_active_minus1) + 1,
                if header.slice_type == SliceType::B {
                    usize::from(header.num_ref_idx_l1_active_minus1) + 1
                } else {
                    0
                },
            ],
            mvd_l1_zero: header.mvd_l1_zero_flag,
            explicit_rdpcm: None,
            y_offset: 0,
            palette_predictor: Vec::new(),
            integer_mv: header.use_integer_mv_flag,
            own_reference: pps.scc_extension.curr_pic_ref_enabled_flag,
        };
        parser.reset_palette_predictor();
        Ok(parser)
    }
}

/// Parses one row of CTBs of a slice coded as a wavefront, from its own substream: the second row
/// of `pic`, whose first row stands for the one above.
///
/// `refs` describes the reference pictures of a P or B slice, and `y_offset` is the number of luma
/// lines from `pic` to the whole picture.
///
/// `before` is called ahead of every CTB, to bring what the parser and the sink need of the row
/// above; for the first CTB it returns the contexts to start from, if not the initial ones.
/// `after` is called once a CTB is decoded, with the contexts at that point.
#[allow(clippy::too_many_arguments)] // As many as the parser needs, and the two calls.
pub(crate) fn decode_ctb_row<K: Sink>(
    pic: &mut Picture<'_>,
    header: &SliceHeader,
    slice_qp_y: i32,
    data: &[u8],
    refs: Option<&SliceRefs<'_>>,
    y_offset: i32,
    last_row: bool,
    sink: &mut K,
    mut before: impl FnMut(u32, &mut Picture<'_>, &mut K) -> Result<Option<PackedContexts>, Error>,
    mut after: impl FnMut(u32, &Picture<'_>, &K, &PackedContexts),
) -> Result<(), Error> {
    if refs.is_some() {
        pic.motion.resize(pic.qp_y.len(), Motion::NONE);
        pic.skip.resize(pic.qp_y.len(), false);
    }
    let mut p = Parser::new(pic, header, slice_qp_y, data, refs.copied())?;
    p.y_offset = y_offset;
    let (width, size) = (p.pic.layout.width, p.sps.ctb_size());
    for cx in 0..width {
        if let Some(ctx) = before(cx, p.pic, sink)? {
            p.ctx = ctx;
        }
        p.coding_tree_unit(cx * size, size, cx, 1, width + cx, sink)?;
        let end_of_slice_segment = p.engine.decode_terminate() == 1;
        if end_of_slice_segment != (last_row && cx + 1 == width) {
            return Err(Error::Invalid("the slice does not end with the picture"));
        }
        after(cx, p.pic, sink, &p.ctx);
    }
    if !last_row && p.engine.decode_terminate() != 1 {
        return Err(Error::Invalid("end_of_subset_one_bit must be 1"));
    }
    p.engine.check_overrun()?;
    if !last_row && p.engine.aligned_position_after_terminate() != data.len() {
        return Err(Error::Invalid("entry point outside its substream"));
    }
    Ok(())
}

/// Helpers to decode bins with a context index.
impl Parser<'_, '_> {
    #[inline(always)]
    fn bin(&mut self, i: usize) -> u8 {
        self.engine.decode_packed(&mut self.ctx.models[i])
    }

    #[inline(always)]
    fn flag_with(&mut self, engine: &mut ArithmeticDecoder<'_>, i: usize) -> bool {
        engine.decode_packed(&mut self.ctx.models[i]) == 1
    }

    #[inline(always)]
    fn flag(&mut self, i: usize) -> bool {
        self.bin(i) == 1
    }

    #[inline(always)]
    fn bypass(&mut self) -> u8 {
        self.engine.decode_bypass()
    }

    /// Truncated unary bypass value with maximum `c_max`.
    fn tr_bypass(&mut self, c_max: u32) -> u32 {
        let mut v = 0;
        while v < c_max && self.bypass() == 1 {
            v += 1;
        }
        v
    }

    /// k-th order Exp-Golomb bypass value (§9.3.3.3).
    fn eg_bypass(&mut self, mut k: u32) -> Result<u32, Error> {
        let mut abs = 0u32;
        while self.bypass() == 1 {
            abs = abs
                .checked_add(1 << k)
                .ok_or(Error::Invalid("Exp-Golomb bypass overflow"))?;
            k += 1;
            if k > 31 {
                return Err(Error::Invalid("Exp-Golomb bypass too long"));
            }
        }
        Ok(abs + self.engine.decode_bypass_bits(k))
    }
}

impl Parser<'_, '_> {
    fn run(&mut self, header: &SliceHeader, sink: &mut impl Sink) -> Result<SliceStats, Error> {
        let layout_w = self.pic.layout.width;
        let mut ts = self.pic.layout.rs_to_ts[header.slice_segment_address as usize];
        // Slice segments cover the picture in order, each starting after the last (§7.4.7.1).
        // Copies of one slice at the same address otherwise each decoded the whole picture.
        if ts != self.pic.decoded_ctbs {
            return Err(Error::Invalid("slice segments overlap or leave a gap"));
        }
        if !header.dependent_slice_segment_flag {
            self.pic.set_slice_address(header.slice_segment_address);
        }
        let wpp = self.pps.entropy_coding_sync_enabled_flag;
        let ctb_size = self.sps.ctb_size();
        let mut ctus = 0;
        let mut first_in_segment = true;

        loop {
            let rs = self.pic.layout.ts_to_rs[ts as usize];
            let (cx, cy) = (rs % layout_w, rs / layout_w);
            let (x0, y0) = (cx * ctb_size, cy * ctb_size);
            let first_in_tile = ts == 0
                || self.pic.layout.tile_id[ts as usize] != self.pic.layout.tile_id[ts as usize - 1];
            let row_start = cx == self.pic.layout.tile_column_start(cx);
            if row_start {
                self.pic.cancel.check()?;
                sink.start_row(cy);
                if self.pic.single_tile {
                    self.pic.forget_motion(y0);
                }
            }

            // Context initialization / synchronization (§9.3.1).
            if first_in_tile {
                if !first_in_segment {
                    self.ctx = PackedContexts::new_with_type(self.slice_qp_y, self.init_type);
                    self.reset_palette_predictor();
                }
                self.first_qg_in_substream = true;
            } else if wpp && row_start {
                let tr_available = self.pic.available(
                    x0,
                    y0,
                    i64::from(x0 + ctb_size),
                    i64::from(y0) - i64::from(ctb_size),
                );
                // The availability check needs this CTB marked as part of the current slice.
                self.ctx = match (tr_available, self.pic.wpp_saved) {
                    (true, Some(saved)) => {
                        self.palette_predictor
                            .clone_from(&self.pic.palettes_saved[0]);
                        saved
                    }
                    _ => {
                        self.reset_palette_predictor();
                        PackedContexts::new_with_type(self.slice_qp_y, self.init_type)
                    }
                };
                self.first_qg_in_substream = true;
            } else if first_in_segment && header.dependent_slice_segment_flag {
                if let Some(saved) = self.pic.ds_saved {
                    self.ctx = saved;
                    self.palette_predictor
                        .clone_from(&self.pic.palettes_saved[1]);
                }
            }
            first_in_segment = false;

            self.coding_tree_unit(x0, y0, cx, cy, rs, sink)?;
            ctus += 1;
            self.pic.decoded_ctbs += 1;
            if cx + 1 == layout_w && self.pic.single_tile {
                sink.row_of_ctbs(cy);
            }

            let end_of_slice_segment = self.engine.decode_terminate() == 1;
            if wpp && cx == self.pic.layout.tile_column_start(cx) + 1 {
                self.pic.wpp_saved = Some(self.ctx);
                self.pic.palettes_saved[0].clone_from(&self.palette_predictor);
            }
            ts += 1;
            if end_of_slice_segment {
                if self.pps.dependent_slice_segments_enabled_flag {
                    self.pic.ds_saved = Some(self.ctx);
                    self.pic.palettes_saved[1].clone_from(&self.palette_predictor);
                }
                self.engine.check_overrun()?;
                return Ok(SliceStats {
                    ctus,
                    end_position: self.pos + self.engine.aligned_position_after_terminate(),
                });
            }
            if ts as usize >= self.pic.layout.ts_to_rs.len() {
                return Err(Error::Invalid("slice extends past the end of the picture"));
            }
            let next_rs = self.pic.layout.ts_to_rs[ts as usize];
            let next_x = next_rs % layout_w;
            let new_tile =
                self.pic.layout.tile_id[ts as usize] != self.pic.layout.tile_id[ts as usize - 1];
            if (self.pps.tiles.is_some() && new_tile)
                || (wpp && (next_x == self.pic.layout.tile_column_start(next_x) || new_tile))
            {
                if self.engine.decode_terminate() != 1 {
                    return Err(Error::Invalid("end_of_subset_one_bit must be 1"));
                }
                self.pos += self.engine.aligned_position_after_terminate();
                let rest = self.data.get(self.pos..).ok_or(Error::UnexpectedEof)?;
                self.engine = ArithmeticDecoder::new(rest)?;
            }
        }
    }

    fn coding_tree_unit(
        &mut self,
        x0: u32,
        y0: u32,
        cx: u32,
        cy: u32,
        rs: u32,
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        self.pic.start_ctb(x0, y0);
        if self.sao_luma || self.sao_chroma {
            let params = self.sao(cx, cy, rs)?;
            self.pic.sao[rs as usize] = params;
            sink.sao(cx, cy, &params);
        }
        self.coding_quadtree(x0, y0, self.sps.log2_ctb_size, 0, sink)
    }

    /// `sao()` (§7.3.8.3).
    fn sao(&mut self, cx: u32, cy: u32, rs: u32) -> Result<SaoParams, Error> {
        let layout = &self.pic.layout;
        let tile = layout.tile_of_rs(rs);
        let slice_addr = self.pic.slice_addr_rs;
        let left_ok = cx > 0 && rs > slice_addr && layout.tile_of_rs(rs - 1) == tile;
        let up = rs.wrapping_sub(layout.width);
        let up_ok = cy > 0 && up >= slice_addr && layout.tile_of_rs(up) == tile;
        if left_ok && self.flag(ctx::SAO_MERGE_FLAG) {
            return Ok(self.pic.sao[rs as usize - 1]);
        }
        if up_ok && self.flag(ctx::SAO_MERGE_FLAG) {
            return Ok(self.pic.sao[up as usize]);
        }

        let mut p = SaoParams::default();
        let num_comps = if self.sps.chroma_array_type() != 0 {
            3
        } else {
            1
        };
        for c in 0..num_comps {
            let enabled = if c == 0 {
                self.sao_luma
            } else {
                self.sao_chroma
            };
            if !enabled {
                continue;
            }
            if c < 2 {
                p.type_idx[c] = if !self.flag(ctx::SAO_TYPE_IDX) {
                    0
                } else if self.bypass() == 0 {
                    1
                } else {
                    2
                };
            } else {
                p.type_idx[2] = p.type_idx[1];
            }
            if p.type_idx[c] == 0 {
                continue;
            }
            let bit_depth = if c == 0 {
                self.sps.bit_depth_luma
            } else {
                self.sps.bit_depth_chroma
            };
            let c_max = (1u32 << (u32::from(bit_depth.min(10)) - 5)) - 1;
            let mut abs = [0u32; 4];
            for a in &mut abs {
                *a = self.tr_bypass(c_max);
            }
            let log2_scale = if c == 0 {
                self.pps.range_extension.log2_sao_offset_scale_luma
            } else {
                self.pps.range_extension.log2_sao_offset_scale_chroma
            };
            if p.type_idx[c] == 1 {
                for (o, &a) in p.offsets[c].iter_mut().zip(&abs) {
                    let negative = a != 0 && self.bypass() == 1;
                    let v = (a as i16) << log2_scale;
                    *o = if negative { -v } else { v };
                }
                p.band_position[c] = self.engine.decode_bypass_bits(5) as u8;
            } else {
                for (i, (o, &a)) in p.offsets[c].iter_mut().zip(&abs).enumerate() {
                    let v = (a as i16) << log2_scale;
                    *o = if i < 2 { v } else { -v };
                }
                if c == 0 {
                    p.eo_class[0] = self.engine.decode_bypass_bits(2) as u8;
                } else if c == 1 {
                    p.eo_class[1] = self.engine.decode_bypass_bits(2) as u8;
                } else {
                    p.eo_class[2] = p.eo_class[1];
                }
            }
        }
        Ok(p)
    }

    /// `coding_quadtree()` (§7.3.8.4).
    fn coding_quadtree(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        let size = 1u32 << log2_size;
        let (pw, ph) = (
            self.sps.pic_width_in_luma_samples,
            self.sps.pic_height_in_luma_samples,
        );
        let min_cb = self.sps.log2_min_luma_coding_block_size;
        let split = if x0 + size <= pw && y0 + size <= ph && log2_size > min_cb {
            // ctxInc from the depth of the left and above coding units (§9.3.4.2.2).
            let units = [self.pic.left_unit(x0, y0), self.pic.above_unit(x0, y0)];
            let deeper = |unit: Option<usize>| unit.is_some_and(|i| self.pic.ct_depth[i] > depth);
            let inc = units.map(|unit| usize::from(deeper(unit)));
            let inc = inc[0] + inc[1];
            self.flag(ctx::SPLIT_CU_FLAG + inc)
        } else {
            log2_size > min_cb
        };

        if self.pps.diff_cu_qp_delta_depth.is_some() && log2_size >= self.log2_min_qg() {
            self.is_cu_qp_delta_coded = false;
            self.cu_qp_delta_val = 0;
        }
        if self.cu_chroma_qp_offset_enabled {
            let depth = self
                .pps
                .range_extension
                .diff_cu_chroma_qp_offset_depth
                .unwrap_or(0);
            if log2_size >= self.sps.log2_ctb_size - depth {
                self.is_cu_chroma_qp_offset_coded = false;
            }
        }

        if split {
            let half = size / 2;
            for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
                if x0 + dx < pw && y0 + dy < ph {
                    self.coding_quadtree(x0 + dx, y0 + dy, log2_size - 1, depth + 1, sink)?;
                }
            }
            Ok(())
        } else {
            self.coding_unit(x0, y0, log2_size, depth, sink)
        }
    }

    /// `Log2MinCuQpDeltaSize`: size of a quantization group.
    fn log2_min_qg(&self) -> u8 {
        self.sps.log2_ctb_size - self.pps.diff_cu_qp_delta_depth.unwrap_or(0)
    }

    /// QP prediction (§8.6.1), done once per quantization group, at its first coding unit.
    fn predict_qp(&mut self, x_cu: u32, y_cu: u32) {
        let mask = !((1u32 << self.log2_min_qg()) - 1);
        let (xq, yq) = (x_cu & mask, y_cu & mask);
        if self.current_qg == Some((xq, yq)) {
            return;
        }
        self.current_qg = Some((xq, yq));
        let prev = if self.first_qg_in_substream {
            self.slice_qp_y
        } else {
            self.last_qp_y
        };
        self.first_qg_in_substream = false;
        // Those of the same CTB, already decoded.
        let (at, inside) = (self.pic.idx(xq, yq), self.sps.ctb_size() - 1);
        let qp_a = if xq & inside != 0 {
            i32::from(self.pic.qp_y[at - 1])
        } else {
            prev
        };
        let qp_b = if yq & inside != 0 {
            i32::from(self.pic.qp_y[at - self.pic.w4])
        } else {
            prev
        };
        self.qp_y_pred = (qp_a + qp_b + 1) >> 1;
    }

    fn current_qp_y(&self) -> i32 {
        let b = self.qp_bd_offset;
        let (qp, values) = (self.qp_y_pred + self.cu_qp_delta_val + 52 + 2 * b, 52 + b);
        // Most are there: no division.
        let qp = if (values..2 * values).contains(&qp) {
            qp - values
        } else {
            qp % values
        };
        qp - b
    }

    /// `coding_unit()` (§7.3.8.5).
    fn coding_unit(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        let size = 1u32 << log2_size;
        Picture::fill(|p| &mut p.ct_depth, self.pic, x0, y0, size, depth);

        self.predict_qp(x0, y0);
        self.cu_transquant_bypass =
            self.pps.transquant_bypass_enabled_flag && self.flag(ctx::CU_TRANSQUANT_BYPASS_FLAG);

        let inter_slice = self.refs.is_some();
        let skip = inter_slice && {
            // ctxInc: cu_skip_flag of the left and above neighbours (§9.3.4.2.2).
            let units = [self.pic.left_unit(x0, y0), self.pic.above_unit(x0, y0)];
            let inc = units
                .into_iter()
                .flatten()
                .filter(|&i| self.pic.skip[i])
                .count();
            self.flag(ctx::CU_SKIP_FLAG + inc)
        };
        if skip {
            Picture::fill(|p| &mut p.skip, self.pic, x0, y0, size, true);
        }

        let intra = !skip && (!inter_slice || self.flag(ctx::PRED_MODE_FLAG));
        let mut part_nxn = false;
        let mut pcm = false;
        if skip {
            // A skipped CU is one merge-predicted block without residual.
            let g = self.geom(x0, y0, size, PartMode::Part2Nx2N, 0);
            self.prediction_unit(&g, true, sink)?;
        } else if intra
            && self.sps.scc_extension.palette.is_some()
            && log2_size <= self.sps.log2_max_luma_transform_block_size
            && self.flag(ctx::PALETTE_MODE_FLAG)
        {
            self.palette_coding(x0, y0, log2_size, sink)?;
        } else if intra {
            // part_mode: one bin, only at the minimum CB size (1 = 2Nx2N, 0 = NxN).
            part_nxn =
                log2_size == self.sps.log2_min_luma_coding_block_size && !self.flag(ctx::PART_MODE);

            if let Some(pcm_params) = self.sps.pcm
                && !part_nxn
                && (pcm_params.log2_min_size..=pcm_params.log2_max_size).contains(&log2_size)
            {
                pcm = self.engine.decode_terminate() == 1;
                if pcm {
                    Picture::fill(|p| &mut p.pcm, self.pic, x0, y0, size, true);
                    self.pcm_sample(x0, y0, log2_size, pcm_params, sink)?;
                }
            }

            if !pcm {
                let (luma_modes, chroma_modes) = self.intra_modes(x0, y0, log2_size, part_nxn)?;
                let ctx = TreeCtx {
                    x_cu: x0,
                    y_cu: y0,
                    log2_cb: log2_size,
                    part_nxn,
                    luma_modes,
                    chroma_modes,
                    max_depth: self.sps.max_transform_hierarchy_depth_intra + u8::from(part_nxn),
                    inter: false,
                    inter_split: false,
                };
                self.transform_tree(
                    &ctx, x0, y0, x0, y0, log2_size, 0, 0, [false; 2], [false; 2], sink,
                )?;
            }
        } else {
            let part_mode = self.inter_part_mode(log2_size);
            let mut merge_2nx2n = false;
            for (i, (x, y, w, h)) in part_mode.parts(x0, y0, size).enumerate() {
                let g = PuGeom {
                    x,
                    y,
                    w,
                    h,
                    part_idx: i as u8,
                    ..self.geom(x0, y0, size, part_mode, 0)
                };
                let merge = self.prediction_unit(&g, false, sink)?;
                merge_2nx2n = merge && part_mode == PartMode::Part2Nx2N;
            }
            let rqt_root_cbf = merge_2nx2n || self.flag(ctx::NO_RESIDUAL_DATA_FLAG);
            if rqt_root_cbf {
                let max_depth = self.sps.max_transform_hierarchy_depth_inter;
                let ctx = TreeCtx {
                    x_cu: x0,
                    y_cu: y0,
                    log2_cb: log2_size,
                    part_nxn: false,
                    luma_modes: [1; 4],
                    chroma_modes: [1; 4],
                    max_depth,
                    inter: true,
                    inter_split: max_depth == 0 && part_mode != PartMode::Part2Nx2N,
                };
                self.transform_tree(
                    &ctx, x0, y0, x0, y0, log2_size, 0, 0, [false; 2], [false; 2], sink,
                )?;
            }
        }

        let qp_y = self.current_qp_y();
        Picture::fill(|p| &mut p.qp_y, self.pic, x0, y0, size, qp_y as i8);
        self.last_qp_y = qp_y;
        sink.coding_unit(&CodingUnit {
            x: x0,
            y: y0,
            log2_size,
            part_nxn,
            transquant_bypass: self.cu_transquant_bypass,
            pcm,
            intra,
            qp_y,
        });
        Ok(())
    }

    fn geom(&self, x0: u32, y0: u32, size: u32, part_mode: PartMode, part_idx: u8) -> PuGeom {
        PuGeom {
            x_cb: x0,
            y_cb: y0,
            n_cb: size,
            x: x0,
            y: y0,
            w: size,
            h: size,
            part_idx,
            part_mode,
        }
    }

    /// `part_mode` of an inter coding unit (binarization of Table 9-43, contexts of
    /// Table 9-41).
    fn inter_part_mode(&mut self, log2_size: u8) -> PartMode {
        if self.flag(ctx::PART_MODE) {
            return PartMode::Part2Nx2N;
        }
        let horizontal = self.flag(ctx::PART_MODE + 1);
        let min = log2_size == self.sps.log2_min_luma_coding_block_size;
        if min {
            // At the minimum size: no AMP; NxN only above 8×8.
            if horizontal {
                PartMode::Part2NxN
            } else if log2_size == 3 || self.flag(ctx::PART_MODE + 2) {
                PartMode::PartNx2N
            } else {
                PartMode::PartNxN
            }
        } else if !self.sps.amp_enabled_flag {
            if horizontal {
                PartMode::Part2NxN
            } else {
                PartMode::PartNx2N
            }
        } else {
            let symmetric = self.flag(ctx::PART_MODE + 3);
            match (horizontal, symmetric) {
                (true, true) => PartMode::Part2NxN,
                (false, true) => PartMode::PartNx2N,
                (true, false) if self.bypass() == 0 => PartMode::Part2NxnU,
                (true, false) => PartMode::Part2NxnD,
                (false, false) if self.bypass() == 0 => PartMode::PartnLx2N,
                (false, false) => PartMode::PartnRx2N,
            }
        }
    }

    /// `prediction_unit()` (§7.3.8.6) and the derivation of its motion (§8.5.3.2), which is
    /// stored for the following blocks and emitted. Returns `merge_flag`.
    fn prediction_unit(
        &mut self,
        g: &PuGeom,
        skip: bool,
        sink: &mut impl Sink,
    ) -> Result<bool, Error> {
        let refs = self
            .refs
            .ok_or(Error::Invalid("inter block in an I slice"))?;
        // The place of the block in the whole picture.
        let placed = PuGeom {
            y_cb: g.y_cb.wrapping_add_signed(self.y_offset),
            y: g.y.wrapping_add_signed(self.y_offset),
            ..*g
        };
        let first_moved = self.pic.first_moved;
        let units = units_down_to(g.y, self.sps, self.pic.w4, self.pic.qp_y.len()) - first_moved;
        if self.pic.motion.len() < units {
            if !self.pic.single_tile {
                // Row after row, the memory would double each time.
                let left = self.pic.qp_y.len() - self.pic.motion.len();
                self.pic.motion.reserve_exact(left);
            }
            self.pic.motion.resize(units, Motion::NONE);
        }
        let merge = skip || self.flag(ctx::MERGE_FLAG);
        let motion = if merge {
            let mut merge_idx = 0;
            if self.max_num_merge_cand > 1 && self.flag(ctx::MERGE_IDX) {
                merge_idx = 1;
                while merge_idx < self.max_num_merge_cand - 1 && self.bypass() == 1 {
                    merge_idx += 1;
                }
            }
            inter::merge(
                &*self,
                &refs,
                &placed,
                merge_idx,
                self.max_num_merge_cand,
                self.pps.log2_parallel_merge_level,
                self.num_ref_idx,
            )
        } else {
            // inter_pred_idc (B slices only; P slices use RefPicList0): which lists are used.
            let mut uses = [true, false];
            if self.num_ref_idx[1] > 0 {
                let bi = g.w + g.h != 12 && {
                    let depth = self.pic.ct_depth[self.pic.idx(g.x_cb, g.y_cb)];
                    self.flag(ctx::INTER_PRED_IDC + usize::from(depth))
                };
                uses = if bi {
                    [true, true]
                } else if self.flag(ctx::INTER_PRED_IDC + 4) {
                    [false, true]
                } else {
                    [true, false]
                };
            }
            let mut motion = Motion::NONE;
            for list in 0..2 {
                if !uses[list] {
                    continue;
                }
                let ref_idx = self.ref_idx(list);
                let mvd = if list == 1 && self.mvd_l1_zero && uses[0] {
                    [0; 2]
                } else {
                    self.mvd_coding()?
                };
                let mvp_flag = self.flag(ctx::MVP_LX_FLAG);
                let mvp = inter::amvp(&*self, &refs, &placed, ref_idx, list)[usize::from(mvp_flag)];
                motion.ref_idx[list] = ref_idx;
                // In whole samples if need be (8-98 to 8-101).
                let bits = if self.whole_samples(&refs, list, ref_idx) {
                    2
                } else {
                    0
                };
                // (mvp + mvd) wrapped to 16 bits (8-197 to 8-200).
                motion.mv[list] =
                    [0, 1].map(|k| (((i32::from(mvp[k]) >> bits) + mvd[k]) << bits) as u16 as i16);
            }
            motion
        };
        let motion = if self.own_reference || self.integer_mv {
            self.screen_motion(&refs, g, motion)?
        } else {
            motion
        };
        let (w4, x4, y4) = (self.pic.w4, g.x as usize >> 2, g.y as usize >> 2);
        let x4_end = (x4 + (g.w as usize).div_ceil(4)).min(w4);
        let y4_end = y4 + (g.h as usize).div_ceil(4);
        let y4_end = rows_in(y4_end, w4, first_moved + self.pic.motion.len());
        if x4 < x4_end && y4 < y4_end {
            // The next blocks only read those that they touch.
            let grid = &mut self.pic.motion;
            for yy in y4..y4_end - 1 {
                grid[yy * w4 - first_moved + x4_end - 1] = motion;
            }
            grid[(y4_end - 1) * w4 - first_moved..][x4..x4_end].fill(motion);
        }
        sink.prediction_unit(&PredictionUnit {
            x: g.x,
            y: g.y,
            w: g.w,
            h: g.h,
            motion,
        });
        Ok(merge)
    }

    /// Whether a reference index stands for the current picture.
    fn is_own_reference(&self, refs: &SliceRefs<'_>, list: usize, ref_idx: i8) -> bool {
        // No other picture has its POC.
        self.own_reference
            && usize::try_from(ref_idx).is_ok_and(|i| refs.lists[list].get(i) == Some(&refs.poc))
    }

    /// Whether the vectors to a reference picture are in whole samples.
    fn whole_samples(&self, refs: &SliceRefs<'_>, list: usize, ref_idx: i8) -> bool {
        self.integer_mv || self.is_own_reference(refs, list, ref_idx)
    }

    /// The motion of a prediction block with the tools for screen content (§8.5.3.2.1): vectors in
    /// whole samples, 8×8 blocks predicted from one picture, and copies of what the current
    /// picture already holds.
    #[inline(never)]
    fn screen_motion(
        &self,
        refs: &SliceRefs<'_>,
        g: &PuGeom,
        mut m: Motion,
    ) -> Result<Motion, Error> {
        for list in 0..2 {
            if m.uses(list) && self.whole_samples(refs, list, m.ref_idx[list]) {
                m.mv[list] = m.mv[list].map(|v| v >> 2 << 2);
            }
        }
        // TwoVersionsOfCurrDecPicFlag (7-40).
        let two_versions = self.own_reference
            && (self.sps.sample_adaptive_offset_enabled_flag
                || !self.pps.pps_deblocking_filter_disabled_flag
                || self.pps.deblocking_filter_override_enabled_flag);
        if two_versions && (g.w, g.h) == (8, 8) && m.uses(0) && m.uses(1) {
            let whole = m.mv.map(|mv| (mv[0] | mv[1]) & 3 == 0);
            let poc = |list: usize| refs.lists[list].get(m.ref_idx[list] as usize);
            if whole == [false; 2] && !(m.mv[0] == m.mv[1] && poc(0) == poc(1)) {
                m = Motion::l0(m.mv[0], m.ref_idx[0]);
            }
        }
        for list in 0..2 {
            if self.is_own_reference(refs, list, m.ref_idx[list]) && !self.is_decoded(g, m.mv[list])
            {
                return Err(Error::Invalid(
                    "a block is copied from samples that are not decoded yet",
                ));
            }
        }
        Ok(m)
    }

    /// Whether the samples that `mv` points at in the current picture, and those that interpolate
    /// its chroma, are there and may be used (8-104 to 8-106).
    fn is_decoded(&self, g: &PuGeom, mv: inter::Mv) -> bool {
        // Of the chroma planes, only smaller ones have vectors between samples.
        let (sw, sh) = self.sps.chroma_subsampling();
        let around = |v: i16, sub: u32| if v & (4 * sub as i16 - 1) != 0 { 2 } else { 0 };
        let (dx, dy) = (i64::from(mv[0] >> 2), i64::from(mv[1] >> 2));
        let (ox, oy) = (around(mv[0], sw), around(mv[1], sh));
        let (x, y) = (i64::from(g.x) + dx, i64::from(g.y) + dy);
        let (right, bottom) = (x + i64::from(g.w) - 1 + ox, y + i64::from(g.h) - 1 + oy);
        let (x_cb, y_cb) = (i64::from(g.x_cb), i64::from(g.y_cb));
        let ctb = |v: i64| v >> self.sps.log2_ctb_size;
        self.pic.available(g.x_cb, g.y_cb, x - ox, y - oy)
            && self.pic.available(g.x_cb, g.y_cb, right, bottom)
            && (right < x_cb || bottom < y_cb)
            && ctb(right) - ctb(x_cb) <= ctb(y_cb) - ctb(bottom)
    }

    /// `ref_idx_lX` (§7.3.8.6): truncated Rice with cMax = `num_ref_idx_active - 1`, two
    /// context-coded bins then bypass bins; 0 when the list has a single active entry. Both
    /// lists share the same contexts (Table 9-4).
    fn ref_idx(&mut self, list: usize) -> i8 {
        let c_max = self.num_ref_idx[list].saturating_sub(1);
        let base = ctx::REF_IDX_L0;
        let mut ref_idx = 0;
        while ref_idx < c_max {
            let bin = if ref_idx < 2 {
                self.flag(base + ref_idx)
            } else {
                self.bypass() == 1
            };
            if !bin {
                break;
            }
            ref_idx += 1;
        }
        ref_idx as i8
    }

    /// `mvd_coding()` (§7.3.8.9): the motion vector difference.
    fn mvd_coding(&mut self) -> Result<[i32; 2], Error> {
        let greater0 = [
            self.flag(ctx::ABS_MVD_GREATER0_FLAG),
            self.flag(ctx::ABS_MVD_GREATER0_FLAG),
        ];
        let mut greater1 = [false; 2];
        for k in 0..2 {
            if greater0[k] {
                greater1[k] = self.flag(ctx::ABS_MVD_GREATER1_FLAG + 1);
            }
        }
        let mut mvd = [0i32; 2];
        for k in 0..2 {
            if greater0[k] {
                let abs = if greater1[k] {
                    i64::from(self.eg_bypass(1)?) + 2
                } else {
                    1
                };
                if abs > 1 << 15 {
                    return Err(Error::Invalid("motion vector difference out of range"));
                }
                let negative = self.bypass() == 1;
                mvd[k] = if negative { -(abs as i32) } else { abs as i32 };
            }
        }
        Ok(mvd)
    }

    /// `pcm_sample()` (§7.3.8.7): raw samples after byte alignment, then CABAC restarts.
    fn pcm_sample(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        params: crate::params::Pcm,
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        let start = self.pos + self.engine.aligned_position_after_terminate();
        let data = self.data.get(start..).ok_or(Error::UnexpectedEof)?;
        let mut r = BitReader::new(data);
        let n_luma = 1usize << (2 * log2_size);
        let luma = (0..n_luma)
            .map(|_| r.bits(u32::from(params.bit_depth_luma)).map(|v| v as u16))
            .collect::<Result<Vec<_>, _>>()?;
        let (cb, cr) = if self.sps.chroma_array_type() != 0 {
            let (sw, sh) = self.sps.chroma_subsampling();
            let n = n_luma / (sw * sh) as usize;
            let mut read = || {
                (0..n)
                    .map(|_| r.bits(u32::from(params.bit_depth_chroma)).map(|v| v as u16))
                    .collect::<Result<Vec<_>, _>>()
            };
            (read()?, read()?)
        } else {
            (Vec::new(), Vec::new())
        };
        sink.pcm(x0, y0, log2_size, [&luma, &cb, &cr]);
        if !r.is_byte_aligned() {
            return Err(Error::Invalid("PCM samples do not end on a byte boundary"));
        }
        self.pos = start + r.position() / 8;
        self.engine =
            ArithmeticDecoder::new(self.data.get(self.pos..).ok_or(Error::UnexpectedEof)?)?;
        Ok(())
    }

    /// Intra prediction modes of a CU (§7.3.8.5 syntax, §8.4.2 and §8.4.3 derivations).
    /// Returns the luma mode of each prediction block and the chroma mode(s).
    fn intra_modes(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        part_nxn: bool,
    ) -> Result<([u8; 4], [u8; 4]), Error> {
        let n_parts = if part_nxn { 4 } else { 1 };
        let pb_size = if part_nxn {
            1u32 << (log2_size - 1)
        } else {
            1 << log2_size
        };
        let mut prev_flags = [false; 4];
        for f in prev_flags.iter_mut().take(n_parts) {
            *f = self.flag(ctx::PREV_INTRA_LUMA_PRED_FLAG);
        }
        let mut luma = [1u8; 4];
        for (i, &prev) in prev_flags.iter().enumerate().take(n_parts) {
            let (xp, yp) = (x0 + (i as u32 % 2) * pb_size, y0 + (i as u32 / 2) * pb_size);
            let candidates = self.mpm_candidates(xp, yp);
            let mode = if prev {
                let mpm_idx = self.tr_bypass(2) as usize;
                candidates[mpm_idx]
            } else {
                // Sorted without branches: their order cannot be predicted.
                let [a, b, c] = candidates;
                let (low, high) = (a.min(b), a.max(b));
                let mut mode = self.engine.decode_bypass_bits(5) as u8;
                for c in [low.min(c), high.min(low.max(c)), high.max(c)] {
                    if mode >= c {
                        mode += 1;
                    }
                }
                mode
            };
            luma[i] = mode;
            Picture::fill(|p| &mut p.intra_mode, self.pic, xp, yp, pb_size, mode);
        }
        if !part_nxn {
            luma = [luma[0]; 4];
        }

        let mut chroma = [0u8; 4];
        match self.sps.chroma_array_type() {
            0 => {}
            3 if part_nxn => {
                for i in 0..4 {
                    chroma[i] = self.chroma_mode(luma[i]);
                }
            }
            _ => chroma = [self.chroma_mode(luma[0]); 4],
        }
        Ok((luma, chroma))
    }

    /// Most probable mode candidates (§8.4.2).
    fn mpm_candidates(&self, xp: u32, yp: u32) -> [u8; 3] {
        let mode = |unit: Option<usize>| match unit {
            Some(i) if self.sps.pcm.is_none() || !self.pic.pcm[i] => self.pic.intra_mode[i],
            _ => 1,
        };
        let a = mode(self.pic.left_unit(xp, yp));
        // The one above must be in the same row of CTBs.
        let same_row = yp & (self.sps.ctb_size() - 1) != 0;
        let b = mode(same_row.then(|| self.pic.idx(xp, yp) - self.pic.w4));
        if a == b {
            if a < 2 {
                [0, 1, 26]
            } else {
                [a, 2 + ((a + 29) % 32), 2 + ((a - 2 + 1) % 32)]
            }
        } else {
            let c = if a != 0 && b != 0 {
                0
            } else if a != 1 && b != 1 {
                1
            } else {
                26
            };
            [a, b, c]
        }
    }

    /// `intra_chroma_pred_mode` and derivation of `IntraPredModeC` (§8.4.3).
    fn chroma_mode(&mut self, luma: u8) -> u8 {
        let syntax = if !self.flag(ctx::INTRA_CHROMA_PRED_MODE) {
            4
        } else {
            self.engine.decode_bypass_bits(2) as u8
        };
        let mode = match syntax {
            4 => luma,
            s => {
                let m = [0, 26, 10, 1][usize::from(s)];
                if m == luma { 34 } else { m }
            }
        };
        if self.sps.chroma_array_type() == 2 {
            // Table 8-3: 4:2:2 mode mapping.
            // Chroma has half the horizontal resolution: horizontal-ish angles are doubled and
            // vertical-ish ones halved, then rounded to the nearest mode.
            const MAP_422: [u8; 35] = [
                0, 1, 2, 2, 2, 2, 3, 5, 7, 8, 10, 12, 13, 15, 17, 18, 19, 20, 21, 22, 23, 23, 24,
                24, 25, 25, 26, 27, 27, 28, 28, 29, 29, 30, 31,
            ];
            MAP_422[usize::from(mode)]
        } else {
            mode
        }
    }

    /// `transform_tree()` (§7.3.8.8).
    #[allow(clippy::too_many_arguments)]
    fn transform_tree(
        &mut self,
        t: &TreeCtx,
        x0: u32,
        y0: u32,
        x_base: u32,
        y_base: u32,
        log2_size: u8,
        depth: u8,
        blk_idx: u8,
        parent_cbf_cb: [bool; 2],
        parent_cbf_cr: [bool; 2],
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        let chroma_type = self.sps.chroma_array_type();
        let inter_split = t.inter_split && depth == 0;
        let split = if log2_size <= self.sps.log2_max_luma_transform_block_size
            && log2_size > self.sps.log2_min_luma_transform_block_size
            && depth < t.max_depth
            && !(t.part_nxn && depth == 0)
            && !inter_split
        {
            self.flag(ctx::SPLIT_TRANSFORM_FLAG + usize::from(5 - log2_size))
        } else {
            log2_size > self.sps.log2_max_luma_transform_block_size
                || (t.part_nxn && depth == 0)
                || (inter_split && log2_size > self.sps.log2_min_luma_transform_block_size)
        };

        let mut cbf_cb = [false; 2];
        let mut cbf_cr = [false; 2];
        if (log2_size > 2 && chroma_type != 0) || chroma_type == 3 {
            let second = chroma_type == 2 && (!split || log2_size == 3);
            // Each component is gated on its own parent CBF (§7.3.8.8).
            for (cbf, parent) in [(&mut cbf_cb, parent_cbf_cb), (&mut cbf_cr, parent_cbf_cr)] {
                if depth == 0 || parent[0] {
                    cbf[0] = self.flag(ctx::CBF_CHROMA + usize::from(depth));
                    if second {
                        cbf[1] = self.flag(ctx::CBF_CHROMA + usize::from(depth));
                    }
                }
            }
        }

        if split {
            let half = 1u32 << (log2_size - 1);
            for (i, (dx, dy)) in [(0, 0), (half, 0), (0, half), (half, half)]
                .into_iter()
                .enumerate()
            {
                self.transform_tree(
                    t,
                    x0 + dx,
                    y0 + dy,
                    x0,
                    y0,
                    log2_size - 1,
                    depth + 1,
                    i as u8,
                    cbf_cb,
                    cbf_cr,
                    sink,
                )?;
            }
            Ok(())
        } else {
            // cbf_luma is inferred to be 1 for the root of an inter tree without chroma
            // residual: rqt_root_cbf already said there is a residual.
            let cbf_luma =
                if !t.inter || depth != 0 || cbf_cb.contains(&true) || cbf_cr.contains(&true) {
                    self.flag(ctx::CBF_LUMA + usize::from(depth == 0))
                } else {
                    true
                };
            self.transform_unit(
                t,
                x0,
                y0,
                x_base,
                y_base,
                log2_size,
                blk_idx,
                cbf_luma,
                cbf_cb,
                cbf_cr,
                parent_cbf_cb,
                parent_cbf_cr,
                sink,
            )
        }
    }

    /// `delta_qp()` (§7.3.8.14).
    #[inline(always)]
    fn delta_qp(&mut self) -> Result<(), Error> {
        if self.pps.diff_cu_qp_delta_depth.is_none() || self.is_cu_qp_delta_coded {
            return Ok(());
        }
        let mut abs = 0;
        while abs < 5 && self.flag(ctx::CU_QP_DELTA_ABS + usize::from(abs > 0)) {
            abs += 1;
        }
        if abs == 5 {
            abs = self
                .eg_bypass(0)?
                .checked_add(abs)
                .ok_or(Error::Invalid("cu_qp_delta_abs out of range"))?;
        }
        let negative = abs > 0 && self.bypass() == 1;
        // `abs` may not fit in an `i32`.
        let value = i64::from(abs) * if negative { -1 } else { 1 };
        let b = i64::from(self.qp_bd_offset);
        if !(-(26 + b / 2)..=25 + b / 2).contains(&value) {
            return Err(Error::Invalid("CuQpDeltaVal out of range"));
        }
        self.is_cu_qp_delta_coded = true;
        self.cu_qp_delta_val = value as i32;
        Ok(())
    }

    /// `chroma_qp_offset()` (§7.3.8.14).
    #[inline(always)]
    fn chroma_qp_offset(&mut self) {
        if !self.cu_chroma_qp_offset_enabled || self.is_cu_chroma_qp_offset_coded {
            return;
        }
        let list = &self.pps.range_extension.chroma_qp_offset_list;
        let flag = self.flag(ctx::CU_CHROMA_QP_OFFSET_FLAG);
        let mut idx = 0;
        if flag && list.len() > 1 {
            while idx < list.len() - 1 && self.flag(ctx::CU_CHROMA_QP_OFFSET_IDX) {
                idx += 1;
            }
        }
        self.is_cu_chroma_qp_offset_coded = true;
        self.cu_qp_offset = chroma_qp_offset(list, flag, idx);
    }

    /// `transform_unit()` (§7.3.8.10).
    #[allow(clippy::too_many_arguments)]
    fn transform_unit(
        &mut self,
        t: &TreeCtx,
        x0: u32,
        y0: u32,
        x_base: u32,
        y_base: u32,
        log2_size: u8,
        blk_idx: u8,
        cbf_luma: bool,
        cbf_cb: [bool; 2],
        cbf_cr: [bool; 2],
        parent_cbf_cb: [bool; 2],
        parent_cbf_cr: [bool; 2],
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        let chroma_type = self.sps.chroma_array_type();
        let small_420 = chroma_type != 3 && log2_size == 2;
        // Chroma of 4×4 luma blocks (4:2:0 / 4:2:2) is coded with the last of the four blocks.
        let (eff_cb, eff_cr) = if small_420 {
            (parent_cbf_cb, parent_cbf_cr)
        } else {
            (cbf_cb, cbf_cr)
        };
        let cbf_chroma = chroma_type != 0 && (eff_cb[0] || eff_cr[0] || eff_cb[1] || eff_cr[1]);

        if cbf_luma || cbf_chroma {
            if self.pps.scc_extension.act_qp_offsets.is_some() {
                // Intra blocks have the same mode in all planes (intra_chroma_pred_mode 4).
                let allowed = t.inter || t.chroma_modes == t.luma_modes;
                let on = allowed && self.flag(ctx::TU_RESIDUAL_ACT_FLAG);
                if on
                    && self.cu_transquant_bypass
                    && self.sps.bit_depth_luma != self.sps.bit_depth_chroma
                {
                    return Err(Error::Invalid(
                        "lossless colour transform with two bit depths",
                    ));
                }
                sink.colour_transform(on);
            }
            self.delta_qp()?;
            if cbf_chroma && !self.cu_transquant_bypass {
                self.chroma_qp_offset();
            }
        } else if self.pps.scc_extension.act_qp_offsets.is_some() {
            sink.colour_transform(false);
        }

        let qp_y = self.current_qp_y();
        let luma_mode = self.pic.intra_mode[self.pic.idx(x0, y0)];
        let tb = TransformBlock {
            c_idx: 0,
            x: x0,
            y: y0,
            log2_size,
            intra_mode: luma_mode,
            inter: t.inter,
            qp_y,
            cu_qp_offset: 0,
            res_scale_val: 0,
            coeffs: None,
            scaled: false,
            coeff_bounds: (0, 0),
            transform_skip: false,
            transquant_bypass: self.cu_transquant_bypass,
            explicit_rdpcm: None,
        };
        self.block(tb, cbf_luma, sink)?;

        if chroma_type == 0 {
            return Ok(());
        }
        let (sw, sh) = self.sps.chroma_subsampling();
        let log2_c = if chroma_type == 3 {
            log2_size
        } else {
            log2_size.max(3) - 1
        };
        let (xc, yc) = if small_420 {
            if blk_idx != 3 {
                return Ok(());
            }
            (x_base, y_base)
        } else {
            (x0, y0)
        };
        let pb = if t.part_nxn && chroma_type == 3 {
            let half = 1u32 << (t.log2_cb - 1);
            usize::from(xc >= t.x_cu + half) + 2 * usize::from(yc >= t.y_cu + half)
        } else {
            0
        };
        let chroma_mode = t.chroma_modes[pb];
        let n_sub = if chroma_type == 2 { 2 } else { 1 };
        for (c, cbf) in [(1u8, eff_cb), (2u8, eff_cr)] {
            let res_scale = if self
                .pps
                .range_extension
                .cross_component_prediction_enabled_flag
                && cbf_luma
                && t.chroma_modes[pb] == t.luma_modes[pb]
            {
                self.cross_comp_pred(c - 1)
            } else {
                0
            };
            let offset = if c == 1 {
                self.cu_qp_offset.0
            } else {
                self.cu_qp_offset.1
            };
            for i in 0..n_sub {
                let (x, y) = (inter::per(xc, sw), inter::per(yc, sh) + (i << log2_c));
                let tb = TransformBlock {
                    c_idx: c,
                    x,
                    y,
                    log2_size: log2_c,
                    intra_mode: chroma_mode,
                    inter: t.inter,
                    qp_y,
                    cu_qp_offset: offset,
                    res_scale_val: res_scale,
                    coeffs: None,
                    scaled: false,
                    coeff_bounds: (0, 0),
                    transform_skip: false,
                    transquant_bypass: self.cu_transquant_bypass,
                    explicit_rdpcm: None,
                };
                self.block(tb, cbf[i as usize], sink)?;
            }
        }
        Ok(())
    }

    /// `cross_comp_pred()` (§7.3.8.12): returns `ResScaleVal`.
    fn cross_comp_pred(&mut self, c: u8) -> i8 {
        let base = ctx::LOG2_RES_SCALE_ABS_PLUS1 + 4 * usize::from(c);
        let mut v = 0;
        while v < 4 && self.flag(base + v) {
            v += 1;
        }
        if v == 0 {
            return 0;
        }
        let negative = self.flag(ctx::RES_SCALE_SIGN_FLAG + usize::from(c));
        let s = 1i8 << (v - 1);
        if negative { -s } else { s }
    }

    /// Parses the residual of one block if coded, then emits it.
    ///
    /// Inlined: `tb`, just written field by field, would be copied by 16 bytes, which waits for all
    /// the writes to end.
    #[inline(always)]
    fn block(
        &mut self,
        tb: TransformBlock<'static>,
        cbf: bool,
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        // For the lifetime of the coefficients.
        let mut tb: TransformBlock<'_> = tb;
        let n = 1usize << (2 * tb.log2_size);
        self.explicit_rdpcm = None;
        if cbf {
            let scaling = sink.scaling(&tb);
            tb.scaled = scaling.is_some();
            // By reference: a copy, by 16 bytes, waits for the writes of its fields.
            let scaling = scaling.as_ref().unwrap_or(&Scaling::NONE);
            tb.transform_skip =
                self.residual_coding(tb.log2_size, tb.c_idx, tb.intra_mode, tb.inter, scaling)?;
            let (_, cols, rows) = self.coeff_bounds;
            tb.coeff_bounds = (cols as u8, rows as u8);
            tb.explicit_rdpcm = self.explicit_rdpcm;
        }
        let coeffs = std::mem::take(&mut self.coeffs);
        tb.coeffs = cbf.then(|| &coeffs[..n]);
        sink.transform_block(&tb);
        self.coeffs = coeffs;
        Ok(())
    }

    /// Zeroes the coefficients written by the last `residual_coding`, and only those.
    #[inline]
    fn clear_coeffs(&mut self) {
        let (size, cols, rows) = self.coeff_bounds;
        if rows == 0 || cols == 0 {
            self.coeff_bounds = (size, 0, 0);
            return;
        }
        let end = (rows * size).min(self.coeffs.len());
        if end <= 16 {
            self.coeffs[..16].fill(0);
        } else if cols == size || end <= 64 {
            self.coeffs[..end].fill(0);
        } else if cols <= 4 {
            let mut off = 0;
            while off + 4 <= end {
                self.coeffs[off..off + 4].fill(0);
                off += size;
            }
        } else if cols <= 8 {
            let mut off = 0;
            while off + 8 <= end {
                self.coeffs[off..off + 8].fill(0);
                off += size;
            }
        } else {
            let mut off = 0;
            while off + cols <= end {
                self.coeffs[off..off + cols].fill(0);
                off += size;
            }
        }
        self.coeff_bounds = (size, 0, 0);
    }

    /// `residual_coding()` (§7.3.8.11). Fills `self.coeffs[..size²]`, scaled by `scaling`, and
    /// `self.explicit_rdpcm`, and returns `transform_skip_flag`.
    fn residual_coding(
        &mut self,
        log2_size: u8,
        c_idx: u8,
        intra_mode: u8,
        inter: bool,
        scaling: &Scaling<'_>,
    ) -> Result<bool, Error> {
        let size = 1usize << log2_size;
        self.clear_coeffs();
        self.coeff_bounds.0 = size;
        let luma = c_idx == 0;
        // Kept out of memory during the loops.
        let mut engine = self.engine.clone();

        let transform_skip = self.pps.transform_skip_enabled_flag
            && !self.cu_transquant_bypass
            && log2_size <= self.pps.range_extension.log2_max_transform_skip_block_size
            && self.flag_with(
                &mut engine,
                if luma {
                    ctx::TRANSFORM_SKIP_FLAG_LUMA
                } else {
                    ctx::TRANSFORM_SKIP_FLAG_CHROMA
                },
            );
        // explicit_rdpcm_flag and explicit_rdpcm_dir_flag (inter blocks without transform).
        if inter
            && self.sps.range_extension.explicit_rdpcm_enabled_flag
            && (transform_skip || self.cu_transquant_bypass)
            && self.flag_with(&mut engine, ctx::EXPLICIT_RDPCM_FLAG + usize::from(!luma))
        {
            self.explicit_rdpcm = Some(self.flag_with(
                &mut engine,
                ctx::EXPLICIT_RDPCM_DIR_FLAG + usize::from(!luma),
            ));
        }

        // last_sig_coeff_{x,y}_prefix (§9.3.4.2.3).
        let (ctx_offset, ctx_shift) = if luma {
            (
                3 * (log2_size - 2) + ((log2_size - 1) >> 2),
                (log2_size + 1) >> 2,
            )
        } else {
            (15, log2_size - 2)
        };
        let c_max = (u32::from(log2_size) << 1) - 1;
        let mut prefix = [0u32; 2];
        for (k, base) in [ctx::LAST_SIG_COEFF_X_PREFIX, ctx::LAST_SIG_COEFF_Y_PREFIX]
            .into_iter()
            .enumerate()
        {
            while prefix[k] < c_max
                && self.flag_with(
                    &mut engine,
                    base + usize::from(ctx_offset) + (prefix[k] as usize >> ctx_shift),
                )
            {
                prefix[k] += 1;
            }
        }
        let mut last = [0u32; 2];
        for k in 0..2 {
            last[k] = if prefix[k] > 3 {
                let n = (prefix[k] >> 1) - 1;
                let suffix = engine.decode_bypass_run(n);
                (1 << n) * (2 + (prefix[k] & 1)) + suffix
            } else {
                prefix[k]
            };
        }

        // Scan order (§7.4.9.11).
        let scan =
            if log2_size == 2 || (log2_size == 3 && (luma || self.sps.chroma_array_type() == 3)) {
                match intra_mode {
                    6..=14 => ScanType::Vertical,
                    22..=30 => ScanType::Horizontal,
                    _ => ScanType::Diagonal,
                }
            } else {
                ScanType::Diagonal
            };
        if scan == ScanType::Vertical {
            last.swap(0, 1);
        }
        let (last_x, last_y) = (usize::from(last[0] as u8), usize::from(last[1] as u8));
        if last_x >= size || last_y >= size {
            return Err(Error::Invalid(
                "last significant coefficient outside the block",
            ));
        }

        let log2_sb = log2_size - 2;
        let sb_scan = scan_order(log2_sb, scan);
        let sb_width = 1usize << log2_sb;
        // Two inverse lookups locate the last significant coefficient directly instead of
        // walking the coded sub-blocks backwards: its sub-block, and its position inside it.
        let last_sub_block =
            usize::from(scan_index(log2_sb, scan)[(last_y >> 2) * sb_width + (last_x >> 2)]);
        let last_scan_pos = usize::from(scan_index(2, scan)[(last_y & 3) * 4 + (last_x & 3)]);
        let places = sub_places(log2_size, scan);

        let mut coded_sb: u64 = 0;
        // Implicit RDPCM (intra, horizontal/vertical, no transform) and explicit RDPCM disable
        // sign hiding.
        let implicit_rdpcm = !inter
            && self.sps.range_extension.implicit_rdpcm_enabled_flag
            && (transform_skip || self.cu_transquant_bypass)
            && (intra_mode == 10 || intra_mode == 26);
        let sign_hiding_allowed = self.pps.sign_data_hiding_enabled_flag
            && !self.cu_transquant_bypass
            && !implicit_rdpcm
            && self.explicit_rdpcm.is_none();
        // Persistent Rice adaptation (§9.3.3.11): statistics per sub-block type.
        let persistent_rice = self
            .sps
            .range_extension
            .persistent_rice_adaptation_enabled_flag;
        let sb_type =
            2 * usize::from(luma) + usize::from(transform_skip || self.cu_transquant_bypass);
        let ts_ctx = self.sps.range_extension.transform_skip_context_enabled_flag
            && (transform_skip || self.cu_transquant_bypass);
        // `greater1Ctx` of the last coded sub-block; starts at 1 so the first sub-block is unaffected.
        let mut greater1_ctx_state: u8 = 1;

        let bd = if luma {
            self.sps.bit_depth_luma
        } else {
            self.sps.bit_depth_chroma
        };
        let extended_precision = self.sps.range_extension.extended_precision_processing_flag;
        let (log2_tr, max_short_remaining) = if extended_precision {
            let log2_tr = 15u32.max(u32::from(bd) + 6);
            (log2_tr, ArithmeticDecoder::max_short_remaining(log2_tr))
        } else {
            (15, const { ArithmeticDecoder::max_short_remaining(15) })
        };
        let coeff_min = -(1i32 << log2_tr);
        let coeff_max = (1i32 << log2_tr) - 1;

        let factors = if transform_skip && size > 4 {
            &[]
        } else {
            scaling.factors
        };
        let (scale, shift) = (scaling.scale, scaling.shift & 63);
        let flat_factor = 16 * scale;
        let round = 1i64 << shift >> 1;

        for i in (0..=last_sub_block).rev() {
            let (xs, ys) = sb_scan[i];
            let (xs, ys) = (usize::from(xs), usize::from(ys));
            let sb_bit = 1u64 << ((ys << 3) | xs);
            let right = xs + 1 < sb_width && (coded_sb & (1u64 << ((ys << 3) | (xs + 1)))) != 0;
            let below = ys + 1 < sb_width && (coded_sb & (1u64 << (((ys + 1) << 3) | xs))) != 0;
            let mut infer_sb_dc = false;
            let is_coded = if i < last_sub_block && i > 0 {
                let inc = usize::from(right | below) + if luma { 0 } else { 2 };
                let c = self.flag_with(&mut engine, ctx::CODED_SUB_BLOCK_FLAG + inc);
                infer_sb_dc = true;
                c
            } else {
                true
            };
            if is_coded {
                coded_sb |= sb_bit;
            }

            // Significant positions, in decreasing scan position.
            let mut sig = [0u8; 16];
            let mut n_sig = 0;
            if i == last_sub_block {
                sig[0] = last_scan_pos as u8;
                n_sig = 1;
            }
            if is_coded {
                let prev_csbf = u8::from(right) | (u8::from(below) << 1);
                let start = if i == last_sub_block {
                    last_scan_pos as i32 - 1
                } else {
                    15
                };
                if start >= 0 {
                    let models = &mut self.ctx.models;
                    let sig_models = &mut models[ctx::SIG_COEFF_FLAG..ctx::SIG_COEFF_FLAG + 44];
                    let end = start as usize;
                    let chroma_base = if luma { 0 } else { 27 };
                    if ts_ctx {
                        let idx = if luma { 42 } else { 43 };
                        let mut c = sig_models[idx];
                        let before = n_sig;
                        for n in (1..=end).rev() {
                            let bin = usize::from(engine.decode_packed(&mut c));
                            sig[n_sig & 15] = n as u8;
                            n_sig += bin;
                        }
                        if (infer_sb_dc && n_sig == before) || engine.decode_packed(&mut c) == 1 {
                            sig[n_sig & 15] = 0;
                            n_sig += 1;
                        }
                        sig_models[idx] = c;
                    } else if log2_size == 2 {
                        // 4×4 blocks use Table 9-39 offsets in `chroma_base..chroma_base + 9`.
                        let map = &SIG_4X4_SCAN[scan as usize];
                        let sub = &mut sig_models[chroma_base..chroma_base + 16];
                        let before = n_sig;
                        for (idx_m1, &ci_raw) in map[1..=end].iter().enumerate().rev() {
                            let bin = usize::from(
                                engine.decode_packed(&mut sub[usize::from(ci_raw) & 15]),
                            );
                            sig[n_sig & 15] = (idx_m1 + 1) as u8;
                            n_sig += bin;
                        }
                        if (infer_sb_dc && n_sig == before)
                            || engine.decode_packed(&mut sub[usize::from(map[0]) & 15]) == 1
                        {
                            sig[n_sig & 15] = 0;
                            n_sig += 1;
                        }
                    } else {
                        let base = sig_subblock_base(log2_size, luma, xs, ys, scan);
                        let dc_ctx = (xs == 0 && ys == 0).then_some(chroma_base);
                        if prev_csbf == 3 {
                            let idx = (base + 2).min(43);
                            let mut e = ArithmeticDecoder::context_entry(sig_models[idx]);
                            let before = n_sig;
                            for n in (1..=end).rev() {
                                let bin = usize::from(engine.decode_entry(&mut e));
                                sig[n_sig & 15] = n as u8;
                                n_sig += bin;
                            }
                            let infer_dc = infer_sb_dc && n_sig == before;
                            let dc_sig = if infer_dc {
                                true
                            } else if dc_ctx.is_none() {
                                engine.decode_entry(&mut e) == 1
                            } else {
                                false
                            };
                            sig_models[idx] = ArithmeticDecoder::entry_state_mps(e);
                            if !infer_dc && let Some(dc_idx) = dc_ctx {
                                if engine.decode_packed(&mut sig_models[dc_idx]) == 1 {
                                    sig[n_sig & 15] = 0;
                                    n_sig += 1;
                                }
                            } else if dc_sig {
                                sig[n_sig & 15] = 0;
                                n_sig += 1;
                            }
                        } else if prev_csbf == 0 && scan == ScanType::Diagonal {
                            // Diagonal `prev_csbf == 0` is contiguous: 15..=6 -> c0, 5..=1 -> c1, 0 -> c2/dc.
                            let before = n_sig;
                            if end >= 6 {
                                let mut e0 = ArithmeticDecoder::context_entry(sig_models[base]);
                                for n in (6..=end).rev() {
                                    let bin = usize::from(engine.decode_entry(&mut e0));
                                    sig[n_sig & 15] = n as u8;
                                    n_sig += bin;
                                }
                                sig_models[base] = ArithmeticDecoder::entry_state_mps(e0);
                            }
                            if end >= 1 {
                                let mut e1 = ArithmeticDecoder::context_entry(sig_models[base + 1]);
                                for n in (1..=end.min(5)).rev() {
                                    let bin = usize::from(engine.decode_entry(&mut e1));
                                    sig[n_sig & 15] = n as u8;
                                    n_sig += bin;
                                }
                                sig_models[base + 1] = ArithmeticDecoder::entry_state_mps(e1);
                            }
                            let infer_dc = infer_sb_dc && n_sig == before;
                            if infer_dc {
                                sig[n_sig & 15] = 0;
                                n_sig += 1;
                            } else {
                                let idx = dc_ctx.unwrap_or(base + 2).min(43);
                                if engine.decode_packed(&mut sig_models[idx]) == 1 {
                                    sig[n_sig & 15] = 0;
                                    n_sig += 1;
                                }
                            }
                        } else {
                            // `base` is at most 39 and classes are in 0..=2. Pack all three
                            // contexts in one `u32` register to avoid stack load/store stalls.
                            let pat = SIG_CLASS_PACKED[scan as usize][usize::from(prev_csbf & 3)];
                            let mut c_pack = u32::from(sig_models[base])
                                | (u32::from(sig_models[base + 1]) << 8)
                                | (u32::from(sig_models[base + 2]) << 16);
                            let before = n_sig;
                            for n in (1..=end).rev() {
                                let sh = ((pat >> (n * 2)) & 3) << 3;
                                let mut cm = (c_pack >> sh) as u8;
                                let bin = usize::from(engine.decode_packed(&mut cm));
                                c_pack = (c_pack & !(0xffu32 << sh)) | (u32::from(cm) << sh);
                                sig[n_sig & 15] = n as u8;
                                n_sig += bin;
                            }
                            let infer_dc = infer_sb_dc && n_sig == before;
                            let dc_sig = if infer_dc {
                                true
                            } else if dc_ctx.is_none() {
                                let sh = (pat & 3) << 3;
                                let mut cm = (c_pack >> sh) as u8;
                                let b = engine.decode_packed(&mut cm) == 1;
                                c_pack = (c_pack & !(0xffu32 << sh)) | (u32::from(cm) << sh);
                                b
                            } else {
                                false
                            };
                            sig_models[base] = c_pack as u8;
                            sig_models[base + 1] = (c_pack >> 8) as u8;
                            sig_models[base + 2] = (c_pack >> 16) as u8;
                            if !infer_dc && let Some(dc_idx) = dc_ctx {
                                if engine.decode_packed(&mut sig_models[dc_idx]) == 1 {
                                    sig[n_sig & 15] = 0;
                                    n_sig += 1;
                                }
                            } else if dc_sig {
                                sig[n_sig & 15] = 0;
                                n_sig += 1;
                            }
                        }
                    }
                }
            }
            if n_sig == 0 {
                continue;
            }

            // coeff_abs_level_greater1_flag (§9.3.4.2.6), first 8 coefficients.
            let mut ctx_set = if i == 0 || !luma { 0 } else { 2 };
            if greater1_ctx_state == 0 {
                ctx_set += 1;
            }
            let g1_base =
                ctx::COEFF_ABS_LEVEL_GREATER1_FLAG + ctx_set * 4 + if luma { 0 } else { 16 };
            let n_g1 = n_sig.min(8);
            // `greater1Ctx` advances 1 -> 2 -> 3 -> 3 on zeros and falls to 0 for good at the
            // first one. That one comes anywhere: it chooses a context, never a branch.
            let models = &mut self.ctx.models[g1_base..g1_base + 4];
            let mut ones = ArithmeticDecoder::context_entry(models[0]);
            let mut entry = ArithmeticDecoder::context_entry(models[1]);
            let mut greater1_mask = u32::from(engine.decode_entry(&mut entry));
            models[1] = ArithmeticDecoder::entry_state_mps(entry);
            let mut next_flag = |engine: &mut ArithmeticDecoder<'_>, k: usize, zeros: &mut u64| {
                let seen = greater1_mask != 0;
                let mut entry = select_unpredictable(seen, ones, *zeros);
                greater1_mask |= u32::from(engine.decode_entry(&mut entry)) << k;
                ones = select_unpredictable(seen, entry, ones);
                *zeros = select_unpredictable(seen, *zeros, entry);
            };
            if n_g1 >= 2 {
                let mut zeros = ArithmeticDecoder::context_entry(models[2]);
                next_flag(&mut engine, 1, &mut zeros);
                models[2] = ArithmeticDecoder::entry_state_mps(zeros);
            }
            if n_g1 >= 3 {
                let mut zeros = ArithmeticDecoder::context_entry(models[3]);
                for k in 2..n_g1 {
                    next_flag(&mut engine, k, &mut zeros);
                }
                models[3] = ArithmeticDecoder::entry_state_mps(zeros);
            }
            models[0] = ArithmeticDecoder::entry_state_mps(ones);
            greater1_ctx_state = u8::from(greater1_mask == 0);
            // The bit of the first level above 1, and the same if it is above 2.
            let first_g1 = greater1_mask & greater1_mask.wrapping_neg();
            let mut greater2_mask = 0;
            if first_g1 != 0
                && self.flag_with(
                    &mut engine,
                    ctx::COEFF_ABS_LEVEL_GREATER2_FLAG + ctx_set + if luma { 0 } else { 4 },
                )
            {
                greater2_mask = first_g1;
            }
            // The levels that go on with `coeff_abs_level_remaining`: those that reached the
            // largest value their flags can tell.
            let mut escapes =
                ((greater1_mask ^ first_g1) | greater2_mask | 0xff00) & ((1 << n_sig) - 1);

            // `escapeDataPresent` of §7.3.8.11: a second greater1 flag, more
            // than eight significant coefficients, or greater2. With
            // `cabac_bypass_alignment_enabled_flag`, the signs and remaining
            // levels of this sub-block start from `ivlCurrRange = 256`
            // (§9.3.4.3.6). It is evaluated per sub-block, as the reference
            // decoder does.
            if escapes != 0 && self.sps.range_extension.cabac_bypass_alignment_enabled_flag {
                engine.align_bypass();
            }

            let last_sig_pos = usize::from(sig[0]);
            let first_sig_pos = usize::from(sig[(n_sig - 1) & 15]);
            let sign_hidden = sign_hiding_allowed && last_sig_pos - first_sig_pos > 3;

            // Read all coded `coeff_sign_flag` bins (§7.3.8.11) in a single bypass run; with sign
            // data hiding, the last entry in `sig` (lowest scan index) has its sign inferred from parity.
            let coded_signs = n_sig - usize::from(sign_hidden);
            let mut signs = engine.decode_bypass_run(coded_signs as u32) << (32 - coded_signs);

            // Without their signs. The flags tell those that have no `coeff_abs_level_remaining`.
            let mut levels = [1i32; 16];
            levels[first_g1.trailing_zeros() as usize & 15] += i32::from(first_g1 != 0);
            let mut rice: u32 = if persistent_rice {
                u32::from(self.ctx.stat_coeff[sb_type] / 4)
            } else {
                0
            };
            let mut first_remaining = persistent_rice;
            let mut parity =
                n_sig as u32 + greater1_mask.count_ones() + (greater2_mask != 0) as u32;
            while escapes != 0 {
                let k = escapes.trailing_zeros();
                escapes &= escapes - 1;
                let rem = match engine.decode_short_remaining(rice, max_short_remaining) {
                    Some(rem) => rem,
                    None => {
                        // By value: a reference would keep the engine in memory.
                        let rem;
                        let limited = extended_precision.then_some(log2_tr);
                        (engine, rem) = Self::coeff_abs_level_remaining(engine, rice, limited);
                        rem?
                    }
                };
                if first_remaining {
                    first_remaining = false;
                    let stat = &mut self.ctx.stat_coeff[sb_type];
                    // In u64: the shift reaches 32 before `rem` stops raising it.
                    let (rem, shift) = (u64::from(rem), *stat / 4);
                    if rem >= (3u64 << shift) {
                        *stat += 1;
                    } else if 2 * rem < (1u64 << shift) && *stat > 0 {
                        *stat -= 1;
                    }
                }
                let base = 1 + ((greater1_mask >> k) & 1) + ((greater2_mask >> k) & 1);
                // Capped at 4 unless persistent Rice adaptation is enabled (§9.3.3.11).
                let level = rem + base;
                let raised = level > 3 * (1 << rice) && (rice < 4 || persistent_rice);
                rice += u32::from(raised);
                // Only its lowest bit counts: the sum of forged levels may not fit.
                parity ^= rem;
                // TransCoeffLevel is limited to CoeffMin..=CoeffMax (§7.4.9.11), widened when
                // `extended_precision_processing_flag` is set (`max(15, bit_depth + 6)`).
                // A hidden sign is not known yet: `coeff_max + 1` stays for `coeff_min`.
                levels[k as usize & 15] = level.min(coeff_max as u32 + 1) as i32;
            }
            // The hidden sign is that of the last level: negative if the sum of all is odd.
            signs |= (parity & u32::from(sign_hidden)) << (32 - n_sig);

            let sb_base = (ys << 2) * size + (xs << 2);
            let sb = &mut self.coeffs[sb_base..][..3 * size + 4];
            let coeffs = Coefficients {
                sig: &sig,
                count: n_sig,
                levels: &levels,
                signs,
                places,
                round,
                shift,
            };
            // One loop for each kind of block: this runs for each level.
            let positions = if extended_precision {
                coeffs.write(sb, (coeff_min, coeff_max), |_| flat_factor)
            } else if factors.is_empty() {
                coeffs.write(sb, (-32768, 32767), |_| flat_factor)
            } else {
                let factors = &factors[sb_base..][..sb.len()];
                coeffs.write(sb, (-32768, 32767), |at| i64::from(factors[at]) * scale)
            };
            // Smallest rectangle holding the levels.
            let columns = (positions | positions >> 4 | positions >> 8 | positions >> 12) & 15;
            let (cols, rows) = (columns.ilog2() as usize, positions.ilog2() as usize >> 2);
            self.coeff_bounds.1 = self.coeff_bounds.1.max((xs << 2) + cols + 1);
            self.coeff_bounds.2 = self.coeff_bounds.2.max((ys << 2) + rows + 1);
        }
        self.engine = engine;
        Ok(transform_skip)
    }

    /// `coeff_abs_level_remaining` (§9.3.3.11): Rice prefix/suffix, then Exp-Golomb escape.
    ///
    /// `limited` is `log2TransformRange` with `extended_precision_processing_flag`: the prefix
    /// then has at most `32 - log2TransformRange` ones, the last without a zero after it, and the
    /// longest one comes with a suffix of `log2TransformRange` bits (§9.3.3.12).
    #[cold]
    fn coeff_abs_level_remaining(
        mut engine: ArithmeticDecoder<'_>,
        rice: u32,
        limited: Option<u32>,
    ) -> (ArithmeticDecoder<'_>, Result<u32, Error>) {
        let mut remaining = || {
            // Valid levels stay far below 2^28, and so does the Rice parameter that tracks them;
            // a forged run of large levels would raise it until `prefix << rice` overflows.
            if rice > 28 {
                return Err(Error::Invalid("Rice parameter too large"));
            }
            let prefix = engine.decode_bypass_unary_capped(limited.map_or(32, |range| 31 - range));
            if prefix > 32 {
                return Err(Error::Invalid("coeff_abs_level_remaining prefix too long"));
            }
            if prefix <= 3 {
                return Ok((prefix << rice) + engine.decode_bypass_bits(rice));
            }
            let n = match limited {
                Some(range) if prefix == 32 - range => range,
                _ => prefix - 3 + rice,
            };
            if n > 32 {
                return Err(Error::Invalid("coeff_abs_level_remaining suffix too long"));
            }
            let base = ((1u64 << (prefix - 3)) + 2) << rice;
            let v = base + u64::from(engine.decode_bypass_bits(n));
            // The level adds at most 3.
            match u32::try_from(v) {
                Ok(v) if v <= i32::MAX as u32 - 3 => Ok(v),
                _ => Err(Error::Invalid("coeff_abs_level_remaining overflow")),
            }
        };
        let result = remaining();
        (engine, result)
    }
}

/// The levels of a 4×4 sub-block, in the order of the stream.
struct Coefficients<'a> {
    /// The scan position of each.
    sig: &'a [u8; 16],
    count: usize,
    /// Their absolute values.
    levels: &'a [i32; 16],
    /// Their signs, from the highest bit.
    signs: u32,
    /// See [`sub_places`].
    places: &'a [u32; 16],
    round: i64,
    shift: u32,
}

impl Coefficients<'_> {
    /// Writes them at their place from the start of `block`, scaled by `factor`, and returns the
    /// raster positions written, as bits.
    #[inline(always)]
    fn write(
        self,
        block: &mut [i32],
        (min, max): (i32, i32),
        factor: impl Fn(usize) -> i64,
    ) -> u32 {
        let (mut positions, mut signs) = (0, self.signs);
        for k in 0..self.count.min(16) {
            let place = self.places[usize::from(self.sig[k]) & 15];
            positions |= place;
            let at = (place >> 16) as usize;
            let sign = signs as i32 >> 31;
            signs <<= 1;
            let level = i64::from((self.levels[k] ^ sign) - sign);
            let v = (level * factor(at) + self.round) >> self.shift;
            block[at] = v.max(i64::from(min)).min(i64::from(max)) as i32;
        }
        positions & 0xffff
    }
}

/// `CuQpOffsetCb`/`CuQpOffsetCr` selected for the current coding unit.
///
/// A stream may set `cu_chroma_qp_offset_enabled_flag` while the PPS carries an empty offset
/// list; there is then no offset to apply.
fn chroma_qp_offset(list: &[(i8, i8)], flag: bool, idx: usize) -> (i8, i8) {
    if flag {
        list.get(idx).copied().unwrap_or((0, 0))
    } else {
        (0, 0)
    }
}

impl MotionSource for Parser<'_, '_> {
    /// Availability of a neighbouring prediction block (§6.4.2), then its motion.
    fn neighbour(&self, g: &PuGeom, xn: i64, yn: i64) -> Option<Motion> {
        let (xc, yc, n) = (i64::from(g.x_cb), i64::from(g.y_cb), i64::from(g.n_cb));
        let inside = xn >= xc && yn >= yc && xn < xc + n && yn < yc + n;
        let available = if inside {
            // Inside the same coding block: available, except the second NxN block looking at
            // the third one, which is decoded after it.
            !(i64::from(g.w) << 1 == n
                && i64::from(g.h) << 1 == n
                && g.part_idx == 1
                && yc + i64::from(g.h) <= yn
                && xc + i64::from(g.w) > xn)
        } else {
            let y = g.y.wrapping_add_signed(-self.y_offset);
            self.pic
                .available_near(g.x, y, xn, yn - i64::from(self.y_offset))
        };
        if !available {
            return None;
        }
        let yn = yn - i64::from(self.y_offset);
        let m = self.pic.motion[self.pic.idx(xn as u32, yn as u32) - self.pic.first_moved];
        m.is_inter().then_some(m)
    }
}

/// Values shared by the transform tree of one coding unit.
struct TreeCtx {
    x_cu: u32,
    y_cu: u32,
    log2_cb: u8,
    part_nxn: bool,
    luma_modes: [u8; 4],
    chroma_modes: [u8; 4],
    max_depth: u8,
    /// `CuPredMode` is `MODE_INTER`.
    inter: bool,
    /// `interSplitFlag` at depth 0: an inter CU with several prediction blocks and no
    /// transform hierarchy splits its transform tree once.
    inter_split: bool,
}

#[cfg(test)]
mod tests {
    use super::{SIG_4X4_SCAN, SIG_CLASS_PACKED, TABLE_9_39, chroma_qp_offset, next_mark};
    use crate::scan::{ScanType, sub_raster};
    use crate::testutil::CabacWriter;

    /// With more slices than marks, blocks of an old slice never look like the current one's.
    #[test]
    fn slice_marks_never_repeat_while_in_use() {
        let mut marks = [0u8; 600];
        let mut mark = 1;
        for slice in 0..marks.len() {
            assert!(mark != 0 && !marks.contains(&mark), "slice {slice}");
            marks[slice] = mark;
            next_mark(&mut mark, &mut marks);
        }
    }

    #[test]
    fn empty_chroma_qp_offset_list_is_ignored() {
        assert_eq!(chroma_qp_offset(&[], true, 0), (0, 0));
        assert_eq!(chroma_qp_offset(&[(1, -2)], true, 0), (1, -2));
        assert_eq!(chroma_qp_offset(&[(1, -2)], false, 0), (0, 0));
        assert_eq!(chroma_qp_offset(&[(1, -2)], true, 5), (0, 0));
    }

    #[test]
    fn sig_ctx_table_matches_sub_raster() {
        for scan in [ScanType::Diagonal, ScanType::Horizontal, ScanType::Vertical] {
            let sr = sub_raster(scan);
            let s = scan as usize;
            for prev_csbf in 0..4u8 {
                let packed = SIG_CLASS_PACKED[s][usize::from(prev_csbf)];
                for (n, &r) in sr.iter().enumerate() {
                    let (xp, yp) = (r & 3, r >> 2);
                    let expected = match prev_csbf {
                        0 => {
                            if xp + yp == 0 {
                                2
                            } else if xp + yp < 3 {
                                1
                            } else {
                                0
                            }
                        }
                        1 => {
                            if yp == 0 {
                                2
                            } else if yp == 1 {
                                1
                            } else {
                                0
                            }
                        }
                        2 => {
                            if xp == 0 {
                                2
                            } else if xp == 1 {
                                1
                            } else {
                                0
                            }
                        }
                        _ => 2,
                    };
                    assert_eq!((packed >> (n * 2)) & 3, expected);
                }
            }
            for n in 0..16 {
                assert_eq!(SIG_4X4_SCAN[s][n], TABLE_9_39[usize::from(sr[n])]);
            }
        }
    }

    #[test]
    fn extended_precision_and_16bit_inter_slices_are_accepted() {
        use super::{Picture, Sink, SliceRefs, decode_slice_segment};
        use crate::Error;
        use crate::nal::{NalHeader, NalUnit};
        use crate::params::{ParameterSets, Sps};
        use crate::slice::{SliceHeader, SliceType};
        use crate::testutil::BitWriter;

        // 16-bit 4:2:0 SPS with `extended_precision_processing_flag = 1`.
        let mut sw = BitWriter::default();
        sw.bits(0, 4).bits(0, 3).bit(true);
        crate::params::tests::ptl(&mut sw);
        sw.ue(0).ue(1).ue(16).ue(16); // chroma 4:2:0, 16x16
        sw.bit(false).ue(8).ue(8).ue(4); // no crop, 16-bit luma/chroma, max_poc_lsb 16
        sw.bit(true).ue(0).ue(0).ue(0);
        sw.ue(0).ue(1).ue(0).ue(2).ue(0).ue(0); // CB 8..16, TB 4..16
        sw.bit(false).bit(false).bit(false).bit(false); // scaling, amp, sao, pcm
        sw.ue(0); // 0 st_ref_pic_sets
        sw.bit(false).bit(false).bit(false); // lt, tmvp, strong smoothing
        sw.bit(false); // vui = false
        sw.bit(true); // sps_extension_present_flag = true
        sw.bit(true).bits(0, 7); // sps_range_extension_flag = 1, rest 0
        sw.bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(true)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false);
        let sps_rbsp = sw.finish();

        let sps = Sps::parse(&sps_rbsp).unwrap();
        assert!(sps.range_extension.extended_precision_processing_flag);
        assert_eq!((sps.bit_depth_luma, sps.bit_depth_chroma), (16, 16));

        let mut pw = BitWriter::default();
        pw.ue(0)
            .ue(0)
            .bit(false)
            .bit(false)
            .bits(0, 3)
            .bit(false)
            .bit(false);
        pw.ue(0).ue(0).se(0).bit(false).bit(false).bit(false);
        pw.se(0).se(0).bit(false).bit(false).bit(false).bit(false);
        pw.bit(false).bit(false); // no tiles, no wpp
        pw.bit(false).bit(false); // loop_filter_across_slices=false, deblocking_control=false
        pw.bit(false).bit(false).ue(0).bit(false).bit(false);
        let pps_rbsp = pw.finish();

        let mut sets = ParameterSets::default();
        for (t, rbsp) in [(33u8, sps_rbsp), (34, pps_rbsp)] {
            let mut nal = vec![t << 1, 1];
            nal.extend_from_slice(&rbsp);
            sets.add(&NalUnit::parse(&nal).unwrap()).unwrap();
        }
        let (pps_ref, sps_ref) = sets.get(0).unwrap();

        struct NoopSink;
        impl Sink for NoopSink {}
        let mut pic = Picture::new(sps_ref, pps_ref);
        let slice_rbsp = {
            let mut w = BitWriter::default();
            w.bit(true).bit(false).ue(0).ue(2).se(0);
            w.finish()
        };
        let mut hdr = SliceHeader::parse(
            &slice_rbsp,
            &NalHeader::parse(&[19 << 1, 1]).unwrap(),
            &sets,
            None,
        )
        .unwrap();
        let res_i = decode_slice_segment(&mut pic, &hdr, 26, &[0u8; 4], None, &mut NoopSink);
        assert!(!matches!(res_i, Err(Error::Unimplemented(_))), "{res_i:?}");

        hdr.slice_type = SliceType::P;
        let refs = SliceRefs {
            poc: 1,
            lists: [&[0], &[]],
            long_term: [&[false], &[]],
            col: None,
            collocated_from_l0: true,
            no_backward_pred: true,
            pic_size: (16, 16),
            log2_ctb: sps_ref.ctb_size().trailing_zeros() as u8,
        };
        let mut pic2 = Picture::new(sps_ref, pps_ref);
        let res_p =
            decode_slice_segment(&mut pic2, &hdr, 26, &[0u8; 4], Some(&refs), &mut NoopSink);
        assert!(!matches!(res_p, Err(Error::Unimplemented(_))), "{res_p:?}");
    }

    /// `coeff_abs_level_remaining` as §9.3.3.11 writes it: a prefix of at most four ones, then
    /// Exp-Golomb, limited (§9.3.3.12) when `log2_range`, `log2TransformRange`, is given.
    fn write_remaining(w: &mut CabacWriter, value: u32, rice: u32, log2_range: Option<u32>) {
        let c_max = 4 << rice;
        if value < c_max {
            let prefix = value >> rice;
            w.bypass((1 << (prefix + 1)) - 2, prefix + 1);
            w.bypass(value, rice);
            return;
        }
        w.bypass(0b1111, 4);
        let (mut suffix, k) = (value - c_max, rice + 1);
        let max_pre_ext_len = log2_range.map_or(32, |l| 28 - l);
        let mut pre_ext_len = 0;
        while pre_ext_len < max_pre_ext_len && suffix >> k > (2 << pre_ext_len) - 2 {
            pre_ext_len += 1;
            w.bypass(1, 1);
        }
        let escape_length = match log2_range {
            Some(l) if pre_ext_len == max_pre_ext_len => l,
            _ => {
                w.bypass(0, 1);
                pre_ext_len + k
            }
        };
        suffix -= ((1 << pre_ext_len) - 1) << k;
        assert!(suffix >> escape_length == 0);
        w.bypass(suffix, escape_length);
    }

    /// Writes 4:4:4 (or, without `depths[1]`, 4:0:0) coding tree units of 16x16, whose transform
    /// blocks each have two or three levels, and returns what the parser reads. `blocks` gives them
    /// in coding order: at (1, 0) if there are three, (0, 1) and (0, 0).
    fn levels_through_parser<const N: usize>(
        depths: [Option<u32>; 2],
        extended: bool,
        persistent_rice: bool,
        aligned: bool,
        blocks: &[[i32; N]],
    ) -> Result<Vec<[i32; N]>, crate::Error> {
        use super::{Picture, Sink, TransformBlock, decode_slice_segment};
        use crate::contexts::{Contexts, ctx};
        use crate::nal::{NalHeader, NalUnit};
        use crate::params::ParameterSets;
        use crate::slice::SliceHeader;
        use crate::testutil::BitWriter;

        let luma_depth = depths[0].unwrap();
        let components = if depths[1].is_some() { 3 } else { 1 };
        let ctus = blocks.len() / components;
        let mut sps = BitWriter::default();
        sps.bits(0, 4).bits(0, 3).bit(true);
        crate::params::tests::ptl(&mut sps);
        sps.ue(0);
        if components == 3 {
            sps.ue(3).bit(false);
        } else {
            sps.ue(0);
        }
        sps.ue(16).ue(16 * ctus as u32).bit(false);
        sps.ue(luma_depth - 8)
            .ue(depths[1].unwrap_or(luma_depth) - 8)
            .ue(0);
        sps.bit(true).ue(0).ue(0).ue(0);
        sps.ue(1).ue(0).ue(0).ue(2).ue(0).ue(0); // CB 16, TB 4..16
        sps.bit(false).bit(false).bit(false).bit(false).ue(0);
        sps.bit(false).bit(false).bit(false).bit(false);
        sps.bit(true).bit(true).bits(0, 7); // range extension
        sps.bits(0, 4).bit(extended).bits(0, 2);
        sps.bit(persistent_rice).bit(aligned);
        let mut pps = BitWriter::default();
        pps.ue(0).ue(0).bit(false).bit(false).bits(0, 3);
        pps.bit(false).bit(false).ue(0).ue(0).se(0);
        pps.bit(false).bit(false).bit(false).se(0).se(0);
        pps.bits(0, 8).bit(false).bit(false).ue(0).bits(0, 2);
        let mut sets = ParameterSets::default();
        for (unit_type, rbsp) in [(33u8, sps.finish()), (34, pps.finish())] {
            let nal = [&[unit_type << 1, 1], &rbsp[..]].concat();
            sets.add(&NalUnit::parse(&nal)?)?;
        }
        let mut header = BitWriter::default();
        header.bit(true).bit(false).ue(0).ue(2).se(0);
        let nal = NalHeader::parse(&[19 << 1, 1])?;
        let header = SliceHeader::parse(&header.finish(), &nal, &sets, None)?;

        let mut w = CabacWriter::new();
        let mut models = Contexts::new(26);
        let mut stat_coeff = [0u32; 2];
        for (ctu, blocks) in blocks.chunks_exact(components).enumerate() {
            w.bin(&mut models[ctx::PART_MODE], true); // 2Nx2N
            w.bin(&mut models[ctx::PREV_INTRA_LUMA_PRED_FLAG], true);
            w.bypass(0, 1); // mpm_idx: planar
            if components == 3 {
                w.bin(&mut models[ctx::INTRA_CHROMA_PRED_MODE], false);
                w.bin(&mut models[ctx::CBF_CHROMA], true);
                w.bin(&mut models[ctx::CBF_CHROMA], true);
            }
            w.bin(&mut models[ctx::CBF_LUMA + 1], true);
            for (c, levels) in blocks.iter().enumerate() {
                let luma = c == 0;
                let chroma = |offset: usize| if luma { 0 } else { offset };
                let last = if luma { 6 } else { 15 };
                for (prefix, one) in [
                    (ctx::LAST_SIG_COEFF_X_PREFIX, N == 3),
                    (ctx::LAST_SIG_COEFF_Y_PREFIX, N == 2),
                ] {
                    w.bin(&mut models[prefix + last], one);
                    if one {
                        w.bin(&mut models[prefix + last], false);
                    }
                }
                if N == 3 {
                    w.bin(
                        &mut models[ctx::SIG_COEFF_FLAG + if luma { 22 } else { 40 }],
                        true,
                    );
                }
                w.bin(&mut models[ctx::SIG_COEFF_FLAG + chroma(27)], true);
                // All are above 1, and the first is above 2.
                let greater1 = ctx::COEFF_ABS_LEVEL_GREATER1_FLAG + chroma(16);
                for n in 0..N {
                    w.bin(&mut models[greater1 + usize::from(n == 0)], true);
                }
                w.bin(
                    &mut models[ctx::COEFF_ABS_LEVEL_GREATER2_FLAG + chroma(4)],
                    true,
                );
                if aligned {
                    w.align();
                }
                for level in levels {
                    w.bypass(u32::from(*level < 0), 1);
                }
                let log2_range = extended.then(|| 15.max(depths[usize::from(!luma)].unwrap() + 6));
                let stat = &mut stat_coeff[usize::from(luma)];
                let mut rice = if persistent_rice { *stat / 4 } else { 0 };
                let first = levels[0].unsigned_abs() - 3;
                write_remaining(&mut w, first, rice, log2_range);
                if first >= 3 << (*stat / 4) {
                    *stat += 1;
                } else if 2 * first < 1 << (*stat / 4) && *stat > 0 {
                    *stat -= 1;
                }
                for pair in levels.windows(2) {
                    let [last, level] = [pair[0], pair[1]].map(i32::unsigned_abs);
                    if last > 3 << rice && (rice < 4 || persistent_rice) {
                        rice += 1;
                    }
                    write_remaining(&mut w, level - 2, rice, log2_range);
                }
            }
            if ctu + 1 < ctus {
                w.go_on();
            }
        }

        struct Levels<const N: usize>(Vec<[i32; N]>);
        impl<const N: usize> Sink for Levels<N> {
            fn transform_block(&mut self, tb: &TransformBlock<'_>) {
                let at = |i: usize| tb.coeffs.map_or(0, |c| c[[0, 16, 1][i]]);
                self.0.push(std::array::from_fn(|i| at(N - 1 - i)));
            }
        }
        let (pps, sps) = sets.get(0)?;
        let mut levels = Levels(Vec::new());
        let data = w.stop(&[]);
        let mut pic = Picture::new(sps, pps);
        decode_slice_segment(&mut pic, &header, 26, &data, None, &mut levels)?;
        Ok(levels.0)
    }

    /// With `extended_precision_processing_flag`, large levels have a limited prefix (§9.3.3.12),
    /// which depends on the bit depth of the component.
    #[test]
    fn extended_precision_levels_are_read() {
        // Without the flag, the prefix has no such limit.
        let blocks = [[32767, -32768], [-32768, 32767], [3, 2], [-4, 30000]];
        let got = levels_through_parser([Some(16), None], false, false, false, &blocks);
        assert_eq!(got, Ok(blocks.to_vec()));
        for depths in [
            [Some(16), None],
            [Some(16), Some(16)],
            [Some(16), Some(8)],
            [Some(8), Some(16)],
            [Some(14), Some(13)],
            [Some(12), Some(10)],
        ] {
            let components = if depths[1].is_some() { 3 } else { 1 };
            // Around each power of two, up to the largest and smallest levels.
            let mut blocks = Vec::new();
            for i in 0..22 {
                for d in [0, 1, 2, 3] {
                    for c in 0..components {
                        let depth = depths[c.min(1)].unwrap();
                        let max = (1 << 15.max(depth + 6)) - 1;
                        let level = |i: u32| ((1 << i) + d).clamp(3, max);
                        let levels = [level(i), level(21 - i)];
                        blocks.push(match (d, i % 2) {
                            (0, _) => [-max - 1, max],
                            (_, 0) => [levels[0], -levels[1]],
                            _ => [-levels[0], levels[1]],
                        });
                    }
                }
            }
            for (persistent_rice, aligned) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let got = levels_through_parser(depths, true, persistent_rice, aligned, &blocks);
                assert!(
                    got.as_ref() == Ok(&blocks),
                    "{depths:?}, {persistent_rice}, {aligned}: {:?}",
                    got.map(|got| {
                        let wrong = got.into_iter().zip(blocks.iter().copied());
                        wrong.enumerate().find(|(_, (got, want))| got != want)
                    })
                );
            }
        }
    }

    /// Forged levels may be far too large: they are clamped, and none overflows.
    #[test]
    fn huge_levels_are_clamped() {
        let huge = [[1 << 30, -i32::MAX + 1, i32::MAX - 1]];
        let got = levels_through_parser([Some(16), None], false, false, false, &huge);
        assert_eq!(got, Ok(vec![[32767, -32768, 32767]]));
    }

    /// Whatever the bins, reading a level of any Rice parameter gives it, or an error.
    #[test]
    fn forged_remaining_levels_do_not_overflow() {
        use super::Parser;
        use crate::cabac::ArithmeticDecoder;

        // From long runs of ones to about as many zeros.
        let mut seed = 0x9E37_79B9_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let (mut levels, mut errors) = (0, 0);
        for round in 0..2000 {
            let data: Vec<u8> = (0..16)
                .map(|i| match (i, round % 3) {
                    (0, _) => 0xfe,
                    (_, 0) => 0xff,
                    (_, 1) => (next() | next() | next()) as u8,
                    _ => next() as u8,
                })
                .collect();
            let engine = ArithmeticDecoder::new(&data).unwrap();
            for rice in 0..40 {
                for limited in [None, Some(15), Some(18), Some(22)] {
                    let (_, level) =
                        Parser::coeff_abs_level_remaining(engine.clone(), rice, limited);
                    match level {
                        Ok(level) => {
                            assert!(level <= i32::MAX as u32 - 3);
                            levels += 1;
                        }
                        Err(_) => errors += 1,
                    }
                    if rice > 28 {
                        assert!(level.is_err());
                    }
                }
            }
        }
        assert!(levels > 0 && errors > 0);
    }

    /// The parameter sets and the first slice header of a 4:2:0 I picture of 64x48.
    fn small_picture() -> (crate::params::Sps, crate::params::Pps, super::SliceHeader) {
        use crate::nal::{NalHeader, NalUnit};
        use crate::testutil::BitWriter;

        let mut pps = BitWriter::default();
        pps.ue(0).ue(0).bits(0, 7).ue(0).ue(0).se(0).bits(0, 3);
        pps.se(0).se(0).bits(0, 6 + 4).ue(0).bits(0, 2);
        let mut sets = crate::params::ParameterSets::default();
        for (unit_type, rbsp) in [
            (33u8, crate::params::tests::small_sps()),
            (34, pps.finish()),
        ] {
            let nal = [&[unit_type << 1, 1], &rbsp[..]].concat();
            sets.add(&NalUnit::parse(&nal).unwrap()).unwrap();
        }
        let mut header = BitWriter::default();
        header.bit(true).bit(false).ue(0).ue(2).bits(0, 2).se(0);
        let nal = NalHeader::parse(&[19 << 1, 1]).unwrap();
        let header = super::SliceHeader::parse(&header.finish(), &nal, &sets, None).unwrap();
        let (pps, sps) = sets.get(0).unwrap();
        (sps.clone(), pps.clone(), header)
    }

    /// `value` as k-th order Exp-Golomb bypass bins (§9.3.3.5).
    fn write_exp_golomb(w: &mut CabacWriter, mut value: u32, mut k: u32) {
        while value >= 1 << k {
            w.bypass(1, 1);
            value -= 1 << k;
            k += 1;
        }
        w.bypass(0, 1);
        w.bypass(value, k);
    }

    /// `CuQpDeltaVal` goes from -(26 + QpBdOffset / 2) to 25 + QpBdOffset / 2 (§7.4.9.14), and
    /// values that do not fit in 32 bits with a sign are not taken for small ones.
    #[test]
    fn cu_qp_delta_stays_in_its_range() {
        use super::{Parser, Picture, Sink, TreeCtx};
        use crate::Error;
        use crate::contexts::{Contexts, ctx};

        struct NoopSink;
        impl Sink for NoopSink {}

        let (mut sps, mut pps, header) = small_picture();
        pps.diff_cu_qp_delta_depth = Some(0);
        let tree = TreeCtx {
            x_cu: 0,
            y_cu: 0,
            log2_cb: 3,
            part_nxn: false,
            luma_modes: [1; 4],
            chroma_modes: [1; 4],
            max_depth: 0,
            inter: false,
            inter_split: false,
        };
        for depth in [8, 9, 10, 12, 16] {
            sps.bit_depth_luma = depth;
            let half = 3 * (i64::from(depth) - 8);
            let small = (-60 - half..=60 + half).collect::<Vec<_>>();
            let large = [1 << 31, (1 << 31) + 1, (1 << 32) - 1, (1 << 31) - 1];
            for value in small.into_iter().chain(large).chain(large.map(|v| -v)) {
                let mut w = CabacWriter::new();
                let mut models = Contexts::new(26);
                let abs = value.unsigned_abs() as u32;
                for i in 0..abs.min(5) {
                    w.bin(&mut models[ctx::CU_QP_DELTA_ABS + usize::from(i > 0)], true);
                }
                if abs < 5 {
                    let first = usize::from(abs > 0);
                    w.bin(&mut models[ctx::CU_QP_DELTA_ABS + first], false);
                } else {
                    write_exp_golomb(&mut w, abs - 5, 0);
                }
                if abs > 0 {
                    w.bypass(u32::from(value < 0), 1);
                }
                let data = w.stop(&[]);
                let mut pic = Picture::new(&sps, &pps);
                let mut p = Parser::new(&mut pic, &header, 26, &data, None).unwrap();
                // What the residual then reads does not matter here.
                let read = p.transform_unit(
                    &tree,
                    0,
                    0,
                    0,
                    0,
                    3,
                    0,
                    true,
                    [false; 2],
                    [false; 2],
                    [false; 2],
                    [false; 2],
                    &mut NoopSink,
                );
                let refused = read == Err(Error::Invalid("CuQpDeltaVal out of range"));
                let valid = (-(26 + half)..=25 + half).contains(&value);
                assert_eq!(refused, !valid, "{value} at {depth} bits");
                if valid {
                    assert_eq!(i64::from(p.cu_qp_delta_val), value, "{depth} bits");
                }
            }
        }
    }

    /// A motion vector difference has 16 bits (§7.4.9.9). Only 32768, one too many, is let through:
    /// it wraps to the same vector as -32768.
    #[test]
    fn motion_vector_differences_stay_in_their_range() {
        use super::{Parser, Picture};
        use crate::contexts::{Contexts, ctx};

        let (sps, pps, header) = small_picture();
        let values = [0, 1, -1, 2, -3, 32766, 32767, -32767, -32768, 32769, -32769];
        let huge = [65536, -65535, i32::MAX, -i32::MAX];
        for x in values.into_iter().chain(huge) {
            for y in values.into_iter().chain(huge) {
                let mvd = [x, y];
                let mut w = CabacWriter::new();
                let mut models = Contexts::new(26);
                for v in mvd {
                    w.bin(&mut models[ctx::ABS_MVD_GREATER0_FLAG], v != 0);
                }
                for v in mvd.into_iter().filter(|v| *v != 0) {
                    w.bin(
                        &mut models[ctx::ABS_MVD_GREATER1_FLAG + 1],
                        v.unsigned_abs() > 1,
                    );
                }
                for v in mvd.into_iter().filter(|v| *v != 0) {
                    if v.unsigned_abs() > 1 {
                        write_exp_golomb(&mut w, v.unsigned_abs() - 2, 1);
                    }
                    w.bypass(u32::from(v < 0), 1);
                }
                let data = w.stop(&[]);
                let mut pic = Picture::new(&sps, &pps);
                let mut p = Parser::new(&mut pic, &header, 26, &data, None).unwrap();
                let valid = mvd.iter().all(|v| (-32768..=32767).contains(v));
                assert_eq!(p.mvd_coding().ok(), valid.then_some(mvd), "{mvd:?}");
            }
        }
    }

    /// Each list of a slice has at least as many pictures as the slice can refer to.
    #[test]
    fn short_reference_lists_are_refused() {
        use super::{Picture, Sink, SliceRefs, decode_slice_segment};
        use crate::Error;
        use crate::slice::SliceType;

        struct NoopSink;
        impl Sink for NoopSink {}

        let (sps, pps, mut header) = small_picture();
        header.num_ref_idx_l0_active_minus1 = 1;
        header.num_ref_idx_l1_active_minus1 = 2;
        for slice_type in [SliceType::P, SliceType::B] {
            header.slice_type = slice_type;
            for (len0, len1) in (0..5).flat_map(|a| (0..5).map(move |b| (a, b))) {
                let refs = SliceRefs {
                    poc: 1,
                    lists: [&[0; 5][..len0], &[0; 5][..len1]],
                    long_term: [&[false; 5][..len0], &[false; 5][..len1]],
                    col: None,
                    collocated_from_l0: true,
                    no_backward_pred: true,
                    pic_size: (64, 48),
                    log2_ctb: 5,
                };
                let mut pic = Picture::new(&sps, &pps);
                let read = decode_slice_segment(
                    &mut pic,
                    &header,
                    26,
                    &[0; 4],
                    Some(&refs),
                    &mut NoopSink,
                );
                let refused = read
                    == Err(Error::Invalid(
                        "reference list shorter than the active references",
                    ));
                let short = len0 < 2 || slice_type == SliceType::B && len1 < 3;
                assert_eq!(refused, short, "{slice_type:?} {len0} {len1}");
            }
        }
    }
}
