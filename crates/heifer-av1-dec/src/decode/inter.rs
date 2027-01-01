//! The mode info of inter frames (§5.11.7, §5.11.19–5.11.32) and the motion vector prediction
//! processes (§7.10.2–7.10.4).

use super::*;

pub(super) const NONE: i8 = -1;
pub(super) const LAST_FRAME: i8 = 1;
const LAST2_FRAME: i8 = 2;
const LAST3_FRAME: i8 = 3;
const GOLDEN_FRAME: i8 = 4;
const BWDREF_FRAME: i8 = 5;
const ALTREF2_FRAME: i8 = 6;
const ALTREF_FRAME: i8 = 7;

pub(super) const NEARESTMV: u8 = 13;
const NEARMV: u8 = 14;
pub(super) const GLOBALMV: u8 = 15;
const NEWMV: u8 = 16;
const NEAREST_NEARESTMV: u8 = 17;
const NEAR_NEARMV: u8 = 18;
const NEAREST_NEWMV: u8 = 19;
const NEW_NEARESTMV: u8 = 20;
const NEAR_NEWMV: u8 = 21;
const NEW_NEARMV: u8 = 22;
pub(super) const GLOBAL_GLOBALMV: u8 = 23;
const NEW_NEWMV: u8 = 24;

pub(super) const SIMPLE: u8 = 0;
pub(super) const OBMC: u8 = 1;
pub(super) const LOCALWARP: u8 = 2;

pub(super) const COMPOUND_WEDGE: u8 = 0;
pub(super) const COMPOUND_DIFFWTD: u8 = 1;
pub(super) const COMPOUND_AVERAGE: u8 = 2;
pub(super) const COMPOUND_INTRA: u8 = 3;
pub(super) const COMPOUND_DISTANCE: u8 = 4;

pub(super) const TRANSLATION: u8 = 1;
const SEG_LVL_REF_FRAME: usize = 5;
const SEG_LVL_GLOBALMV: usize = 7;
const LEAST_SQUARES_SAMPLES_MAX: usize = 8;

/// The two motion vectors of a block (the second 0 without a compound), row then column from the low
/// bits: in one word, they are compared at once and never go through memory.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct MvPair(u64);

impl MvPair {
    /// Those of valid streams have 15 bits.
    #[inline(always)]
    fn new(mvs: [[i32; 2]; 2]) -> Self {
        let one = |[row, col]: [i32; 2]| u64::from(row as u16) | u64::from(col as u16) << 16;
        Self(one(mvs[0]) | one(mvs[1]) << 32)
    }

    /// A single motion vector (second vector is 0).
    #[inline(always)]
    fn one_i32([row, col]: [i32; 2]) -> Self {
        Self(u64::from(row as u16) | u64::from(col as u16) << 16)
    }

    /// A single motion vector from a unit's `[i16; 2]`.
    #[inline(always)]
    fn one_i16([row, col]: [i16; 2]) -> Self {
        Self(u64::from(row as u16) | u64::from(col as u16) << 16)
    }

    /// Those of a unit.
    #[inline(always)]
    fn of(unit: &Unit) -> Self {
        let [[a, b], [c, d]] = unit.mvs.map(|mv| mv.map(|v| u64::from(v as u16)));
        Self(a | b << 16 | c << 32 | d << 48)
    }

    #[inline(always)]
    fn get(self, list: usize) -> [i32; 2] {
        let mv = (self.0 >> (32 * list)) as u32;
        [i32::from(mv as i16), (mv as i32) >> 16]
    }

    /// The one of these components.
    #[inline(always)]
    fn pack(v: [i32; 4]) -> Self {
        let [a, b, c, d] = v.map(|v| u64::from(v as u16));
        Self(a | b << 16 | c << 32 | d << 48)
    }

    /// Clamps only the first motion vector (used for single-reference stacks).
    #[inline(always)]
    fn clamp_one(self, min: [i32; 2], max: [i32; 2]) -> Self {
        let r = i32::from(self.0 as i16).max(min[0]).min(max[0]);
        let c = i32::from((self.0 >> 16) as i16).max(min[1]).min(max[1]);
        Self::one_i32([r, c])
    }

    /// `f` of the four components, given with their positions: at once, as they are a vector.
    #[inline(always)]
    fn map(self, f: impl Fn(usize, i32) -> i32) -> Self {
        let v: [i16; 4] = std::array::from_fn(|k| (self.0 >> (16 * k)) as i16);
        Self::pack(std::array::from_fn(|k| f(k, i32::from(v[k]))))
    }
}

/// `RefStackMv`, `WeightStack`, `NumMvFound` and what the find MV stack process leaves for the
/// syntax elements that follow.
#[derive(Default)]
pub(super) struct MvStack {
    mvs: [MvPair; MAX_REF_MV_STACK_SIZE],
    weights: [u32; MAX_REF_MV_STACK_SIZE],
    count: usize,
    found_match: bool,
    new_mv_count: u32,
    global_mvs: [[i32; 2]; 2],
    zero_mv_ctx: usize,
    new_mv_ctx: usize,
    ref_mv_ctx: usize,
}

impl MvStack {
    /// The sorting process (§7.10.2.11): a stable sort by decreasing weight.
    fn sort(&mut self, start: usize, mut end: usize) {
        while end > start {
            let mut new_end = start;
            for i in start + 1..end {
                if self.weights[i - 1] < self.weights[i] {
                    self.weights.swap(i - 1, i);
                    self.mvs.swap(i - 1, i);
                    new_end = i;
                }
            }
            end = new_end;
        }
    }

    /// `DrlCtxStack[ idx ]`, where another entry follows.
    fn drl_ctx(&self, idx: usize) -> usize {
        let near = [idx, idx + 1].map(|i| self.weights[i] >= REF_CAT_LEVEL);
        match near {
            [true, false] => 1,
            [true, true] => 0,
            [false, _] => 2,
        }
    }

    /// Adds `mvs` with `weight`, or adds the weight to an equal entry.
    #[inline(always)]
    fn add(&mut self, mvs: MvPair, weight: u32) {
        let n = self.count;
        for (entry, sum) in self.mvs.iter().zip(&mut self.weights).take(n) {
            if *entry == mvs {
                *sum += weight;
                return;
            }
        }
        if n < MAX_REF_MV_STACK_SIZE {
            self.mvs[n] = mvs;
            self.weights[n] = weight;
            self.count = n + 1;
        }
    }
}

/// Temporal samples in a row with the same motion vector, which is then projected and looked up in
/// the stack once.
#[derive(Default)]
struct TemporalSamples {
    /// From each reference of the block to the frame, at most 31.
    distances: [i32; 2],
    /// `0` before the first sample only.
    sample: FieldMv,
    mvs: MvPair,
    weight: u32,
}

impl TemporalSamples {
    fn add_to(&self, s: &mut MvStack) {
        if self.weight > 0 {
            s.add(self.mvs, self.weight);
        }
    }
}

#[inline(always)]
pub(super) fn has_newmv(mode: u8) -> bool {
    matches!(
        mode,
        NEWMV | NEW_NEWMV | NEAR_NEWMV | NEW_NEARMV | NEAREST_NEWMV | NEW_NEARESTMV
    )
}

fn check_backward(r: i8) -> bool {
    (BWDREF_FRAME..=ALTREF_FRAME).contains(&r)
}

fn is_samedir_ref_pair(a: i8, b: i8) -> bool {
    (a >= BWDREF_FRAME) == (b >= BWDREF_FRAME)
}

fn ref_count_ctx(a: u8, b: u8) -> usize {
    match a.cmp(&b) {
        std::cmp::Ordering::Less => 0,
        std::cmp::Ordering::Equal => 1,
        std::cmp::Ordering::Greater => 2,
    }
}

impl<S: super::Sample> TileDecoder<'_, S> {
    fn gm_type(&self, r: i8) -> u8 {
        if r > INTRA_FRAME {
            self.f.fh.gm_types[r as usize]
        } else {
            0
        }
    }

    /// `inter_frame_mode_info()`.
    pub(super) fn inter_frame_mode_info(&mut self) -> Result<(), Error> {
        let (row, col) = (self.b.row, self.b.col);
        self.b.left_ref = if self.b.avail_l {
            self.f.units[self.f.mi(row, col - 1)].refs
        } else {
            [INTRA_FRAME, NONE]
        };
        self.b.above_ref = if self.b.avail_u {
            self.f.units[self.f.mi(row - 1, col)].refs
        } else {
            [INTRA_FRAME, NONE]
        };
        self.inter_segment_id(true)?;
        self.read_skip_mode()?;
        if self.b.skip_mode {
            self.b.skip = true;
        } else {
            self.read_skip()?;
        }
        if !self.f.fh.segmentation.seg_id_pre_skip {
            self.inter_segment_id(false)?;
        }
        self.b.lossless = self.f.fh.lossless[self.b.segment_id];
        self.read_cdef()?;
        self.read_delta_qindex()?;
        self.read_delta_lf()?;
        self.read_deltas = false;
        self.read_is_inter()?;
        if self.b.is_inter {
            self.inter_block_mode_info()
        } else {
            // intra_block_mode_info()
            let ctx = usize::from(SIZE_GROUP[self.b.size]);
            let y_mode = self.sym(|c| &mut c.y_mode[ctx])? as u8;
            self.intra_modes(y_mode)
        }
    }

    /// `inter_segment_id( preSkip )`.
    fn inter_segment_id(&mut self, pre_skip: bool) -> Result<(), Error> {
        let seg = &self.f.fh.segmentation;
        if !seg.enabled {
            self.b.segment_id = 0;
            return Ok(());
        }
        let predicted = self.predicted_segment_id();
        if !seg.update_map {
            self.b.segment_id = predicted;
            return Ok(());
        }
        if pre_skip && !seg.seg_id_pre_skip {
            self.b.segment_id = 0;
            return Ok(());
        }
        if !pre_skip && self.b.skip {
            self.set_seg_pred_context(0);
            return self.read_segment_id();
        }
        if seg.temporal_update {
            let ctx = ((self.left_seg_pred >> (self.b.row & 31)) & 1) as usize
                + usize::from(self.above_seg_pred[self.b.col]);
            let flag = self.sym(|c| &mut c.segment_id_predicted[ctx])? as u8;
            if flag == 1 {
                self.b.segment_id = predicted;
            } else {
                self.read_segment_id()?;
            }
            self.set_seg_pred_context(flag);
            Ok(())
        } else {
            self.read_segment_id()
        }
    }

    fn set_seg_pred_context(&mut self, flag: u8) {
        if self.above_seg_pred.is_empty() {
            return;
        }
        let b = &self.b;
        predict::fill(&mut self.above_seg_pred[b.col..b.col + b.bw4], flag);
        set_bits(&mut self.left_seg_pred, b.row & 31, b.bh4, flag != 0);
    }

    /// `get_segment_id()`: the smallest segment of the previous map under the block.
    fn predicted_segment_id(&self) -> usize {
        let b = &self.b;
        if self.f.prev_segment_ids.is_empty() {
            return 0;
        }
        let x_mis = (self.f.mi_cols - b.col).min(b.bw4);
        let y_mis = (self.f.mi_rows - b.row).min(b.bh4);
        let mut seg = 7;
        for y in 0..y_mis {
            for x in 0..x_mis {
                // PrevSegmentIds covers the whole frame, even in the state of one tile.
                let stride = self.f.mi_cols.next_multiple_of(32);
                seg = seg.min(self.f.prev_segment_ids[(b.row + y) * stride + b.col + x]);
            }
        }
        usize::from(seg)
    }

    /// `read_skip_mode()`.
    fn read_skip_mode(&mut self) -> Result<(), Error> {
        let seg = self.b.segment_id;
        if self.seg_feature_active(seg, SEG_LVL_SKIP)
            || self.seg_feature_active(seg, SEG_LVL_REF_FRAME)
            || self.seg_feature_active(seg, SEG_LVL_GLOBALMV)
            || self.f.fh.skip_mode_frames.is_none()
            || self.b.bw4 < 2
            || self.b.bh4 < 2
        {
            self.b.skip_mode = false;
            return Ok(());
        }
        let mut ctx = 0;
        if self.b.avail_u {
            ctx += usize::from(self.above_skip_mode[self.b.col]);
        }
        if self.b.avail_l {
            ctx += ((self.left_skip_mode >> (self.b.row & 31)) & 1) as usize;
        }
        self.b.skip_mode = self.sym(|c| &mut c.skip_mode[ctx])? == 1;
        Ok(())
    }

    /// `read_is_inter()`.
    fn read_is_inter(&mut self) -> Result<(), Error> {
        let seg = self.b.segment_id;
        self.b.is_inter = if self.b.skip_mode {
            true
        } else if self.seg_feature_active(seg, SEG_LVL_REF_FRAME) {
            self.f.fh.segmentation.feature_data[seg][SEG_LVL_REF_FRAME] != 0
        } else if self.seg_feature_active(seg, SEG_LVL_GLOBALMV) {
            true
        } else {
            let b = &self.b;
            let left_intra = b.left_ref[0] <= INTRA_FRAME;
            let above_intra = b.above_ref[0] <= INTRA_FRAME;
            let ctx = match (b.avail_u, b.avail_l) {
                (true, true) if left_intra && above_intra => 3,
                (true, true) => usize::from(left_intra || above_intra),
                (true, false) => 2 * usize::from(above_intra),
                (false, true) => 2 * usize::from(left_intra),
                (false, false) => 0,
            };
            self.sym(|c| &mut c.is_inter[ctx])? == 1
        };
        Ok(())
    }

    /// `inter_block_mode_info()`.
    fn inter_block_mode_info(&mut self) -> Result<(), Error> {
        self.read_ref_frames()?;
        let compound = self.b.ref_frame[1] > INTRA_FRAME;
        self.find_mv_stack(compound);
        let seg = self.b.segment_id;
        let s = &self.stack;
        let (new_ctx, zero_ctx, ref_ctx) = (s.new_mv_ctx, s.zero_mv_ctx, s.ref_mv_ctx);
        self.b.y_mode = if self.b.skip_mode {
            NEAREST_NEARESTMV
        } else if self.seg_feature_active(seg, SEG_LVL_SKIP)
            || self.seg_feature_active(seg, SEG_LVL_GLOBALMV)
        {
            GLOBALMV
        } else if compound {
            let ctx = usize::from(COMPOUND_MODE_CTX_MAP[ref_ctx >> 1][new_ctx.min(4)]);
            NEAREST_NEARESTMV + self.sym(|c| &mut c.compound_mode[ctx])? as u8
        } else if self.sym(|c| &mut c.new_mv[new_ctx])? == 0 {
            NEWMV
        } else if self.sym(|c| &mut c.zero_mv[zero_ctx])? == 0 {
            GLOBALMV
        } else if self.sym(|c| &mut c.ref_mv[ref_ctx])? == 0 {
            NEARESTMV
        } else {
            NEARMV
        };
        let y_mode = self.b.y_mode;
        let has_nearmv = matches!(y_mode, NEARMV | NEAR_NEARMV | NEAR_NEWMV | NEW_NEARMV);
        let range = if y_mode == NEWMV || y_mode == NEW_NEWMV {
            0..2
        } else if has_nearmv {
            1..3
        } else {
            0..0
        };
        self.b.ref_mv_idx = range.start;
        for idx in range {
            if self.stack.count > idx + 1 {
                let ctx = self.stack.drl_ctx(idx);
                if self.sym(|c| &mut c.drl_mode[ctx])? == 0 {
                    self.b.ref_mv_idx = idx;
                    break;
                }
                self.b.ref_mv_idx = idx + 1;
            }
        }
        self.assign_mv(compound)?;
        self.read_interintra_mode(compound)?;
        self.read_motion_mode(compound)?;
        self.read_compound_type(compound)?;
        let fh = self.f.fh;
        if fh.interpolation_filter == SWITCHABLE {
            let dual = self.f.seq.enable_dual_filter;
            for dir in 0..1 + usize::from(dual) {
                self.b.interp_filter[dir] = if self.needs_interp_filter() {
                    let ctx = self.interp_filter_ctx(dir);
                    self.sym(|c| &mut c.interp_filter[ctx])? as u8
                } else {
                    0 // EIGHTTAP
                };
            }
            if !dual {
                self.b.interp_filter[1] = self.b.interp_filter[0];
            }
        } else {
            self.b.interp_filter = [fh.interpolation_filter; 2];
        }
        Ok(())
    }

    fn needs_interp_filter(&self) -> bool {
        let b = &self.b;
        let large = b.bw4.min(b.bh4) >= 2;
        if b.skip_mode || b.motion_mode == LOCALWARP {
            false
        } else if large && b.y_mode == GLOBALMV {
            self.gm_type(b.ref_frame[0]) == TRANSLATION
        } else if large && b.y_mode == GLOBAL_GLOBALMV {
            self.gm_type(b.ref_frame[0]) == TRANSLATION
                || self.gm_type(b.ref_frame[1]) == TRANSLATION
        } else {
            true
        }
    }

    fn interp_filter_ctx(&self, dir: usize) -> usize {
        let b = &self.b;
        let mut ctx = ((dir & 1) * 2 + usize::from(b.ref_frame[1] > INTRA_FRAME)) * 4;
        let neighbour = |r: usize, c: usize| {
            let i = self.f.mi(r, c);
            if self.f.units[i].refs.contains(&b.ref_frame[0]) {
                usize::from(self.f.units[i].filters[dir])
            } else {
                3
            }
        };
        let left = if b.avail_l {
            neighbour(b.row, b.col - 1)
        } else {
            3
        };
        let above = if b.avail_u {
            neighbour(b.row - 1, b.col)
        } else {
            3
        };
        ctx += if left == above {
            left
        } else if left == 3 {
            above
        } else if above == 3 {
            left
        } else {
            3
        };
        ctx
    }

    /// `count_refs()` of each frame.
    fn count_refs(&self) -> [u8; 8] {
        let b = &self.b;
        // A byte per frame, added without going through memory.
        let mut counts = 0u64;
        for (avail, refs) in [(b.avail_u, b.above_ref), (b.avail_l, b.left_ref)] {
            for r in refs {
                // Those of no frame count for `INTRA_FRAME`, which no context looks at.
                counts += u64::from(avail) << (8 * (r.max(0) & 7));
            }
        }
        counts.to_le_bytes()
    }

    /// `read_ref_frames()`.
    fn read_ref_frames(&mut self) -> Result<(), Error> {
        let seg = self.b.segment_id;
        if self.b.skip_mode {
            let frames = self.f.fh.skip_mode_frames.unwrap_or_default();
            self.b.ref_frame = frames.map(|f| f as i8);
            return Ok(());
        }
        if self.seg_feature_active(seg, SEG_LVL_REF_FRAME) {
            let data = self.f.fh.segmentation.feature_data[seg][SEG_LVL_REF_FRAME];
            self.b.ref_frame = [data as i8, NONE];
            return Ok(());
        }
        if self.seg_feature_active(seg, SEG_LVL_SKIP)
            || self.seg_feature_active(seg, SEG_LVL_GLOBALMV)
        {
            self.b.ref_frame = [LAST_FRAME, NONE];
            return Ok(());
        }
        let compound = self.f.fh.reference_select && self.b.bw4.min(self.b.bh4) >= 2 && {
            let ctx = self.comp_mode_ctx();
            self.sym(|c| &mut c.comp_mode[ctx])? == 1
        };
        // The bits of comp_ref, single_ref_p1… (`cdf` picks the CDF from its context).
        let [_, l, l2, l3, g, b, a2, a] = self.count_refs();
        let ctx_l12_l3g = ref_count_ctx(l + l2, l3 + g);
        let ctx_l_l2 = ref_count_ctx(l, l2);
        let ctx_l3_g = ref_count_ctx(l3, g);
        let ctx_b_a2_a = ref_count_ctx(b + a2, a);
        let ctx_b_a2 = ref_count_ctx(b, a2);
        let ctx_fwd_bwd = ref_count_ctx(l + l2 + l3 + g, b + a2 + a);
        self.b.ref_frame = if compound {
            let ctx = self.comp_ref_type_ctx();
            if self.sym(|c| &mut c.comp_ref_type[ctx])? == 0 {
                // UNIDIR_COMP_REFERENCE
                if self.sym(|c| &mut c.uni_comp_ref[ctx_fwd_bwd][0])? == 1 {
                    [BWDREF_FRAME, ALTREF_FRAME]
                } else {
                    let ctx = ref_count_ctx(l2, l3 + g);
                    if self.sym(|c| &mut c.uni_comp_ref[ctx][1])? == 1 {
                        if self.sym(|c| &mut c.uni_comp_ref[ctx_l3_g][2])? == 1 {
                            [LAST_FRAME, GOLDEN_FRAME]
                        } else {
                            [LAST_FRAME, LAST3_FRAME]
                        }
                    } else {
                        [LAST_FRAME, LAST2_FRAME]
                    }
                }
            } else {
                let first = if self.sym(|c| &mut c.comp_ref[ctx_l12_l3g][0])? == 0 {
                    if self.sym(|c| &mut c.comp_ref[ctx_l_l2][1])? == 1 {
                        LAST2_FRAME
                    } else {
                        LAST_FRAME
                    }
                } else if self.sym(|c| &mut c.comp_ref[ctx_l3_g][2])? == 1 {
                    GOLDEN_FRAME
                } else {
                    LAST3_FRAME
                };
                let second = if self.sym(|c| &mut c.comp_bwd_ref[ctx_b_a2_a][0])? == 0 {
                    if self.sym(|c| &mut c.comp_bwd_ref[ctx_b_a2][1])? == 1 {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    }
                } else {
                    ALTREF_FRAME
                };
                [first, second]
            }
        } else {
            let single = |s: &mut Self, ctx: usize, n: usize| -> Result<bool, Error> {
                Ok(s.sym(|c| &mut c.single_ref[ctx][n])? == 1)
            };
            let r = if single(self, ctx_fwd_bwd, 0)? {
                if !single(self, ctx_b_a2_a, 1)? {
                    if single(self, ctx_b_a2, 5)? {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    }
                } else {
                    ALTREF_FRAME
                }
            } else if single(self, ctx_l12_l3g, 2)? {
                if single(self, ctx_l3_g, 4)? {
                    GOLDEN_FRAME
                } else {
                    LAST3_FRAME
                }
            } else if single(self, ctx_l_l2, 3)? {
                LAST2_FRAME
            } else {
                LAST_FRAME
            };
            [r, NONE]
        };
        Ok(())
    }

    fn comp_mode_ctx(&self) -> usize {
        let b = &self.b;
        let (above, left) = (b.above_ref, b.left_ref);
        let (above_single, left_single) = (above[1] <= INTRA_FRAME, left[1] <= INTRA_FRAME);
        let (above_intra, left_intra) = (above[0] <= INTRA_FRAME, left[0] <= INTRA_FRAME);
        match (b.avail_u, b.avail_l) {
            (true, true) => {
                if above_single && left_single {
                    usize::from(check_backward(above[0]) ^ check_backward(left[0]))
                } else if above_single {
                    2 + usize::from(check_backward(above[0]) || above_intra)
                } else if left_single {
                    2 + usize::from(check_backward(left[0]) || left_intra)
                } else {
                    4
                }
            }
            (true, false) if above_single => usize::from(check_backward(above[0])),
            (false, true) if left_single => usize::from(check_backward(left[0])),
            (true, false) | (false, true) => 3,
            (false, false) => 1,
        }
    }

    fn comp_ref_type_ctx(&self) -> usize {
        let b = &self.b;
        let ([above0, above1], [left0, left1]) = (b.above_ref, b.left_ref);
        let (above_intra, left_intra) = (above0 <= INTRA_FRAME, left0 <= INTRA_FRAME);
        let above_comp = b.avail_u && !above_intra && above1 > INTRA_FRAME;
        let left_comp = b.avail_l && !left_intra && left1 > INTRA_FRAME;
        let above_uni = above_comp && is_samedir_ref_pair(above0, above1);
        let left_uni = left_comp && is_samedir_ref_pair(left0, left1);
        if b.avail_u && !above_intra && b.avail_l && !left_intra {
            let samedir = usize::from(is_samedir_ref_pair(above0, left0));
            if !above_comp && !left_comp {
                1 + 2 * samedir
            } else if !above_comp {
                if left_uni { 3 + samedir } else { 1 }
            } else if !left_comp {
                if above_uni { 3 + samedir } else { 1 }
            } else if !above_uni && !left_uni {
                0
            } else if !above_uni || !left_uni {
                2
            } else {
                3 + usize::from((above0 == BWDREF_FRAME) == (left0 == BWDREF_FRAME))
            }
        } else if b.avail_u && b.avail_l {
            if above_comp {
                1 + 2 * usize::from(above_uni)
            } else if left_comp {
                1 + 2 * usize::from(left_uni)
            } else {
                2
            }
        } else if above_comp {
            4 * usize::from(above_uni)
        } else if left_comp {
            4 * usize::from(left_uni)
        } else {
            2
        }
    }

    /// `get_mode( refList )`.
    fn get_mode(&self, list: usize) -> u8 {
        let y = self.b.y_mode;
        if list == 0 {
            match y {
                _ if y < NEAREST_NEARESTMV => y,
                NEW_NEWMV | NEW_NEARESTMV | NEW_NEARMV => NEWMV,
                NEAREST_NEARESTMV | NEAREST_NEWMV => NEARESTMV,
                NEAR_NEARMV | NEAR_NEWMV => NEARMV,
                _ => GLOBALMV,
            }
        } else {
            match y {
                NEW_NEWMV | NEAREST_NEWMV | NEAR_NEWMV => NEWMV,
                NEAREST_NEARESTMV | NEW_NEARESTMV => NEARESTMV,
                NEAR_NEARMV | NEW_NEARMV => NEARMV,
                _ => GLOBALMV,
            }
        }
    }

    /// `assign_mv( isCompound )` of an inter frame's block.
    fn assign_mv(&mut self, compound: bool) -> Result<(), Error> {
        for i in 0..1 + usize::from(compound) {
            let mode = self.get_mode(i);
            let s = &self.stack;
            let pred = if mode == GLOBALMV {
                s.global_mvs[i]
            } else {
                let pos = if mode == NEARESTMV || (mode == NEWMV && s.count <= 1) {
                    0
                } else {
                    self.b.ref_mv_idx
                };
                s.mvs[pos].get(i)
            };
            self.b.mv[i] = if mode == NEWMV {
                let diff = self.read_mv(0)?;
                [pred[0] + diff[0], pred[1] + diff[1]]
            } else {
                pred
            };
        }
        Ok(())
    }

    /// `find_mv_stack( 0 )` and `assign_mv( 0 )` of an intra block copy block.
    pub(super) fn intrabc_mv(&mut self) -> Result<[i32; 2], Error> {
        self.find_mv_stack(false);
        let s = &self.stack;
        let mut pred = s.mvs[0].get(0);
        if pred == [0, 0] {
            pred = s.mvs[1].get(0);
        }
        if pred == [0, 0] {
            let sb4 = usize::from(NUM_4X4_BLOCKS_HIGH[self.sb_size()]) as i32;
            pred = if (self.b.row as i32) - sb4 < self.row_start as i32 {
                [0, -(sb4 * 4 + INTRABC_DELAY_PIXELS) * 8]
            } else {
                [-(sb4 * 4 * 8), 0]
            };
        }
        let diff = self.read_mv(MV_INTRABC_CONTEXT)?;
        let mv = [pred[0] + diff[0], pred[1] + diff[1]];
        // §6.10.25: the block must come from the same tile. Chroma of 4-wide blocks starts 4
        // luma samples before.
        let inside = |mv: i32, at: usize, len: usize, range: std::ops::Range<usize>, sub: usize| {
            let before = if self.b.has_chroma && sub == 1 && len == 1 {
                1
            } else {
                0
            };
            let start = (at - before) as i32 * 32 + mv;
            start >= range.start as i32 * 32 && (at + len) as i32 * 32 + mv <= range.end as i32 * 32
        };
        let b = &self.b;
        if !inside(
            mv[0],
            b.row,
            b.bh4,
            self.row_start..self.row_end,
            self.f.sub_y,
        ) || !inside(
            mv[1],
            b.col,
            b.bw4,
            self.col_start..self.col_end,
            self.f.sub_x,
        ) {
            return Err(Error::Invalid("intra block copy from outside the tile"));
        }
        // Then from what is decoded, with a delay for the threads of decoders: in superblocks of 64
        // for the columns, and a row of superblocks may go on once the one above is ahead.
        let sb4 = usize::from(NUM_4X4_BLOCKS_HIGH[self.sb_size()]) as i32;
        let last = |mv: i32, at: usize, len: usize| ((at + len) as i32 * 4 + (mv >> 3) - 1) / 4;
        let (row, source_row) = (b.row as i32 / sb4, last(mv[0], b.row, b.bh4) / sb4);
        let (col, source_col) = (b.col as i32 / 16, last(mv[1], b.col, b.bw4) / 16);
        let per_row = (self.col_end - self.col_start).div_ceil(16) as i32;
        let delay = INTRABC_DELAY_PIXELS / 64;
        let ahead = (1 + delay + i32::from(sb4 == 32)) * (row - source_row);
        if source_row > row
            || source_row * per_row + source_col >= row * per_row + col - delay
            || source_col >= col - delay + ahead
        {
            return Err(Error::Invalid("intra block copy from what is not decoded"));
        }
        Ok(mv)
    }

    /// `read_mv()`: the difference to the predicted motion vector.
    fn read_mv(&mut self, ctx: usize) -> Result<[i32; 2], Error> {
        let joint = self.sym(|c| &mut c.mv_joint[ctx])?;
        let mut diff = [0; 2];
        // MV_JOINT_HZVNZ (2) and MV_JOINT_HNZVNZ (3) code a row; MV_JOINT_HNZVZ (1) and 3 a column.
        if joint == 2 || joint == 3 {
            diff[0] = self.read_mv_component(ctx, 0)?;
        }
        if joint == 1 || joint == 3 {
            diff[1] = self.read_mv_component(ctx, 1)?;
        }
        Ok(diff)
    }

    fn read_mv_component(&mut self, ctx: usize, comp: usize) -> Result<i32, Error> {
        let (integer, hp) = (
            self.f.fh.force_integer_mv,
            self.f.fh.allow_high_precision_mv,
        );
        let sign = self.sym(|c| &mut c.mv_sign[ctx][comp])? == 1;
        let class = self.sym(|c| &mut c.mv_class[ctx][comp])?;
        let mag = if class == 0 {
            let bit = self.sym(|c| &mut c.mv_class0_bit[ctx][comp])?;
            let fr = if integer {
                3
            } else {
                self.sym(|c| &mut c.mv_class0_fr[ctx][comp][bit])?
            };
            let hp = if hp {
                self.sym(|c| &mut c.mv_class0_hp[ctx][comp])?
            } else {
                1
            };
            (((bit << 3) | (fr << 1) | hp) + 1) as i32
        } else {
            let mut d = 0;
            for i in 0..class {
                d |= self.sym(|c| &mut c.mv_bit[ctx][comp][i])? << i;
            }
            let fr = if integer {
                3
            } else {
                self.sym(|c| &mut c.mv_fr[ctx][comp])?
            };
            let hp = if hp {
                self.sym(|c| &mut c.mv_hp[ctx][comp])?
            } else {
                1
            };
            ((2 << (class + 2)) + ((d << 3) | (fr << 1) | hp) + 1) as i32
        };
        Ok(if sign { -mag } else { mag })
    }

    /// `read_interintra_mode( isCompound )`.
    fn read_interintra_mode(&mut self, compound: bool) -> Result<(), Error> {
        let size = self.b.size;
        if !self.b.skip_mode
            && self.f.seq.enable_interintra_compound
            && !compound
            && (BLOCK_8X8..=BLOCK_32X32).contains(&size)
        {
            let ctx = usize::from(SIZE_GROUP[size]) - 1;
            self.b.interintra = self.sym(|c| &mut c.inter_intra[ctx])? == 1;
            if self.b.interintra {
                self.b.interintra_mode = self.sym(|c| &mut c.inter_intra_mode[ctx])? as u8;
                self.b.ref_frame[1] = INTRA_FRAME;
                self.b.wedge_interintra = self.sym(|c| &mut c.wedge_inter_intra[size])? == 1;
                if self.b.wedge_interintra {
                    self.b.wedge_index = self.sym(|c| &mut c.wedge_index[size])?;
                    self.b.wedge_sign = 0;
                }
            }
        }
        Ok(())
    }

    /// `read_motion_mode( isCompound )`.
    fn read_motion_mode(&mut self, compound: bool) -> Result<(), Error> {
        self.b.motion_mode = SIMPLE;
        let fh = self.f.fh;
        let b = &self.b;
        if b.skip_mode || !fh.is_motion_mode_switchable || b.bw4.min(b.bh4) < 2 {
            return Ok(());
        }
        if !fh.force_integer_mv
            && (b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV)
            && self.gm_type(b.ref_frame[0]) > TRANSLATION
        {
            return Ok(());
        }
        if compound || b.ref_frame[1] == INTRA_FRAME || !self.has_overlappable_candidates() {
            return Ok(());
        }
        self.find_warp_samples();
        let size = self.b.size;
        if fh.force_integer_mv
            || self.b.num_samples == 0
            || !fh.allow_warped_motion
            || self.f.is_scaled(self.b.ref_frame[0])
        {
            if self.sym(|c| &mut c.use_obmc[size])? == 1 {
                self.b.motion_mode = OBMC;
            }
        } else {
            self.b.motion_mode = self.sym(|c| &mut c.motion_mode[size])? as u8;
        }
        Ok(())
    }

    /// `read_compound_type( isCompound )`.
    fn read_compound_type(&mut self, compound: bool) -> Result<(), Error> {
        self.b.comp_group_idx = 0;
        self.b.compound_idx = 1;
        self.b.compound_type = COMPOUND_AVERAGE;
        if self.b.skip_mode {
            return Ok(());
        }
        if !compound {
            if self.b.interintra {
                self.b.compound_type = if self.b.wedge_interintra {
                    COMPOUND_WEDGE
                } else {
                    COMPOUND_INTRA
                };
            }
            return Ok(());
        }
        let size = self.b.size;
        let seq = self.f.seq;
        if seq.enable_masked_compound {
            let ctx = self.comp_group_idx_ctx();
            self.b.comp_group_idx = self.sym(|c| &mut c.comp_group_idx[ctx])? as u8;
        }
        if self.b.comp_group_idx == 0 {
            if seq.enable_jnt_comp {
                let ctx = self.compound_idx_ctx();
                self.b.compound_idx = self.sym(|c| &mut c.compound_idx[ctx])? as u8;
                if self.b.compound_idx == 0 {
                    self.b.compound_type = COMPOUND_DISTANCE;
                }
            }
        } else if WEDGE_BITS[size] == 0 {
            self.b.compound_type = COMPOUND_DIFFWTD;
        } else {
            self.b.compound_type = self.sym(|c| &mut c.compound_type[size])? as u8;
        }
        if self.b.compound_type == COMPOUND_WEDGE {
            self.b.wedge_index = self.sym(|c| &mut c.wedge_index[size])?;
            self.b.wedge_sign = self.lit(1)? as usize;
        } else if self.b.compound_type == COMPOUND_DIFFWTD {
            self.b.mask_type = self.lit(1)? == 1;
        }
        Ok(())
    }

    fn comp_group_idx_ctx(&self) -> usize {
        let b = &self.b;
        let mut ctx = 0;
        let mut add = |avail: bool, refs: [i8; 2], r: usize, c: usize| {
            if avail {
                if refs[1] > INTRA_FRAME {
                    ctx += usize::from(self.f.units[self.f.mi(r, c)].comp_ctx & 1);
                } else if refs[0] == ALTREF_FRAME {
                    ctx += 3;
                }
            }
        };
        add(b.avail_u, b.above_ref, b.row.wrapping_sub(1), b.col);
        add(b.avail_l, b.left_ref, b.row, b.col.wrapping_sub(1));
        ctx.min(5)
    }

    fn compound_idx_ctx(&self) -> usize {
        let b = &self.b;
        let mut ctx = if self.ref_dist_abs[b.ref_frame[0] as usize & 7]
            == self.ref_dist_abs[b.ref_frame[1] as usize & 7]
        {
            3
        } else {
            0
        };
        let mut add = |avail: bool, refs: [i8; 2], r: usize, c: usize| {
            if avail {
                if refs[1] > INTRA_FRAME {
                    ctx += usize::from((self.f.units[self.f.mi(r, c)].comp_ctx >> 1) & 1);
                } else if refs[0] == ALTREF_FRAME {
                    ctx += 1;
                }
            }
        };
        add(b.avail_u, b.above_ref, b.row.wrapping_sub(1), b.col);
        add(b.avail_l, b.left_ref, b.row, b.col.wrapping_sub(1));
        ctx
    }

    // §7.10.2: motion vector prediction.

    /// The find MV stack process (§7.10.2), into `self.stack`.
    fn find_mv_stack(&mut self, compound: bool) {
        let mut finder = MvFinder {
            f: &self.f,
            b: &self.b,
            row_start: self.row_start,
            row_end: self.row_end,
            col_start: self.col_start,
            col_end: self.col_end,
            block_decoded: &self.block_decoded[0],
            ref_dist_cur: &self.ref_dist_cur,
            gm_warped: self.gm_warped,
            stack: &mut self.stack,
        };
        if compound {
            finder.find::<true>();
        } else {
            finder.find::<false>();
        }
    }

    /// Whether the unit above, `delta_col` columns after the first of the block, is in the tile and
    /// in a block of this frame: `units` has those of another frame until a block writes them.
    fn decoded_above(&self, delta_col: isize) -> bool {
        let sb_mask = if self.f.seq.use_128x128_superblock {
            31
        } else {
            15
        };
        let x = (self.b.col & sb_mask) as isize + delta_col + 1;
        self.is_inside(self.b.row as isize - 1, self.b.col as isize + delta_col)
            && self.block_decoded[0][self.b.row & sb_mask] >> x & 1 == 1
    }

    /// The has overlappable candidates process (§7.10.3).
    fn has_overlappable_candidates(&self) -> bool {
        let b = &self.b;
        let inter = |r: usize, c: usize| self.f.units[self.f.mi(r, c)].refs[0] > INTRA_FRAME;
        (b.avail_u
            && (b.col..self.f.mi_cols.min(b.col + b.bw4))
                .step_by(2)
                .any(|x4| inter(b.row - 1, x4 | 1)))
            || (b.avail_l
                && (b.row..self.f.mi_rows.min(b.row + b.bh4))
                    .step_by(2)
                    .any(|y4| inter(y4 | 1, b.col - 1)))
    }

    /// The find warp samples process (§7.10.4).
    fn find_warp_samples(&mut self) {
        self.b.num_samples = 0;
        self.b.num_samples_scanned = 0;
        let (row, col, w4, h4) = (self.b.row, self.b.col, self.b.bw4, self.b.bh4);
        let (mut do_top_left, mut do_top_right) = (true, true);
        if self.b.avail_u {
            let src_w = usize::from(
                NUM_4X4_BLOCKS_WIDE[usize::from(self.f.units[self.f.mi(row - 1, col)].size)],
            );
            if w4 <= src_w {
                let col_offset = -((col & (src_w - 1)) as isize);
                if col_offset < 0 {
                    do_top_left = false;
                }
                if col_offset + src_w as isize > w4 as isize {
                    do_top_right = false;
                }
                self.add_sample(-1, 0);
            } else {
                let mut i = 0;
                while i < w4.min(self.f.mi_cols - col) {
                    let size = usize::from(self.f.units[self.f.mi(row - 1, col + i)].size);
                    self.add_sample(-1, i as isize);
                    i += w4.min(usize::from(NUM_4X4_BLOCKS_WIDE[size]));
                }
            }
        }
        if self.b.avail_l {
            let src_h = usize::from(
                NUM_4X4_BLOCKS_HIGH[usize::from(self.f.units[self.f.mi(row, col - 1)].size)],
            );
            if h4 <= src_h {
                if row & (src_h - 1) != 0 {
                    do_top_left = false;
                }
                self.add_sample(0, -1);
            } else {
                let mut i = 0;
                while i < h4.min(self.f.mi_rows - row) {
                    let size = usize::from(self.f.units[self.f.mi(row + i, col - 1)].size);
                    self.add_sample(i as isize, -1);
                    i += h4.min(usize::from(NUM_4X4_BLOCKS_HIGH[size]));
                }
            }
        }
        if do_top_left {
            self.add_sample(-1, -1);
        }
        if do_top_right && w4.max(h4) <= 16 && self.decoded_above(w4 as isize) {
            self.add_sample(-1, w4 as isize);
        }
        if self.b.num_samples == 0 && self.b.num_samples_scanned > 0 {
            self.b.num_samples = 1;
        }
    }

    /// The add sample process (§7.10.4.2).
    fn add_sample(&mut self, delta_row: isize, delta_col: isize) {
        if self.b.num_samples_scanned >= LEAST_SQUARES_SAMPLES_MAX {
            return;
        }
        let (r, c) = (
            self.b.row as isize + delta_row,
            self.b.col as isize + delta_col,
        );
        if !self.is_inside(r, c) {
            return;
        }
        let refs = self.f.units[self.f.mi(r as usize, c as usize)].refs;
        if refs[0] != self.b.ref_frame[0] || refs[1] != NONE {
            return;
        }
        let size = usize::from(self.f.units[self.f.mi(r as usize, c as usize)].size);
        let cand_w4 = usize::from(NUM_4X4_BLOCKS_WIDE[size]);
        let cand_h4 = usize::from(NUM_4X4_BLOCKS_HIGH[size]);
        let cand_row = r as usize & !(cand_h4 - 1);
        let cand_col = c as usize & !(cand_w4 - 1);
        let mid_y = (cand_row * 4 + cand_h4 * 2) as i32 - 1;
        let mid_x = (cand_col * 4 + cand_w4 * 2) as i32 - 1;
        let threshold = ((4 * self.b.bw4.max(self.b.bh4)) as i32).clamp(16, 112);
        let cand_mv = self.f.units[self.f.mi(cand_row, cand_col)].mv(0);
        let mv = self.b.mv[0];
        let valid = (cand_mv[0] - mv[0]).abs() + (cand_mv[1] - mv[1]).abs() <= threshold;
        self.b.num_samples_scanned += 1;
        if !valid && self.b.num_samples_scanned > 1 {
            return;
        }
        self.cand_list[self.b.num_samples] = [
            mid_y * 8,
            mid_x * 8,
            mid_y * 8 + cand_mv[0],
            mid_x * 8 + cand_mv[1],
        ];
        if valid {
            self.b.num_samples += 1;
        }
    }
}

/// Disjoint borrow of [`TileDecoder`] fields for [`TileDecoder::find_mv_stack`], writing straight
/// into `self.stack` without zeroing or copying the stack between blocks.
struct MvFinder<'a, 'h, S: Sample> {
    f: &'a FrameState<'h, S>,
    b: &'a Block,
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
    block_decoded: &'a [u64; 34],
    ref_dist_cur: &'a [i32; 8],
    gm_warped: u8,
    stack: &'a mut MvStack,
}

#[inline(always)]
fn lower_mv_component(v: i32, force_integer_mv: bool) -> i32 {
    if force_integer_mv {
        let a = ((v.abs() + 3) >> 3) << 3;
        if v > 0 { a } else { -a }
    } else if v & 1 != 0 {
        v + if v > 0 { -1 } else { 1 }
    } else {
        v
    }
}

impl<S: Sample> MvFinder<'_, '_, S> {
    #[inline(always)]
    fn is_inside(&self, row: isize, col: isize) -> bool {
        col >= self.col_start as isize
            && col < self.col_end as isize
            && row >= self.row_start as isize
            && row < self.row_end as isize
    }

    #[inline(always)]
    fn decoded_above(&self, delta_col: isize) -> bool {
        let sb_mask = if self.f.seq.use_128x128_superblock {
            31
        } else {
            15
        };
        let x = (self.b.col & sb_mask) as isize + delta_col + 1;
        self.is_inside(self.b.row as isize - 1, self.b.col as isize + delta_col)
            && self.block_decoded[self.b.row & sb_mask] >> x & 1 == 1
    }

    /// The setup global mv process (§7.10.2.1), with an inline identity fast path.
    #[inline(always)]
    fn global_mv(&self, r: i8) -> [i32; 2] {
        if r <= INTRA_FRAME || self.f.fh.gm_types[r as usize] == 0 {
            return [0, 0];
        }
        self.global_mv_non_identity(r as usize)
    }

    #[cold]
    #[inline(never)]
    fn global_mv_non_identity(&self, r: usize) -> [i32; 2] {
        let fh = self.f.fh;
        let typ = fh.gm_types[r];
        let p = &fh.gm_params[r];
        let mut mv = if typ == TRANSLATION {
            [p[0] >> 13, p[1] >> 13]
        } else {
            let b = self.b;
            let x = (b.col * 4 + b.bw4 * 2) as i32 - 1;
            let y = (b.row * 4 + b.bh4 * 2) as i32 - 1;
            let xc = (p[2] - (1 << 16)) * x + p[3] * y + p[0];
            let yc = p[4] * x + (p[5] - (1 << 16)) * y + p[1];
            if fh.allow_high_precision_mv {
                [round2_signed(yc, 13), round2_signed(xc, 13)]
            } else {
                [round2_signed(yc, 14) * 2, round2_signed(xc, 14) * 2]
            }
        };
        if !fh.allow_high_precision_mv {
            mv[0] = lower_mv_component(mv[0], fh.force_integer_mv);
            mv[1] = lower_mv_component(mv[1], fh.force_integer_mv);
        }
        mv
    }

    /// The find MV stack process (§7.10.2), specialized for single vs compound.
    fn find<const COMPOUND: bool>(&mut self) {
        let (bw4, bh4) = (self.b.bw4, self.b.bh4);
        self.stack.count = 0;
        self.stack.found_match = false;
        self.stack.new_mv_count = 0;
        self.stack.zero_mv_ctx = 0;
        self.stack.global_mvs[0] = self.global_mv(self.b.ref_frame[0]);
        if COMPOUND {
            self.stack.global_mvs[1] = self.global_mv(self.b.ref_frame[1]);
        }
        let mut rows = self.scan_row::<COMPOUND, false>(-1);
        let mut found_above = std::mem::take(&mut self.stack.found_match);
        let mut cols = self.scan_col::<COMPOUND, false>(-1);
        let mut found_left = std::mem::take(&mut self.stack.found_match);
        if bw4.max(bh4) <= 16 {
            self.scan_point::<COMPOUND>(bw4 as isize);
        }
        found_above |= std::mem::take(&mut self.stack.found_match);
        let close_matches = usize::from(found_above) + usize::from(found_left);
        let num_nearest = self.stack.count;
        let num_new = self.stack.new_mv_count;
        for w in &mut self.stack.weights[..num_nearest] {
            *w += REF_CAT_LEVEL;
        }
        if self.f.fh.use_ref_frame_mvs {
            self.temporal_scan::<COMPOUND>();
        }
        self.scan_point::<COMPOUND>(-1);
        found_above |= std::mem::take(&mut self.stack.found_match);
        if rows < 2 {
            rows += self.scan_row::<COMPOUND, true>(-3);
        }
        found_above |= std::mem::take(&mut self.stack.found_match);
        if cols < 2 {
            cols += self.scan_col::<COMPOUND, true>(-3);
        }
        found_left |= std::mem::take(&mut self.stack.found_match);
        if bh4 > 1 && rows < 3 {
            self.scan_row::<COMPOUND, true>(-5);
        }
        found_above |= std::mem::take(&mut self.stack.found_match);
        if bw4 > 1 && cols < 3 {
            self.scan_col::<COMPOUND, true>(-5);
        }
        found_left |= std::mem::take(&mut self.stack.found_match);
        let total_matches = usize::from(found_above) + usize::from(found_left);
        if num_nearest > 1 {
            self.stack.sort(0, num_nearest);
        }
        if self.stack.count > num_nearest + 1 {
            self.stack.sort(num_nearest, self.stack.count);
        }
        if self.stack.count < 2 {
            self.extra_search::<COMPOUND>();
        }
        // The context and clamping process (§7.10.2.14), without `DrlCtxStack`.
        let (bw, bh) = (4 * bw4 as i32, 4 * bh4 as i32);
        let [top, bottom] = self.mv_rows(MV_BORDER + bh * 8);
        let [left, right] = self.mv_cols(MV_BORDER + bw * 8);
        if COMPOUND {
            let (min, max) = ([top, left, top, left], [bottom, right, bottom, right]);
            for entry in &mut self.stack.mvs[..self.stack.count] {
                *entry = entry.map(|k, v| v.max(min[k]).min(max[k]));
            }
        } else {
            for entry in &mut self.stack.mvs[..self.stack.count] {
                *entry = entry.clamp_one([top, left], [bottom, right]);
            }
        }
        (self.stack.new_mv_ctx, self.stack.ref_mv_ctx) = match close_matches {
            0 => (total_matches.min(1), total_matches),
            1 => (3 - usize::from(num_new > 0), 2 + total_matches),
            _ => (5 - usize::from(num_new > 0), 5),
        };
    }

    #[inline(always)]
    fn scans(delta: isize, len4: usize, other4: usize, cand4: u8, depth4: u8) -> usize {
        if len4 < 2 || usize::from(cand4) < len4 {
            return 1;
        }
        let third = usize::from(other4 > 1);
        match (delta, depth4) {
            (-1, 4) => 2,
            (-1, 5..) => 2 + third,
            (-3, 4..) => 1 + third,
            _ => 1,
        }
    }

    /// The scan row process (§7.10.2.2). Returns how many scans it stands for.
    #[inline(always)]
    fn scan_row<const COMPOUND: bool, const FAR: bool>(&mut self, delta: isize) -> usize {
        let (row, col, bw4) = (self.b.row, self.b.col, self.b.bw4);
        let end4 = bw4.min(self.col_end - col).min(16);
        let above = delta.unsigned_abs() - usize::from(FAR && row & 1 == 1);
        if row < self.row_start + above {
            return 1;
        }
        let first = self.f.mi(row - above, if FAR { col | 1 } else { col });
        let min = if bw4 >= 16 { 4 } else { 1 + usize::from(FAR) };
        let size0 = usize::from(self.f.units[first].size);
        let (cand4, depth4) = (NUM_4X4_BLOCKS_WIDE[size0], NUM_4X4_BLOCKS_HIGH[size0]);
        let len0 = bw4.min(usize::from(cand4)).max(min);
        if len0 >= end4 {
            let scans = Self::scans(delta, bw4, self.b.bh4, cand4, depth4);
            self.add_ref_mv_candidate::<COMPOUND>(first, 2 * (len0 * scans) as u32);
            return scans;
        }
        self.add_ref_mv_candidate::<COMPOUND>(first, 2 * len0 as u32);
        let mut i = len0;
        while i < end4 {
            let size = usize::from(self.f.units[first + i].size);
            let len = bw4.min(usize::from(NUM_4X4_BLOCKS_WIDE[size])).max(min);
            self.add_ref_mv_candidate::<COMPOUND>(first + i, 2 * len as u32);
            i += len;
        }
        1
    }

    /// The scan col process (§7.10.2.3). Returns how many scans it stands for.
    #[inline(always)]
    fn scan_col<const COMPOUND: bool, const FAR: bool>(&mut self, delta: isize) -> usize {
        let (row, col, bh4) = (self.b.row, self.b.col, self.b.bh4);
        let end4 = bh4.min(self.row_end - row).min(16);
        let before = delta.unsigned_abs() - usize::from(FAR && col & 1 == 1);
        if col < self.col_start + before {
            return 1;
        }
        let first = if FAR { row | 1 } else { row };
        let min = if bh4 >= 16 { 4 } else { 1 + usize::from(FAR) };
        debug_assert_eq!(self.f.mi_mask, usize::MAX);
        let stride = self.f.mi_stride;
        let mut cand = self.f.mi(first, col - before);
        let size0 = usize::from(self.f.units[cand].size);
        let (cand4, depth4) = (NUM_4X4_BLOCKS_HIGH[size0], NUM_4X4_BLOCKS_WIDE[size0]);
        let len0 = bh4.min(usize::from(cand4)).max(min);
        if len0 >= end4 {
            let scans = Self::scans(delta, bh4, self.b.bw4, cand4, depth4);
            self.add_ref_mv_candidate::<COMPOUND>(cand, 2 * (len0 * scans) as u32);
            return scans;
        }
        self.add_ref_mv_candidate::<COMPOUND>(cand, 2 * len0 as u32);
        let mut i = len0;
        cand += len0 * stride;
        while i < end4 {
            let size = usize::from(self.f.units[cand].size);
            let len = bh4.min(usize::from(NUM_4X4_BLOCKS_HIGH[size])).max(min);
            self.add_ref_mv_candidate::<COMPOUND>(cand, 2 * len as u32);
            i += len;
            cand += len * stride;
        }
        1
    }

    /// The scan point process (§7.10.2.4) in the row above.
    #[inline(always)]
    fn scan_point<const COMPOUND: bool>(&mut self, delta_col: isize) {
        if self.decoded_above(delta_col) {
            let col = self.b.col.wrapping_add_signed(delta_col);
            self.add_ref_mv_candidate::<COMPOUND>(self.f.mi(self.b.row - 1, col), 4);
        }
    }

    /// The temporal scan process (§7.10.2.5).
    fn temporal_scan<const COMPOUND: bool>(&mut self) {
        let (bw4, bh4) = (self.b.bw4, self.b.bh4);
        // The first sample is the one of the center (`deltaRow` and `deltaCol` 0).
        self.stack.zero_mv_ctx =
            usize::from(self.is_inside(self.b.row as isize | 1, self.b.col as isize | 1));
        let Some(field) = self.f.motion_field.rows[self.b.row >> 4].get() else {
            return;
        };
        let fh = self.f.fh;
        let (allow_hp, force_int) = (fh.allow_high_precision_mv, fh.force_integer_mv);
        let distances = [
            self.ref_dist_cur[self.b.ref_frame[0] as usize & 7],
            if COMPOUND {
                self.ref_dist_cur[self.b.ref_frame[1] as usize & 7]
            } else {
                0
            },
        ];
        let mut samples = TemporalSamples {
            distances,
            ..TemporalSamples::default()
        };
        let step_w = if bw4 >= 16 { 2 } else { 1 };
        let step_h = if bh4 >= 16 { 2 } else { 1 };
        let h8 = (bh4.min(16).min(self.row_end - self.b.row) + 1) >> 1;
        let w8 = (bw4.min(16).min(self.col_end - self.b.col) + 1) >> 1;
        let cols8 = self.f.mi_cols >> 1;
        let row_step = cols8 * step_h;
        let mut row_off = ((self.b.row & 15) >> 1) * cols8 + (self.b.col >> 1);
        let mut r8 = 0;
        while r8 < h8 {
            let row = &field[row_off..];
            let mut c8 = 0;
            while c8 < w8 {
                let sample = row[c8];
                if sample != 0 {
                    self.add_tpl_ref_mv::<COMPOUND>(
                        sample,
                        &mut samples,
                        (r8 | c8) == 0,
                        allow_hp,
                        force_int,
                    );
                }
                c8 += step_w;
            }
            r8 += step_h;
            row_off += row_step;
        }
        if (2..16).contains(&bh4) && (2..16).contains(&bw4) {
            let (bw4, bh4) = (bw4 as isize, bh4 as isize);
            for (dr, dc) in [(bh4, -2), (bh4, bw4), (bh4 - 2, bw4)] {
                let r = (self.b.row & 15) as isize + dr;
                let c = (self.b.col & 15) as isize + dc;
                let inside = self.is_inside(self.b.row as isize + dr, self.b.col as isize + dc);
                if inside && (0..16).contains(&r) && (0..16).contains(&c) {
                    let col = ((self.b.col as isize + dc) >> 1) as usize;
                    let sample = field[(r >> 1) as usize * cols8 + col];
                    if sample != 0 {
                        self.add_tpl_ref_mv::<COMPOUND>(
                            sample,
                            &mut samples,
                            false,
                            allow_hp,
                            force_int,
                        );
                    }
                }
            }
        }
        samples.add_to(self.stack);
    }

    /// The temporal sample process (§7.10.2.6). `first` is the sample at the start of the block.
    #[inline(always)]
    fn add_tpl_ref_mv<const COMPOUND: bool>(
        &mut self,
        sample: FieldMv,
        samples: &mut TemporalSamples,
        first: bool,
        allow_hp: bool,
        force_int: bool,
    ) {
        if samples.sample != sample {
            samples.add_to(self.stack);
            samples.sample = sample;
            samples.mvs =
                Self::project_sample::<COMPOUND>(sample, samples.distances, allow_hp, force_int);
            samples.weight = 0;
        }
        samples.weight += 2;
        if first {
            let far = |l: usize| {
                let (mv, global) = (samples.mvs.get(l), self.stack.global_mvs[l]);
                (mv[0] - global[0]).abs() >= 16 || (mv[1] - global[1]).abs() >= 16
            };
            self.stack.zero_mv_ctx = usize::from(far(0) || (COMPOUND && far(1)));
        }
    }

    /// The motion vectors of the block that a sample of the motion field predicts (§7.9.3).
    #[inline(always)]
    fn project_sample<const COMPOUND: bool>(
        sample: FieldMv,
        distances: [i32; 2],
        allow_hp: bool,
        force_int: bool,
    ) -> MvPair {
        let ([row, col], ref_offset) = unpack_field_mv(sample);
        let div = i32::from(DIV_MULT[usize::from(ref_offset & 31)]);
        let (r, c) = (i32::from(row), i32::from(col));
        let proj = |v: i32, f: i32| {
            let x = v * f;
            let x = ((x + (1 << 13) + (x >> 31)) >> 14).clamp(-(1 << 14) + 1, (1 << 14) - 1);
            if allow_hp {
                x
            } else {
                lower_mv_component(x, force_int)
            }
        };
        let f0 = distances[0] * div;
        let r0 = proj(r, f0);
        let c0 = proj(c, f0);
        if !COMPOUND {
            return MvPair::one_i32([r0, c0]);
        }
        let f1 = distances[1] * div;
        MvPair::pack([r0, c0, proj(r, f1), proj(c, f1)])
    }

    /// The add reference motion vector process (§7.10.2.7) and the search stack processes.
    #[inline(always)]
    fn add_ref_mv_candidate<const COMPOUND: bool>(&mut self, cand: usize, weight: u32) {
        let unit = &self.f.units[cand];
        let refs = unit.refs;
        let rf = self.b.ref_frame;
        if !COMPOUND {
            let rf0 = rf[0];
            let list = if refs[0] == rf0 {
                0
            } else if refs[1] == rf0 {
                1
            } else {
                return;
            };
            // Block copies have the references of intra blocks: only there can these be alike.
            if rf0 == INTRA_FRAME && !self.f.is_inter(cand) {
                return;
            }
            let mf = unit.mf;
            let mvs = if (mf & 1) != 0 && (self.gm_warped >> (rf0 as u8 & 7)) & 1 != 0 {
                MvPair::one_i32(self.stack.global_mvs[0])
            } else {
                MvPair::one_i16(unit.mvs[list])
            };
            self.stack.new_mv_count |= u32::from(mf >> 1);
            self.stack.found_match = true;
            self.stack.add(mvs, weight);
        } else if refs == rf {
            let mf = unit.mf;
            let mvs = if (mf & 1) != 0
                && (self.gm_warped & ((1 << (rf[0] as u8 & 7)) | (1 << (rf[1] as u8 & 7)))) != 0
            {
                let own = MvPair::of(unit);
                MvPair::new([0, 1].map(|list| {
                    if (self.gm_warped >> (rf[list] as u8 & 7)) & 1 != 0 {
                        self.stack.global_mvs[list]
                    } else {
                        own.get(list)
                    }
                }))
            } else {
                MvPair::of(unit)
            };
            self.stack.new_mv_count |= u32::from(mf >> 1);
            self.stack.found_match = true;
            self.stack.add(mvs, weight);
        }
    }

    /// The extra search process (§7.10.2.12).
    #[inline(never)]
    fn extra_search<const COMPOUND: bool>(&mut self) {
        let s = &mut *self.stack;
        let (row_start, row_end, col_start, col_end) = (
            self.row_start as isize,
            self.row_end as isize,
            self.col_start as isize,
            self.col_end as isize,
        );
        let mut id = [[[0; 2]; 2]; 2];
        let mut diff = [[[0; 2]; 2]; 2];
        let (mut id_count, mut diff_count) = ([0; 2], [0; 2]);
        let b = self.b;
        let w4 = b.bw4.min(16).min(self.f.mi_cols - b.col);
        let h4 = b.bh4.min(16).min(self.f.mi_rows - b.row);
        let num4x4 = w4.min(h4);
        let bias = &self.f.fh.ref_frame_sign_bias;
        for pass in 0..2 {
            let mut idx = 0;
            while idx < num4x4 && s.count < 2 {
                let (r, c) = if pass == 0 {
                    (b.row as isize - 1, (b.col + idx) as isize)
                } else {
                    ((b.row + idx) as isize, b.col as isize - 1)
                };
                if c < col_start || c >= col_end || r < row_start || r >= row_end {
                    break;
                }
                let cand = self.f.mi(r as usize, c as usize);
                let unit = &self.f.units[cand];
                for cand_list in 0..2 {
                    let cand_ref = unit.refs[cand_list];
                    if cand_ref <= INTRA_FRAME {
                        continue;
                    }
                    let cand_mv = unit.mv(cand_list);
                    let flipped = |list_ref: i8| {
                        if bias[cand_ref as usize] != bias[list_ref as usize] {
                            [-cand_mv[0], -cand_mv[1]]
                        } else {
                            cand_mv
                        }
                    };
                    if COMPOUND {
                        for list in 0..2 {
                            if cand_ref == b.ref_frame[list] && id_count[list] < 2 {
                                id[list][id_count[list]] = cand_mv;
                                id_count[list] += 1;
                            } else if diff_count[list] < 2 {
                                diff[list][diff_count[list]] = flipped(b.ref_frame[list]);
                                diff_count[list] += 1;
                            }
                        }
                    } else {
                        let mv = MvPair::one_i32(flipped(b.ref_frame[0]));
                        if !s.mvs[..s.count].contains(&mv) {
                            s.mvs[s.count] = mv;
                            s.weights[s.count] = 2;
                            s.count += 1;
                        }
                    }
                }
                let size = usize::from(unit.size);
                idx += usize::from(if pass == 0 {
                    NUM_4X4_BLOCKS_WIDE[size]
                } else {
                    NUM_4X4_BLOCKS_HIGH[size]
                });
            }
        }
        if COMPOUND {
            let mut combined = [[[0; 2]; 2]; 2];
            for list in 0..2 {
                let mut n = 0;
                for &mv in &id[list][..id_count[list]] {
                    combined[n][list] = mv;
                    n += 1;
                }
                for &mv in &diff[list][..diff_count[list]] {
                    if n == 2 {
                        break;
                    }
                    combined[n][list] = mv;
                    n += 1;
                }
                while n < 2 {
                    combined[n][list] = s.global_mvs[list];
                    n += 1;
                }
            }
            let combined = combined.map(MvPair::new);
            if s.count == 1 {
                s.mvs[1] = if combined[0] == s.mvs[0] {
                    combined[1]
                } else {
                    combined[0]
                };
                s.weights[1] = 2;
                s.count = 2;
            } else {
                for c in combined {
                    s.mvs[s.count] = c;
                    s.weights[s.count] = 2;
                    s.count += 1;
                }
            }
        } else {
            for idx in s.count..2 {
                s.mvs[idx] = MvPair::one_i32(s.global_mvs[0]);
            }
        }
    }

    /// The least and the largest row that `clamp_mv_row()` leaves.
    #[inline(always)]
    fn mv_rows(&self, border: i32) -> [i32; 2] {
        let (row, bh4) = (self.b.row as i32, self.b.bh4 as i32);
        let to_bottom = (self.f.mi_rows as i32 - bh4 - row) * 4 * 8;
        [-(row * 4 * 8) - border, to_bottom + border]
    }

    /// The least and the largest column that `clamp_mv_col()` leaves.
    #[inline(always)]
    fn mv_cols(&self, border: i32) -> [i32; 2] {
        let (col, bw4) = (self.b.col as i32, self.b.bw4 as i32);
        let to_right = (self.f.mi_cols as i32 - bw4 - col) * 4 * 8;
        [-(col * 4 * 8) - border, to_right + border]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_go_through_words() {
        let mvs = [[-3, 16383], [-16384, 5]];
        let pair = MvPair::new(mvs);
        assert_eq!([pair.get(0), pair.get(1)], mvs);
        let twice = pair.map(|k, v| v + k as i32);
        assert_eq!([twice.get(0), twice.get(1)], [[-3, 16384], [-16382, 8]]);
    }
}
