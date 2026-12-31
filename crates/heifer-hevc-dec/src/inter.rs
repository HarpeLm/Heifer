//! Inter prediction (H.265 §8.5.3): motion vector prediction (merge mode, AMVP, temporal
//! candidates) and fractional sample interpolation.
//!
//! The derivations here are pure: neighbouring motion comes through [`MotionSource`], which the
//! parser implements with the availability rules of §6.4.2, and the collocated picture through
//! [`SliceRefs`]. Only short-term reference pictures exist (long-term ones are rejected while
//! parsing the slice header), so every `LongTermRefPic()` test of the spec is false.

use std::sync::OnceLock;

use crate::filters::FilterInfo;
use crate::recon::{Frame, PlaneSample};

/// A motion vector, in quarter luma samples.
pub type Mv = [i16; 2];

/// Motion of a prediction block: a vector and a reference index per reference picture list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    /// `MvL0`, `MvL1`.
    pub mv: [Mv; 2],
    /// `RefIdxL0`, `RefIdxL1`; -1 when the list is not used (`PredFlagLX` = 0).
    pub ref_idx: [i8; 2],
}

impl Motion {
    /// No motion: an intra block, or a block not decoded yet.
    pub const NONE: Self = Self {
        mv: [[0; 2]; 2],
        ref_idx: [-1; 2],
    };

    /// Uni-prediction from `RefPicList0`.
    pub fn l0(mv: Mv, ref_idx: i8) -> Self {
        Self {
            mv: [mv, [0; 2]],
            ref_idx: [ref_idx, -1],
        }
    }

    /// `PredFlagLX`.
    pub fn uses(&self, list: usize) -> bool {
        self.ref_idx[list] >= 0
    }

    /// Whether any list is used, i.e. the block is inter predicted.
    pub fn is_inter(&self) -> bool {
        self.uses(0) || self.uses(1)
    }
}

/// `PartMode` of an inter coding unit (Table 7-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartMode {
    /// One prediction block.
    Part2Nx2N,
    /// Two blocks, top and bottom.
    Part2NxN,
    /// Two blocks, left and right.
    PartNx2N,
    /// Four blocks.
    PartNxN,
    /// Top quarter and bottom three quarters.
    Part2NxnU,
    /// Top three quarters and bottom quarter.
    Part2NxnD,
    /// Left quarter and right three quarters.
    PartnLx2N,
    /// Left three quarters and right quarter.
    PartnRx2N,
}

impl PartMode {
    /// The prediction blocks of a coding unit of size `n` at (`x`, `y`): position and size.
    pub fn blocks(self, x: u32, y: u32, n: u32) -> Vec<(u32, u32, u32, u32)> {
        self.parts(x, y, n).collect()
    }

    /// [`Self::blocks`], without memory of their own.
    pub(crate) fn parts(
        self,
        x: u32,
        y: u32,
        n: u32,
    ) -> impl Iterator<Item = (u32, u32, u32, u32)> {
        // Widths of the columns and heights of the rows.
        let (h, q) = (n / 2, n / 4);
        let (widths, heights) = match self {
            Self::Part2Nx2N => ([n, 0], [n, 0]),
            Self::Part2NxN => ([n, 0], [h, h]),
            Self::PartNx2N => ([h, h], [n, 0]),
            Self::PartNxN => ([h, h], [h, h]),
            Self::Part2NxnU => ([n, 0], [q, n - q]),
            Self::Part2NxnD => ([n, 0], [n - q, q]),
            Self::PartnLx2N => ([q, n - q], [n, 0]),
            Self::PartnRx2N => ([n - q, q], [n, 0]),
        };
        [(0, 0), (0, 1), (1, 0), (1, 1)]
            .into_iter()
            .map(move |(row, column): (usize, usize)| {
                let left = x + column as u32 * widths[0];
                let top = y + row as u32 * heights[0];
                (left, top, widths[column], heights[row])
            })
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
    }

    fn is_vertical_split(self) -> bool {
        matches!(self, Self::PartNx2N | Self::PartnLx2N | Self::PartnRx2N)
    }

    fn is_horizontal_split(self) -> bool {
        matches!(self, Self::Part2NxN | Self::Part2NxnU | Self::Part2NxnD)
    }
}

/// A prediction block and the coding block it belongs to, in luma samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PuGeom {
    /// Top-left of the coding block.
    pub x_cb: u32,
    /// Top-left of the coding block.
    pub y_cb: u32,
    /// Size of the coding block.
    pub n_cb: u32,
    /// Top-left of the prediction block.
    pub x: u32,
    /// Top-left of the prediction block.
    pub y: u32,
    /// Width of the prediction block.
    pub w: u32,
    /// Height of the prediction block.
    pub h: u32,
    /// `partIdx`.
    pub part_idx: u8,
    /// `PartMode` of the coding unit.
    pub part_mode: PartMode,
}

/// Motion of the neighbouring prediction blocks of the picture being decoded.
pub trait MotionSource {
    /// Motion of the prediction block covering luma position (`xn`, `yn`), or `None` when it
    /// is unavailable for the prediction block `g` (§6.4.2) or intra coded.
    fn neighbour(&self, g: &PuGeom, xn: i64, yn: i64) -> Option<Motion>;
}

/// Motion of a decoded picture, kept to serve as collocated picture (§8.5.3.2.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MotionField {
    w4: usize,
    /// One entry per 4×4 luma block.
    blocks: Vec<ColMotion>,
    /// In their place for a picture that others refer to while it is decoded: the blocks at each
    /// multiple of 16 samples, by lines of blocks, once they are decoded. A line without any motion
    /// is empty.
    lines: Vec<OnceLock<Vec<ColMotion>>>,
    /// `PicOrderCntVal` of the picture.
    pub poc: i32,
}

/// Motion of one 4×4 block of a collocated picture: the vectors, and the POC of the pictures
/// they point to (the reference lists of the collocated picture are gone by then).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColMotion {
    /// `MvL0`, `MvL1`.
    pub mv: [Mv; 2],
    /// POC of the reference picture of each list, `None` when the list is not used.
    pub ref_poc: [Option<i32>; 2],
    /// Whether the reference picture of each list was a long-term one.
    pub ref_lt: [bool; 2],
}

impl ColMotion {
    /// An intra block.
    pub const INTRA: Self = Self {
        mv: [[0; 2]; 2],
        ref_poc: [None; 2],
        ref_lt: [false; 2],
    };
}

impl MotionField {
    /// A field of intra blocks for a `width`×`height` picture.
    pub fn new(width: u32, height: u32, poc: i32) -> Self {
        let w4 = width.div_ceil(4) as usize;
        let h4 = height.div_ceil(4) as usize;
        Self {
            w4,
            blocks: vec![ColMotion::INTRA; w4 * h4],
            lines: Vec::new(),
            poc,
        }
    }

    /// The field of a picture of `height` lines, still to be decoded.
    pub(crate) fn by_lines(width: u32, height: u32, poc: i32) -> Self {
        Self {
            w4: width.div_ceil(4) as usize,
            blocks: Vec::new(),
            lines: (0..height.div_ceil(16)).map(|_| OnceLock::new()).collect(),
            poc,
        }
    }

    /// Whether the lines of blocks of the first `end` lines of samples are there.
    pub(crate) fn is_known(&self, end: u32) -> bool {
        let last = (end.div_ceil(16) as usize).min(self.lines.len());
        last.checked_sub(1)
            .is_none_or(|last| self.lines[last].get().is_some())
    }

    /// Adds the lines of blocks of the first `end` lines of samples but for the first `known` of
    /// them, from the motion of every 4×4 block, empty for a picture without any. Returns how many
    /// are there.
    pub(crate) fn add_lines(&self, known: usize, end: u32, info: &FilterInfo) -> usize {
        let last = (end.div_ceil(16) as usize).min(self.lines.len());
        for (at, line) in self.lines.iter().enumerate().take(last).skip(known) {
            let start = 4 * at * self.w4 - info.first_moved;
            let units = info.motion.get(start..).unwrap_or_default();
            let units = units.iter().take(self.w4).step_by(4);
            let _ = line.set(units.map(|m| m.collocated(self.poc)).collect());
        }
        last.max(known)
    }

    /// Sets the motion of a luma area.
    pub fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, m: ColMotion) {
        let h4 = self.blocks.len() / self.w4;
        let x4 = x as usize >> 2;
        let x4_end = ((x + w) as usize).div_ceil(4).min(self.w4);
        if x4 >= x4_end {
            return;
        }
        for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(h4) {
            let row = yy * self.w4;
            self.blocks[row + x4..row + x4_end].fill(m);
        }
    }

    /// A field from the motion of every 4×4 block, `w4` blocks per row.
    pub fn from_blocks(w4: usize, blocks: Vec<ColMotion>, poc: i32) -> Self {
        Self {
            w4,
            blocks,
            lines: Vec::new(),
            poc,
        }
    }

    /// Motion at luma position (`x`, `y`).
    pub fn at(&self, x: u32, y: u32) -> ColMotion {
        if !self.lines.is_empty() {
            let line = self.lines.get(y as usize >> 4).and_then(OnceLock::get);
            let block = line.and_then(|line| line.get(x as usize >> 4));
            return block.copied().unwrap_or(ColMotion::INTRA);
        }
        self.blocks
            .get((y as usize >> 2) * self.w4 + (x as usize >> 2))
            .copied()
            .unwrap_or(ColMotion::INTRA)
    }
}

/// Reference pictures of the slice being decoded, as needed by motion vector prediction.
#[derive(Debug, Clone, Copy)]
pub struct SliceRefs<'a> {
    /// `PicOrderCntVal` of the current picture.
    pub poc: i32,
    /// POC of each entry of `RefPicList0` and `RefPicList1`.
    pub lists: [&'a [i32]; 2],
    /// Whether each entry of the lists is a long-term reference picture.
    pub long_term: [&'a [bool]; 2],
    /// Motion of the collocated picture, when `slice_temporal_mvp_enabled_flag` is set.
    pub col: Option<&'a MotionField>,
    /// `collocated_from_l0_flag`.
    pub collocated_from_l0: bool,
    /// `NoBackwardPredFlag`: no reference picture follows the current one in output order.
    pub no_backward_pred: bool,
    /// Picture size in luma samples.
    pub pic_size: (u32, u32),
    /// `CtbLog2SizeY`.
    pub log2_ctb: u8,
}

impl SliceRefs<'_> {
    fn poc_of(&self, list: usize, ref_idx: i8) -> Option<i32> {
        usize::try_from(ref_idx)
            .ok()
            .and_then(|i| self.lists[list].get(i))
            .copied()
    }

    /// `LongTermRefPic()`: whether `RefPicListX[ref_idx]` is a long-term picture.
    fn is_long_term(&self, list: usize, ref_idx: i8) -> bool {
        usize::try_from(ref_idx)
            .ok()
            .and_then(|i| self.long_term[list].get(i))
            .copied()
            .unwrap_or(false)
    }
}

/// Scales a motion vector by the ratio of two POC distances (8-205 to 8-208).
fn scale(mv: Mv, td: i32, tb: i32) -> Mv {
    let td = td.clamp(-128, 127);
    let tb = tb.clamp(-128, 127);
    if td == 0 {
        return mv;
    }
    let tx = (16384 + (td.abs() >> 1)) / td;
    let factor = ((tb * tx + 32) >> 6).clamp(-4096, 4095);
    mv.map(|v| {
        let p = factor * i32::from(v);
        (p.signum() * ((p.abs() + 127) >> 8)).clamp(-32768, 32767) as i16
    })
}

/// Temporal luma motion vector prediction (§8.5.3.2.8): the vector of the collocated block,
/// scaled to point at `RefPicListX[ref_idx]`. A collocated vector is used only if it points
/// at a long-term picture exactly when the target is one; long-term vectors are not scaled.
pub fn temporal(refs: &SliceRefs<'_>, g: &PuGeom, ref_idx: i8, list: usize) -> Option<Mv> {
    let col = refs.col?;
    let target = refs.poc_of(list, ref_idx)?;
    let target_lt = refs.is_long_term(list, ref_idx);
    let (pw, ph) = refs.pic_size;
    let collocated = |x: u32, y: u32| -> Option<Mv> {
        let c = col.at((x >> 4) << 4, (y >> 4) << 4);
        let n = match c.ref_poc {
            [None, None] => return None,
            [None, Some(_)] => 1,
            [Some(_), None] => 0,
            [Some(_), Some(_)] if refs.no_backward_pred => list,
            [Some(_), Some(_)] => usize::from(refs.collocated_from_l0),
        };
        let (mv, ref_poc) = (c.mv[n], c.ref_poc[n]?);
        if c.ref_lt[n] != target_lt {
            return None;
        }
        // POCs wrap on forged streams; `scale` clamps the differences.
        let col_diff = col.poc.wrapping_sub(ref_poc);
        let curr_diff = refs.poc.wrapping_sub(target);
        Some(if target_lt || col_diff == curr_diff {
            mv
        } else {
            scale(mv, col_diff, curr_diff)
        })
    };
    let (xbr, ybr) = (g.x + g.w, g.y + g.h);
    if (g.y >> refs.log2_ctb) == (ybr >> refs.log2_ctb)
        && ybr < ph
        && xbr < pw
        && let Some(mv) = collocated(xbr, ybr)
    {
        return Some(mv);
    }
    collocated(g.x + (g.w >> 1), g.y + (g.h >> 1))
}

/// Merge mode (§8.5.3.2.2): the motion of candidate `merge_idx` of the merge candidate list.
///
/// `num_ref_idx` is the number of active entries of each reference list (0 for
/// `RefPicList1` in P slices).
pub fn merge(
    src: &impl MotionSource,
    refs: &SliceRefs<'_>,
    geom: &PuGeom,
    merge_idx: usize,
    max_num_merge_cand: usize,
    log2_par_mrg_level: u8,
    num_ref_idx: [usize; 2],
) -> Motion {
    let mut g = *geom;
    // Parallel merge level: all prediction blocks of an 8×8 coding unit share one list.
    if log2_par_mrg_level > 2 && g.n_cb == 8 {
        g = PuGeom {
            x: g.x_cb,
            y: g.y_cb,
            w: 8,
            h: 8,
            part_idx: 0,
            ..g
        };
    }
    let l = log2_par_mrg_level;
    let (x, y, w, h) = (
        i64::from(g.x),
        i64::from(g.y),
        i64::from(g.w),
        i64::from(g.h),
    );
    let same_region = |xn: i64, yn: i64| (x >> l) == (xn >> l) && (y >> l) == (yn >> l);
    let spatial = |xn: i64, yn: i64| {
        if same_region(xn, yn) {
            None
        } else {
            src.neighbour(&g, xn, yn)
        }
    };

    let is_b = num_ref_idx[1] > 0;
    // 8×4 and 4×8 blocks are not bi-predicted: their candidate keeps only RefPicList0
    // (8-161), using the size of the block itself, not of the shared 8×8 list.
    let restrict = |m: Motion| {
        if geom.w + geom.h == 12 && m.uses(0) && m.uses(1) {
            Motion {
                mv: [m.mv[0], [0; 2]],
                ref_idx: [m.ref_idx[0], -1],
            }
        } else {
            m
        }
    };
    let mut list = [Motion::NONE; 16];
    let mut list_len = 0usize;
    // The neighbours in the order of the list, up to the candidate asked for. Each is compared with
    // those it may duplicate as they are available, whether or not they were pruned themselves.
    let differs = |m: &Motion, other: Option<Motion>| other != Some(*m);
    macro_rules! add {
        ($candidate:expr) => {
            if let Some(m) = $candidate {
                if list_len == merge_idx {
                    return restrict(m);
                }
                list[list_len] = m;
                list_len += 1;
            }
        };
    }
    let a1 = if g.part_mode.is_vertical_split() && g.part_idx == 1 {
        None
    } else {
        spatial(x - 1, y + h - 1)
    };
    add!(a1);
    let b1 = if g.part_mode.is_horizontal_split() && g.part_idx == 1 {
        None
    } else {
        spatial(x + w - 1, y - 1)
    };
    add!(b1.filter(|m| differs(m, a1)));
    add!(spatial(x + w, y - 1).filter(|m| differs(m, b1)));
    add!(spatial(x - 1, y + h).filter(|m| differs(m, a1)));
    if list_len < 4 {
        add!(spatial(x - 1, y - 1).filter(|m| differs(m, a1) && differs(m, b1)));
    }
    // Temporal candidate, reference index 0 of each list (§8.5.3.2.2 step 4).
    let mut col = Motion::NONE;
    for l in 0..if is_b { 2 } else { 1 } {
        if let Some(mv) = temporal(refs, &g, 0, l) {
            col.mv[l] = mv;
            col.ref_idx[l] = 0;
        }
    }
    if col.is_inter() {
        list[list_len] = col;
        list_len += 1;
    }
    // Combined bi-predictive candidates (§8.5.3.2.4): L0 motion of one candidate with the L1
    // motion of another, in the order of Table 8-7.
    let num_orig = list_len;
    if is_b && num_orig > 1 && num_orig < max_num_merge_cand {
        const L0: [usize; 12] = [0, 1, 0, 2, 1, 2, 0, 3, 1, 3, 2, 3];
        const L1: [usize; 12] = [1, 0, 2, 0, 2, 1, 3, 0, 3, 1, 3, 2];
        for comb in 0..(num_orig * (num_orig - 1)).min(L0.len()) {
            let (c0, c1) = (list[L0[comb]], list[L1[comb]]);
            if c0.uses(0)
                && c1.uses(1)
                && (refs.poc_of(0, c0.ref_idx[0]) != refs.poc_of(1, c1.ref_idx[1])
                    || c0.mv[0] != c1.mv[1])
            {
                list[list_len] = Motion {
                    mv: [c0.mv[0], c1.mv[1]],
                    ref_idx: [c0.ref_idx[0], c1.ref_idx[1]],
                };
                list_len += 1;
                if list_len == max_num_merge_cand || list_len == list.len() {
                    break;
                }
            }
        }
    }
    if merge_idx < list_len {
        return restrict(list[merge_idx]);
    }
    // Zero candidates (§8.5.3.2.5), on both lists in B slices.
    let num_zero_ref = if is_b {
        num_ref_idx[0].min(num_ref_idx[1])
    } else {
        num_ref_idx[0]
    };
    let zero_idx = merge_idx - list_len;
    let r = if zero_idx < num_zero_ref { zero_idx } else { 0 } as i8;
    restrict(Motion {
        mv: [[0; 2]; 2],
        ref_idx: [r, if is_b { r } else { -1 }],
    })
}

/// Luma motion vector prediction (§8.5.3.2.6): the two candidates of `mvpListLX` for a
/// prediction block that refers to `RefPicListX[ref_idx]`.
pub fn amvp(
    src: &impl MotionSource,
    refs: &SliceRefs<'_>,
    g: &PuGeom,
    ref_idx: i8,
    list: usize,
) -> [Mv; 2] {
    let other = 1 - list;
    let Some(target) = refs.poc_of(list, ref_idx) else {
        return [[0; 2]; 2];
    };
    let (x, y, w, h) = (
        i64::from(g.x),
        i64::from(g.y),
        i64::from(g.w),
        i64::from(g.h),
    );
    // A vector of a neighbour that points at the target picture, from list X then list Y.
    let same_pic = |m: &Motion| {
        [list, other]
            .into_iter()
            .find(|&l| m.uses(l) && refs.poc_of(l, m.ref_idx[l]) == Some(target))
            .map(|l| m.mv[l])
    };
    // A vector of the neighbour pointing at a picture of the same kind (short- or long-term)
    // as the target, scaled to the target's distance when both are short-term.
    let target_lt = refs.is_long_term(list, ref_idx);
    let scaled = |m: &Motion| {
        [list, other]
            .into_iter()
            .find(|&l| m.uses(l) && refs.is_long_term(l, m.ref_idx[l]) == target_lt)
            .map(|l| {
                let poc = refs.poc_of(l, m.ref_idx[l]).unwrap_or(target);
                if target_lt || poc == target {
                    m.mv[l]
                } else {
                    scale(
                        m.mv[l],
                        refs.poc.wrapping_sub(poc),
                        refs.poc.wrapping_sub(target),
                    )
                }
            })
    };

    let a = [(x - 1, y + h), (x - 1, y + h - 1)].map(|(xn, yn)| src.neighbour(g, xn, yn));
    let is_scaled = a.iter().any(Option::is_some);
    let mut mv_a = a.iter().flatten().find_map(same_pic);
    if mv_a.is_none() {
        mv_a = a.iter().flatten().find_map(scaled);
    }

    let b = [(x + w, y - 1), (x + w - 1, y - 1), (x - 1, y - 1)]
        .map(|(xn, yn)| src.neighbour(g, xn, yn));
    let mut mv_b = b.iter().flatten().find_map(same_pic);
    if !is_scaled {
        if mv_a.is_none() {
            mv_a = mv_b;
        }
        mv_b = b.iter().flatten().find_map(scaled);
    }

    let mut candidates = [[0i16; 2]; 2];
    let mut count = 0usize;
    if let Some(a) = mv_a {
        candidates[0] = a;
        count = 1;
    }
    if let Some(b) = mv_b
        && mv_a != Some(b)
    {
        candidates[count] = b;
        count += 1;
    }
    if count < 2
        && let Some(col) = temporal(refs, g, ref_idx, list)
    {
        candidates[count] = col;
    }
    candidates
}

/// Luma interpolation filter coefficients `fL` (Table 8-11), by fractional position.
pub(crate) const LUMA_FILTER: [[i32; 8]; 4] = [
    [0, 0, 0, 64, 0, 0, 0, 0],
    [-1, 4, -10, 58, 17, -5, 1, 0],
    [-1, 4, -11, 40, 40, -11, 4, -1],
    [0, 1, -5, 17, 58, -10, 4, -1],
];

/// Chroma interpolation filter coefficients `fC` (Table 8-12), by fractional position.
pub(crate) const CHROMA_FILTER: [[i32; 4]; 8] = [
    [0, 64, 0, 0],
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

/// Where the samples of a block are in a reference plane, and what is asked of them.
#[derive(Clone, Copy)]
pub(crate) struct Fraction {
    /// Position between the samples, across and down.
    pub fx: usize,
    pub fy: usize,
    pub w: usize,
    pub h: usize,
    pub bit_depth: u8,
}

/// Predictions before they are weighted: 14-bit values, or more for samples of over 12 bits.
pub(crate) trait Prediction: Copy + Default {
    /// Interpolates a block (§8.5.3.3.3). `src` starts `TAPS / 2 - 1` samples left of the block
    /// and as many above, and has room for as much as the filters read. `rows` is of any content
    /// and holds the block and `TAPS` more rows.
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        src: &[T],
        stride: usize,
        fraction: Fraction,
        filters: &[[i32; TAPS]],
        rows: &mut [Self],
        out: &mut [Self],
    );

    /// Weights a row of one prediction or of two into samples (§8.5.3.3.4).
    fn weight<T: PlaneSample>(
        dst: &mut [T],
        predictions: [Option<&[Self]>; 2],
        weights: [Option<Weight>; 2],
        bit_depth: u8,
    );
}

/// What becomes of an interpolated block.
pub(crate) trait Goal {
    /// [`Prediction::interpolate`] to it.
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        &mut self,
        src: &[T],
        stride: usize,
        fraction: Fraction,
        filters: &[[i32; TAPS]],
    );
    /// The next rows go after `count` rows of `w` samples.
    fn skip(&mut self, count: usize, w: usize);
}

/// The block is kept, to be weighted afterwards.
pub(crate) struct Kept<'a, P> {
    pub rows: &'a mut [P],
    pub out: &'a mut [P],
}

impl<P: Prediction> Goal for Kept<'_, P> {
    #[inline]
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        &mut self,
        src: &[T],
        stride: usize,
        fraction: Fraction,
        filters: &[[i32; TAPS]],
    ) {
        P::interpolate(src, stride, fraction, filters, self.rows, self.out);
    }

    #[inline]
    fn skip(&mut self, count: usize, w: usize) {
        self.out = &mut std::mem::take(&mut self.out)[count * w..];
    }
}

/// The explicit weight of a prediction: weight, offset, and denominator as a power of two.
#[derive(Clone, Copy)]
pub(crate) struct Weight {
    pub weight: i32,
    pub offset: i32,
    pub log2_denom: u8,
}

impl Prediction for i32 {
    #[inline]
    fn interpolate<const TAPS: usize, T: PlaneSample>(
        src: &[T],
        stride: usize,
        Fraction {
            fx,
            fy,
            w,
            h,
            bit_depth,
        }: Fraction,
        filters: &[[i32; TAPS]],
        rows: &mut [i32],
        out: &mut [i32],
    ) {
        let shift1 = (i32::from(bit_depth) - 8).min(4);
        let shift3 = (14 - i32::from(bit_depth)).max(2);
        let b = TAPS / 2 - 1;
        let (cx, cy) = (&filters[fx], &filters[fy]);
        let row = |r: usize| &src[r * stride..][..w + TAPS - 1];
        let across = |r: usize, out: &mut [i32]| {
            let taps = std::array::from_fn(|t| &row(r)[t..t + w]);
            filter::<TAPS, _>(taps, T::to_i32, cx, shift1, out);
        };
        let out = out.chunks_exact_mut(w).take(h).enumerate();
        match (fx, fy) {
            (0, 0) => {
                for (y, out) in out {
                    for (o, &v) in out.iter_mut().zip(&row(y + b)[b..b + w]) {
                        *o = v.to_i32() << shift3;
                    }
                }
            }
            (_, 0) => out.for_each(|(y, out)| across(y + b, out)),
            (0, _) => {
                for (y, out) in out {
                    let taps = std::array::from_fn(|t| &row(y + t)[b..b + w]);
                    filter::<TAPS, _>(taps, T::to_i32, cy, shift1, out);
                }
            }
            _ => {
                // Across the rows that the vertical filter needs, then down.
                let rows = &mut rows[..(h + TAPS - 1) * w];
                for (r, row) in rows.chunks_exact_mut(w).enumerate() {
                    across(r, row);
                }
                for (y, out) in out {
                    let taps = std::array::from_fn(|t| &rows[(y + t) * w..][..w]);
                    filter::<TAPS, _>(taps, |v| v, cy, 6, out);
                }
            }
        }
    }

    fn weight<T: PlaneSample>(
        dst: &mut [T],
        predictions: [Option<&[i32]>; 2],
        weights: [Option<Weight>; 2],
        bit_depth: u8,
    ) {
        match (predictions, weights) {
            ([Some(p0), Some(p1)], [Some(w0), Some(w1)]) => {
                for ((o, &p0), &p1) in dst.iter_mut().zip(p0).zip(p1) {
                    *o = T::from_u16_sample(weight_explicit_bi(
                        [p0, p1],
                        bit_depth,
                        [w0.weight, w1.weight],
                        [w0.offset, w1.offset],
                        w0.log2_denom,
                    ));
                }
            }
            ([Some(p0), Some(p1)], _) => {
                for ((o, &p0), &p1) in dst.iter_mut().zip(p0).zip(p1) {
                    *o = T::from_u16_sample(weight_bi(p0, p1, bit_depth));
                }
            }
            ([Some(p), None], [w, _]) | ([None, Some(p)], [_, w]) => {
                for (o, &p) in dst.iter_mut().zip(p) {
                    *o = T::from_u16_sample(match w {
                        Some(w) => weight_explicit(p, bit_depth, w.weight, w.offset, w.log2_denom),
                        None => weight_uni(p, bit_depth),
                    });
                }
            }
            ([None, None], _) => {}
        }
    }
}

/// Filters `TAPS` rows into one, all the taps of a sample at once.
#[inline]
fn filter<const TAPS: usize, T: Copy>(
    rows: [&[T]; TAPS],
    to_i32: impl Fn(T) -> i32,
    taps: &[i32; TAPS],
    shift: i32,
    out: &mut [i32],
) {
    let rows = rows.map(|row| &row[..out.len()]);
    for (x, o) in out.iter_mut().enumerate() {
        let mut s = 0i32;
        for t in 0..TAPS {
            s += taps[t] * to_i32(rows[t][x]);
        }
        *o = s >> shift;
    }
}

/// The samples of a component of a reference picture.
pub(crate) trait Lines<T> {
    /// The samples from line `y` on, and how many of the `count` lines asked for follow each other in
    /// memory: all of them, or more than the filters read for a sample.
    fn from(&self, y: usize, count: usize, stride: usize) -> (&[T], usize);
    fn line(&self, y: usize, stride: usize) -> &[T];
}

impl<T> Lines<T> for &[T] {
    #[inline]
    fn from(&self, y: usize, count: usize, stride: usize) -> (&[T], usize) {
        (&self[y * stride..], count)
    }

    #[inline]
    fn line(&self, y: usize, stride: usize) -> &[T] {
        &self[y * stride..][..stride]
    }
}

/// Copies an area of a plane, whose samples outside it are those of its edges, as the spec does.
#[inline(never)]
fn clamped_area<T: PlaneSample>(
    plane: &impl Lines<T>,
    (stride, plane_h): (usize, usize),
    (x0, y0): (i64, i64),
    width: usize,
    area: &mut [T],
) {
    // The columns of the area before the plane, and those up to its end.
    let left = (-x0).clamp(0, width as i64) as usize;
    let right = (stride as i64 - x0).clamp(left as i64, width as i64) as usize;
    let inside = (x0 + left as i64).clamp(0, stride as i64) as usize;
    for (r, dst) in area.chunks_exact_mut(width).enumerate() {
        let line = plane.line(
            (y0 + r as i64).clamp(0, plane_h as i64 - 1) as usize,
            stride,
        );
        dst[..left].fill(line[0]);
        dst[left..right].copy_from_slice(&line[inside..][..right - left]);
        dst[right..].fill(line[stride - 1]);
    }
}

/// Fractional sample interpolation of one block (§8.5.3.3.3) into `out` (`w * h` values,
/// row-major).
///
/// `TAPS` is 8 for luma and 4 for chroma; (`xi`, `yi`) is the integer sample position of the
/// block in the reference plane.
fn interpolate<const TAPS: usize, T: PlaneSample>(
    plane: &impl Lines<T>,
    (stride, plane_h): (usize, usize),
    (xi, yi): (i64, i64),
    fraction: Fraction,
    filters: &[[i32; TAPS]],
    mut goal: impl Goal,
) {
    let before = (TAPS / 2 - 1) as i64;
    // The block and the filter margins. When they lie inside the plane (most blocks), the plane
    // is read in place.
    let (sw, sh) = (fraction.w + TAPS - 1, fraction.h + TAPS - 1);
    let (x0, y0) = (xi - before, yi - before);
    let inside = x0 >= 0 && y0 >= 0 && x0 as usize + sw <= stride && y0 as usize + sh <= plane_h;
    if inside {
        let mut fraction = fraction;
        let mut y = y0 as usize;
        loop {
            let left = fraction.h;
            let (src, lines) = plane.from(y, left + TAPS - 1, stride);
            fraction.h = lines - (TAPS - 1);
            goal.interpolate(&src[x0 as usize..], stride, fraction, filters);
            if fraction.h == left {
                break;
            }
            goal.skip(fraction.h, fraction.w);
            y += fraction.h;
            fraction.h = left - fraction.h;
        }
    } else {
        let (mut small, mut large);
        let area = if sw * sh <= 23 * 23 {
            small = [T::default(); 23 * 23];
            &mut small[..sw * sh]
        } else {
            large = vec![T::default(); sw * sh];
            &mut large[..]
        };
        clamped_area(plane, (stride, plane_h), (x0, y0), sw, area);
        goal.interpolate(area, sw, fraction, filters);
    }
}

/// Prediction samples of component `c` of a prediction block from one reference picture
/// (§8.5.3.3.3), at 14-bit intermediate precision. (`x`, `y`, `w`, `h`) is the block in
/// luma samples.
#[allow(clippy::too_many_arguments)]
pub fn predict_component(
    reference: &Frame,
    c: usize,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    mv: Mv,
    sub: (u32, u32),
    out: &mut [i32],
) {
    let size = (reference.widths[c] as usize, reference.heights[c] as usize);
    let bit_depth = reference.bit_depth[usize::from(c > 0)];
    let plane = &reference.planes[c];
    // Clearing the largest buffer costs more than the filters of a small block.
    let (mut small, mut large);
    let rows: &mut [i32] = if w * (h + 7) <= 16 * (16 + 7) {
        small = [0i32; 16 * (16 + 7)];
        &mut small
    } else {
        large = [0i32; ROWS];
        &mut large
    };
    let plane = &&plane[..];
    let goal = Kept { rows, out };
    predict_from_plane(plane, size, bit_depth, c, (x, y, w, h), mv, sub, goal);
}

/// Values that the rows of the largest block take between its two filters.
pub(crate) const ROWS: usize = 64 * (64 + 7);

/// [`predict_component`] from a plane of `stride` by `plane_h` samples, whose `goal` has rows of any
/// content, [`ROWS`] at most.
#[allow(clippy::too_many_arguments)] // those of the public function above
pub(crate) fn predict_from_plane<T: PlaneSample>(
    plane: &impl Lines<T>,
    size: (usize, usize),
    bit_depth: u8,
    c: usize,
    (x, y, w, h): (u32, u32, u32, u32),
    mv: Mv,
    (sw, sh): (u32, u32),
    goal: impl Goal,
) {
    let (at, (fx, fy)) = position(c, (x, y), mv, (sw, sh));
    let (sw, sh) = if c == 0 { (1, 1) } else { (sw, sh) };
    let fraction = Fraction {
        fx,
        fy,
        w: per(w, sw) as usize,
        h: per(h, sh) as usize,
        bit_depth,
    };
    if c == 0 {
        interpolate(plane, size, at, fraction, &LUMA_FILTER, goal);
    } else {
        interpolate(plane, size, at, fraction, &CHROMA_FILTER, goal);
    }
}

/// `luma` samples in chroma, one in `sub`, which is 1 or 2: each block would take many divisions.
#[inline(always)]
pub(crate) fn per(luma: u32, sub: u32) -> u32 {
    luma >> (sub >> 1)
}

/// The sample of component `c` that `mv` points at from the luma position (`x`, `y`), and how far
/// past it in quarters of a sample, or in eighths for chroma (8-228, 8-229).
fn position(
    c: usize,
    (x, y): (u32, u32),
    mv: Mv,
    (sw, sh): (u32, u32),
) -> ((i64, i64), (usize, usize)) {
    let (mx, my) = (i64::from(mv[0]), i64::from(mv[1]));
    if c == 0 {
        let at = (i64::from(x) + (mx >> 2), i64::from(y) + (my >> 2));
        return (at, ((mx & 3) as usize, (my & 3) as usize));
    }
    let (mx, my) = (mx << (2 - sw), my << (2 - sh));
    let at = (
        i64::from(per(x, sw)) + (mx >> 3),
        i64::from(per(y, sh)) + (my >> 3),
    );
    (at, ((mx & 7) as usize, (my & 7) as usize))
}

/// Default weighted sample prediction for one list (8-252): back to the sample bit depth.
pub fn weight_uni(pred: i32, bit_depth: u8) -> u16 {
    let shift = (14 - i32::from(bit_depth)).max(2);
    let offset = 1 << (shift - 1);
    ((pred + offset) >> shift).clamp(0, (1 << bit_depth) - 1) as u16
}

/// Explicit weighted sample prediction for one list (8-252): `weight` and `offset` (already
/// scaled to the bit depth) with denominator `2^log2_denom`.
pub fn weight_explicit(pred: i32, bit_depth: u8, weight: i32, offset: i32, log2_denom: u8) -> u16 {
    let log2_wd = i32::from(log2_denom) + (14 - i32::from(bit_depth)).max(2);
    let max = (1i64 << bit_depth) - 1;
    let v = ((i64::from(pred) * i64::from(weight) + (1i64 << (log2_wd - 1))) >> log2_wd)
        + i64::from(offset);
    v.clamp(0, max) as u16
}

/// Default weighted sample prediction of a bi-predicted block (8-264): the average of the
/// two predictions.
pub fn weight_bi(p0: i32, p1: i32, bit_depth: u8) -> u16 {
    let shift = (14 - i32::from(bit_depth)).max(2) + 1;
    ((p0 + p1 + (1 << (shift - 1))) >> shift).clamp(0, (1 << bit_depth) - 1) as u16
}

/// Explicit weighted sample prediction of a bi-predicted block (8-270): the two
/// predictions weighted, with the average of the two offsets.
pub fn weight_explicit_bi(
    pred: [i32; 2],
    bit_depth: u8,
    weight: [i32; 2],
    offset: [i32; 2],
    log2_denom: u8,
) -> u16 {
    let log2_wd = i32::from(log2_denom) + (14 - i32::from(bit_depth)).max(2);
    let max = (1i64 << bit_depth) - 1;
    let v = (i64::from(pred[0]) * i64::from(weight[0])
        + i64::from(pred[1]) * i64::from(weight[1])
        + (i64::from(offset[0] + offset[1] + 1) << log2_wd))
        >> (log2_wd + 1);
    v.clamp(0, max) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neighbours: A1 (left) uses L0, B1 (above) uses L1; the others are unavailable.
    struct TwoNeighbours;
    impl MotionSource for TwoNeighbours {
        fn neighbour(&self, g: &PuGeom, xn: i64, yn: i64) -> Option<Motion> {
            let (x, y) = (i64::from(g.x), i64::from(g.y));
            if xn == x - 1 && yn == y + i64::from(g.h) - 1 {
                Some(Motion::l0([4, 0], 0))
            } else if yn == y - 1 && xn == x + i64::from(g.w) - 1 {
                Some(Motion {
                    mv: [[0; 2], [-8, 2]],
                    ref_idx: [-1, 0],
                })
            } else {
                None
            }
        }
    }

    fn b_refs<'a>(l0: &'a [i32], l1: &'a [i32]) -> SliceRefs<'a> {
        SliceRefs {
            poc: 4,
            lists: [l0, l1],
            long_term: [&[], &[]],
            col: None,
            collocated_from_l0: true,
            no_backward_pred: false,
            pic_size: (64, 64),
            log2_ctb: 4,
        }
    }

    fn geom(w: u32, h: u32) -> PuGeom {
        PuGeom {
            x_cb: 16,
            y_cb: 16,
            n_cb: 16,
            x: 16,
            y: 16,
            w,
            h,
            part_idx: 0,
            part_mode: PartMode::Part2Nx2N,
        }
    }

    #[test]
    fn b_merge_list_combines_and_fills_with_zero_on_both_lists() {
        let (l0, l1) = ([0, 2], [8]);
        let refs = b_refs(&l0, &l1);
        let g = geom(16, 16);
        let m = |i| merge(&TwoNeighbours, &refs, &g, i, 5, 2, [2, 1]);
        assert_eq!(m(0), Motion::l0([4, 0], 0));
        assert_eq!(m(1).ref_idx, [-1, 0]);
        // A1's L0 motion with B1's L1 motion; the reverse pair has neither.
        assert_eq!(
            m(2),
            Motion {
                mv: [[4, 0], [-8, 2]],
                ref_idx: [0, 0],
            }
        );
        // Zero candidates: min(2, 1) = 1 reference index on both lists.
        let zero = Motion {
            mv: [[0; 2]; 2],
            ref_idx: [0, 0],
        };
        assert_eq!(m(3), zero);
        assert_eq!(m(4), zero);
    }

    #[test]
    fn small_blocks_are_not_bi_predicted() {
        let (l0, l1) = ([0], [8]);
        let refs = b_refs(&l0, &l1);
        let g = geom(8, 4);
        let m = merge(&TwoNeighbours, &refs, &g, 2, 5, 2, [1, 1]);
        assert_eq!(m, Motion::l0([4, 0], 0));
        let p = merge(
            &TwoNeighbours,
            &b_refs(&l0, &[]),
            &geom(8, 4),
            1,
            5,
            2,
            [1, 0],
        );
        assert_eq!(
            p.ref_idx,
            [-1, 0],
            "spatial candidates are copied as they are"
        );
    }

    #[test]
    fn bi_prediction_averages_and_weights() {
        // 8-bit samples at 14-bit precision: 100 << 6 and 103 << 6.
        let (p0, p1) = (100 << 6, 103 << 6);
        assert_eq!(weight_bi(p0, p1, 8), 102); // (100 + 103 + 1) / 2, rounded up
        assert_eq!(weight_bi(p0, p0, 8), 100);
        // Weights 1/1 with denominator 0 and no offset give the plain average.
        assert_eq!(weight_explicit_bi([p0, p1], 8, [1, 1], [0, 0], 0), 102);
        // Each weight is over 2^denom and the sum is halved: 6 and 2 over 4 blend 100 and
        // 200 as 3/4 and 1/4, plus the average of offsets 4 and 6.
        let p = [100 << 6, 200 << 6];
        assert_eq!(weight_explicit_bi(p, 8, [6, 2], [4, 6], 2), 130);
        assert_eq!(weight_bi(0, 0, 10), 0);
        assert_eq!(weight_bi(i32::from(u16::MAX), 1 << 14, 8), 255);
    }

    #[test]
    fn scaling_matches_the_spec_formula() {
        // Same distance: unchanged.
        assert_eq!(scale([8, -8], 2, 2), [8, -8]);
        // Twice the distance: doubled (with the spec's rounding).
        assert_eq!(scale([8, -8], 1, 2), [16, -16]);
        // Half the distance.
        assert_eq!(scale([9, -9], 2, 1), [4, -4]);
        // Opposite direction.
        assert_eq!(scale([4, 0], 1, -1), [-4, 0]);
    }

    #[test]
    fn partition_blocks_cover_the_coding_unit() {
        for mode in [
            PartMode::Part2Nx2N,
            PartMode::Part2NxN,
            PartMode::PartNx2N,
            PartMode::PartNxN,
            PartMode::Part2NxnU,
            PartMode::Part2NxnD,
            PartMode::PartnLx2N,
            PartMode::PartnRx2N,
        ] {
            let area: u32 = mode.blocks(16, 32, 16).iter().map(|b| b.2 * b.3).sum();
            assert_eq!(area, 256, "{mode:?}");
        }
        assert_eq!(
            PartMode::Part2NxnU.blocks(0, 0, 32),
            vec![(0, 0, 32, 8), (0, 8, 32, 24)]
        );
    }

    #[test]
    fn integer_vectors_copy_samples() {
        let frame = Frame {
            widths: [8, 4, 4],
            heights: [8, 4, 4],
            planes: [(0..64).collect(), vec![100; 16], vec![50; 16]],
            bit_depth: [8, 8],
            chroma_format: 1,
            full_range: false,
            matrix_coeffs: 2,
        };
        let mut out = vec![0; 4];
        predict_component(&frame, 0, 2, 2, 2, 2, [4, 4], (2, 2), &mut out);
        // Vector (1, 1) in whole samples: samples (3, 3), (4, 3), (3, 4), (4, 4).
        let got: Vec<u16> = out.iter().map(|&p| weight_uni(p, 8)).collect();
        assert_eq!(got, vec![27, 28, 35, 36]);
        // Outside the picture: clamped to the edge.
        predict_component(&frame, 0, 0, 0, 2, 2, [-64, -64], (2, 2), &mut out);
        let got: Vec<u16> = out.iter().map(|&p| weight_uni(p, 8)).collect();
        assert_eq!(got, vec![0, 0, 0, 0]);
        // A flat plane stays flat at any fraction.
        let mut c = vec![0; 1];
        predict_component(&frame, 1, 0, 0, 2, 2, [3, 5], (2, 2), &mut c);
        assert_eq!(weight_uni(c[0], 8), 100);
    }

    #[test]
    fn high_bit_depth_weighted_prediction_14_and_16_bit() {
        // For >12 bits, intermediate prediction stays 16/18-bit (`shift = max(14 - bd, 2) = 2`).
        for bd in [14u8, 16u8] {
            let max = (1u32 << bd) - 1;
            let mid = 1i32 << (bd - 1);
            assert_eq!(weight_uni(mid << 2, bd), mid as u16);
            assert_eq!(weight_bi(mid << 2, mid << 2, bd), mid as u16);
            // Large explicit weight must not overflow i32 (`(max << 2) * 200` exceeds i32 at 16-bit).
            let exp_u = weight_explicit(mid << 2, bd, 128, 100, 6);
            assert_eq!(exp_u, ((2 * mid + 100) as u32).min(max) as u16);
            let exp_bi = weight_explicit_bi([mid << 2, mid << 2], bd, [64, 64], [10, 10], 6);
            assert_eq!(exp_bi, ((mid + 10) as u32).min(max) as u16);
        }
    }
}
