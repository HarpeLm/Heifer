//! Inter-frame prediction, single- and compound-reference MV stack construction, motion
//! estimation, and MV entropy coding (AV1 §5.11.19–§5.11.32, §7.10.2, §7.11.3) matching
//! `heifer_av1_dec` bit for bit.

use heifer_av1_dec::SamplePlanes;
use heifer_av1_dec::cdf_tables::Cdfs;
use heifer_av1_dec::predict::{self, Plane, Sample};
use heifer_av1_dec::spec_tables::{
    COMPOUND_MODE_CTX_MAP, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, QUANT_DIST_LOOKUP,
    QUANT_DIST_WEIGHT,
};

use crate::encoder::SpeedPreset;
use crate::symbol::SymbolEncoder;

pub(crate) const REF_UNWRITTEN: i8 = -2;
pub(crate) const NONE: i8 = -1;
pub(crate) const INTRA_FRAME: i8 = 0;
pub(crate) const LAST_FRAME: i8 = 1;
pub(crate) const LAST2_FRAME: i8 = 2;
pub(crate) const LAST3_FRAME: i8 = 3;
pub(crate) const GOLDEN_FRAME: i8 = 4;
pub(crate) const BWDREF_FRAME: i8 = 5;
pub(crate) const ALTREF2_FRAME: i8 = 6;
pub(crate) const ALTREF_FRAME: i8 = 7;

pub(crate) const NEARESTMV: u8 = 13;
pub(crate) const NEARMV: u8 = 14;
pub(crate) const GLOBALMV: u8 = 15;
pub(crate) const NEWMV: u8 = 16;

pub(crate) const NEAREST_NEARESTMV: u8 = 17;
pub(crate) const NEAR_NEARMV: u8 = 18;
pub(crate) const NEAREST_NEWMV: u8 = 19;
pub(crate) const NEW_NEARESTMV: u8 = 20;
pub(crate) const NEAR_NEWMV: u8 = 21;
pub(crate) const NEW_NEARMV: u8 = 22;
pub(crate) const GLOBAL_GLOBALMV: u8 = 23;
pub(crate) const NEW_NEWMV: u8 = 24;

#[inline]
const fn has_newmv(mode: u8) -> bool {
    matches!(
        mode,
        NEWMV | NEW_NEWMV | NEAR_NEWMV | NEW_NEARMV | NEAREST_NEWMV | NEW_NEARESTMV
    )
}

#[inline]
const fn check_backward(r: i8) -> bool {
    r >= BWDREF_FRAME && r <= ALTREF_FRAME
}

#[inline]
const fn is_samedir_ref_pair(a: i8, b: i8) -> bool {
    (a >= BWDREF_FRAME) == (b >= BWDREF_FRAME)
}

const REF_CAT_LEVEL: u32 = 640;
const MV_BORDER: i32 = 128;
const MAX_REF_MV_STACK_SIZE: usize = 8;

/// Shannon bit cost `-log2(p / 32768)` of `sym` under `cdf` (read-only).
#[inline]
pub(crate) fn cdf_sym_bits(cdf: &[u16], sym: usize) -> f64 {
    let hi = u32::from(cdf[sym]);
    let lo = if sym == 0 { 0 } else { u32::from(cdf[sym - 1]) };
    let prob = f64::from(hi.saturating_sub(lo).max(1));
    (32768.0 / prob).log2()
}

#[derive(Clone)]
pub(crate) enum RefPlanes {
    U8([Plane<u8>; 3]),
    U16([Plane<u16>; 3]),
}

/// Reconstructed reference frame stored with tightly strided visible samples matching `RefFrame`.
#[derive(Clone)]
pub(crate) struct RefBuffer {
    pub(crate) planes: RefPlanes,
    pub(crate) widths: [usize; 3],
    pub(crate) heights: [usize; 3],
    pub(crate) bit_depth: u32,
    pub(crate) cdf: Option<Box<heifer_av1_dec::cdf_tables::Cdfs>>,
}

impl RefBuffer {
    /// Copies the visible samples of post-filter reconstructed `src` planes into a `RefBuffer`.
    pub(crate) fn from_planes<S: Sample>(
        src: &[Plane<S>],
        width: usize,
        height: usize,
        sub_x: usize,
        sub_y: usize,
        bit_depth: u32,
    ) -> Self {
        let mut vecs = Vec::with_capacity(3);
        let mut widths = [0usize; 3];
        let mut heights = [0usize; 3];
        for (p, src_p) in src.iter().enumerate() {
            let (sx, sy) = if p > 0 { (sub_x, sub_y) } else { (0, 0) };
            let pw = (width + sx) >> sx;
            let ph = (height + sy) >> sy;
            let mut data = vec![S::ZERO; pw * ph];
            for y in 0..ph {
                let s = src_p.idx(0, y);
                data[y * pw..(y + 1) * pw].copy_from_slice(&src_p.data[s..s + pw]);
            }
            vecs.push(data);
            widths[p] = pw;
            heights[p] = ph;
        }
        while vecs.len() < 3 {
            vecs.push(Vec::new());
        }
        let planes = match S::into_sample_planes(vecs) {
            SamplePlanes::U8(mut v) => {
                let mut next = |i: usize| Plane {
                    data: std::mem::take(&mut v[i]),
                    stride: widths[i],
                    x0: 0,
                    y0: 0,
                };
                RefPlanes::U8([next(0), next(1), next(2)])
            }
            SamplePlanes::U16(mut v) => {
                let mut next = |i: usize| Plane {
                    data: std::mem::take(&mut v[i]),
                    stride: widths[i],
                    x0: 0,
                    y0: 0,
                };
                RefPlanes::U16([next(0), next(1), next(2)])
            }
        };
        Self {
            planes,
            widths,
            heights,
            bit_depth,
            cdf: None,
        }
    }
}

/// Candidate MV stack for single- and compound-reference blocks (matching
/// `heifer_av1_dec::decode::inter::MvStack`).
#[derive(Clone, Default)]
pub(crate) struct MvStack {
    pub(crate) mvs: [[[i32; 2]; 2]; MAX_REF_MV_STACK_SIZE],
    weights: [u32; MAX_REF_MV_STACK_SIZE],
    pub(crate) count: usize,
    found_match: bool,
    new_mv_count: u32,
    pub(crate) new_mv_ctx: usize,
    pub(crate) zero_mv_ctx: usize,
    pub(crate) ref_mv_ctx: usize,
    pub(crate) drl_ctx: [usize; MAX_REF_MV_STACK_SIZE],
}

impl MvStack {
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

    fn add(&mut self, mv: [[i32; 2]; 2], compound: bool, weight: u32) {
        let eq = |a: &[[i32; 2]; 2]| {
            if compound { *a == mv } else { a[0] == mv[0] }
        };
        if let Some(i) = (0..self.count).find(|&i| eq(&self.mvs[i])) {
            self.weights[i] += weight;
        } else if self.count < MAX_REF_MV_STACK_SIZE {
            self.mvs[self.count] = mv;
            self.weights[self.count] = weight;
            self.count += 1;
        }
    }
}

/// Read-only view over the frame/tile MI grid needed for `find_mv_stack`.
pub(crate) struct MiGrid<'a> {
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) mi_row0: usize,
    pub(crate) mi_col0: usize,
    pub(crate) mi_stride: usize,
    pub(crate) row_start: usize,
    pub(crate) row_end: usize,
    pub(crate) col_start: usize,
    pub(crate) col_end: usize,
    pub(crate) is_inters: &'a [bool],
    pub(crate) ref_frames: &'a [[i8; 2]],
    pub(crate) mvs: &'a [[[i32; 2]; 2]],
    pub(crate) y_modes: &'a [u8],
    pub(crate) mi_sizes: &'a [u8],
}

impl MiGrid<'_> {
    #[inline]
    fn mi(&self, row: usize, col: usize) -> usize {
        (row - self.mi_row0) * self.mi_stride + col - self.mi_col0
    }

    #[inline]
    fn is_inside(&self, row: isize, col: isize) -> bool {
        col >= self.col_start as isize
            && col < self.col_end as isize
            && row >= self.row_start as isize
            && row < self.row_end as isize
    }
}

/// Rounds each component to even quarter-pel units (`allow_high_precision_mv = false`,
/// `force_integer_mv = false`).
#[inline]
pub(crate) fn lower_precision(mv: &mut [i32; 2]) {
    for v in mv {
        if *v & 1 != 0 {
            *v += if *v > 0 { -1 } else { 1 };
        }
    }
}

#[inline]
pub(crate) fn clamp_mv_row(mi_rows: usize, row: usize, bh4: usize, mv: i32, border: i32) -> i32 {
    let (row, bh4) = (row as i32, bh4 as i32);
    let to_top = -(row * 4 * 8);
    let to_bottom = (mi_rows as i32 - bh4 - row) * 4 * 8;
    mv.clamp(to_top - border, to_bottom + border)
}

#[inline]
pub(crate) fn clamp_mv_col(mi_cols: usize, col: usize, bw4: usize, mv: i32, border: i32) -> i32 {
    let (col, bw4) = (col as i32, bw4 as i32);
    let to_left = -(col * 4 * 8);
    let to_right = (mi_cols as i32 - bw4 - col) * 4 * 8;
    mv.clamp(to_left - border, to_right + border)
}

#[inline]
pub(crate) fn clamp_block_mv(
    mi_rows: usize,
    mi_cols: usize,
    row: usize,
    col: usize,
    bw4: usize,
    bh4: usize,
    mv: [i32; 2],
) -> [i32; 2] {
    let (bw, bh) = (4 * bw4 as i32, 4 * bh4 as i32);
    let (rb, cb) = (MV_BORDER + bh * 8, MV_BORDER + bw * 8);
    let mut p = [
        clamp_mv_row(mi_rows, row, bh4, mv[0], rb),
        clamp_mv_col(mi_cols, col, bw4, mv[1], cb),
    ];
    lower_precision(&mut p);
    [
        clamp_mv_row(mi_rows, row, bh4, p[0], rb),
        clamp_mv_col(mi_cols, col, bw4, p[1], cb),
    ]
}

/// Builds the single- or compound-reference MV stack matching
/// `heifer_av1_dec::decode::inter::find_mv_stack` bit for bit (IDENTITY global motion `[0, 0]`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_mv_stack(
    grid: &MiGrid<'_>,
    row: usize,
    col: usize,
    bw4: usize,
    bh4: usize,
    ref_frame: [i8; 2],
    ref_frame_sign_bias: &[bool; 8],
) -> MvStack {
    let compound = ref_frame[1] > INTRA_FRAME;
    let mut s = MvStack::default();
    let add_cand = |s: &mut MvStack, cand: usize, weight: u32| {
        if !grid.is_inters[cand] {
            return;
        }
        let refs = grid.ref_frames[cand];
        let mode = grid.y_modes[cand];
        if !compound {
            for list in 0..2 {
                if refs[list] == ref_frame[0] {
                    let mut mv = grid.mvs[cand][list];
                    lower_precision(&mut mv);
                    if has_newmv(mode) {
                        s.new_mv_count += 1;
                    }
                    s.found_match = true;
                    s.add([mv, [0; 2]], false, weight);
                }
            }
        } else if refs == ref_frame {
            let mut mvs = grid.mvs[cand];
            for mv in &mut mvs {
                lower_precision(mv);
            }
            s.found_match = true;
            s.add(mvs, true, weight);
            if has_newmv(mode) {
                s.new_mv_count += 1;
            }
        }
    };

    let scan_row = |s: &mut MvStack, delta_row: isize| {
        let end4 = bw4.min(grid.mi_cols - col).min(16);
        let (mut dr, mut dc) = (delta_row, 0isize);
        let use_step16 = bw4 >= 16;
        if delta_row.abs() > 1 {
            dr += (row & 1) as isize;
            dc = 1 - (col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let (r, c) = (row as isize + dr, col as isize + dc + i as isize);
            if !grid.is_inside(r, c) {
                break;
            }
            let cand = grid.mi(r as usize, c as usize);
            let mut len = bw4.min(usize::from(
                NUM_4X4_BLOCKS_WIDE[usize::from(grid.mi_sizes[cand])],
            ));
            if delta_row.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            add_cand(s, cand, 2 * len as u32);
            i += len;
        }
    };

    let scan_col = |s: &mut MvStack, delta_col: isize| {
        let end4 = bh4.min(grid.mi_rows - row).min(16);
        let (mut dr, mut dc) = (0isize, delta_col);
        let use_step16 = bh4 >= 16;
        if delta_col.abs() > 1 {
            dr = 1 - (row & 1) as isize;
            dc += (col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let (r, c) = (row as isize + dr + i as isize, col as isize + dc);
            if !grid.is_inside(r, c) {
                break;
            }
            let cand = grid.mi(r as usize, c as usize);
            let mut len = bh4.min(usize::from(
                NUM_4X4_BLOCKS_HIGH[usize::from(grid.mi_sizes[cand])],
            ));
            if delta_col.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            add_cand(s, cand, 2 * len as u32);
            i += len;
        }
    };

    let scan_point = |s: &mut MvStack, dr: isize, dc: isize| {
        let (r, c) = (row as isize + dr, col as isize + dc);
        if grid.is_inside(r, c) {
            let cand = grid.mi(r as usize, c as usize);
            if grid.ref_frames[cand][0] != REF_UNWRITTEN {
                add_cand(s, cand, 4);
            }
        }
    };

    scan_row(&mut s, -1);
    let mut found_above = std::mem::take(&mut s.found_match);
    scan_col(&mut s, -1);
    let mut found_left = std::mem::take(&mut s.found_match);
    if bw4.max(bh4) <= 16 {
        scan_point(&mut s, -1, bw4 as isize);
    }
    found_above |= std::mem::take(&mut s.found_match);
    let close_matches = usize::from(found_above) + usize::from(found_left);
    let num_nearest = s.count;
    let num_new = s.new_mv_count;
    for w in &mut s.weights[..num_nearest] {
        *w += REF_CAT_LEVEL;
    }

    scan_point(&mut s, -1, -1);
    found_above |= std::mem::take(&mut s.found_match);
    scan_row(&mut s, -3);
    found_above |= std::mem::take(&mut s.found_match);
    scan_col(&mut s, -3);
    found_left |= std::mem::take(&mut s.found_match);
    if bh4 > 1 {
        scan_row(&mut s, -5);
    }
    found_above |= std::mem::take(&mut s.found_match);
    if bw4 > 1 {
        scan_col(&mut s, -5);
    }
    found_left |= std::mem::take(&mut s.found_match);
    let total_matches = usize::from(found_above) + usize::from(found_left);

    s.sort(0, num_nearest);
    s.sort(num_nearest, s.count);

    if s.count < 2 {
        // extra_search(compound) with global_mv = [0, 0] and ref_frame_sign_bias.
        let mut id = [[[0i32; 2]; 2]; 2];
        let mut diff = [[[0i32; 2]; 2]; 2];
        let (mut id_count, mut diff_count) = ([0usize; 2], [0usize; 2]);
        let w4 = bw4.min(16).min(grid.mi_cols - col);
        let h4 = bh4.min(16).min(grid.mi_rows - row);
        let num4x4 = w4.min(h4);
        for pass in 0..2 {
            let mut idx = 0;
            while idx < num4x4 && s.count < 2 {
                let (r, c) = if pass == 0 {
                    (row as isize - 1, (col + idx) as isize)
                } else {
                    ((row + idx) as isize, col as isize - 1)
                };
                if !grid.is_inside(r, c) {
                    break;
                }
                let cand = grid.mi(r as usize, c as usize);
                for cand_list in 0..2 {
                    let cand_ref = grid.ref_frames[cand][cand_list];
                    if cand_ref <= INTRA_FRAME {
                        continue;
                    }
                    let cand_mv = grid.mvs[cand][cand_list];
                    let flipped = |list_ref: i8| {
                        if ref_frame_sign_bias[cand_ref as usize]
                            != ref_frame_sign_bias[list_ref as usize]
                        {
                            [-cand_mv[0], -cand_mv[1]]
                        } else {
                            cand_mv
                        }
                    };
                    if compound {
                        for list in 0..2 {
                            if cand_ref == ref_frame[list] && id_count[list] < 2 {
                                id[list][id_count[list]] = cand_mv;
                                id_count[list] += 1;
                            } else if diff_count[list] < 2 {
                                diff[list][diff_count[list]] = flipped(ref_frame[list]);
                                diff_count[list] += 1;
                            }
                        }
                    } else {
                        let mv = flipped(ref_frame[0]);
                        if !s.mvs[..s.count].iter().any(|m| m[0] == mv) {
                            s.mvs[s.count][0] = mv;
                            s.weights[s.count] = 2;
                            s.count += 1;
                        }
                    }
                }
                let size = usize::from(grid.mi_sizes[cand]);
                idx += usize::from(if pass == 0 {
                    NUM_4X4_BLOCKS_WIDE[size]
                } else {
                    NUM_4X4_BLOCKS_HIGH[size]
                });
            }
        }
        if compound {
            let mut combined = [[[0i32; 2]; 2]; 2];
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
            }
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
                s.mvs[idx][0] = [0, 0];
            }
        }
    }

    for idx in 0..s.count {
        s.drl_ctx[idx] = if idx + 1 < s.count {
            match (
                s.weights[idx] >= REF_CAT_LEVEL,
                s.weights[idx + 1] >= REF_CAT_LEVEL,
            ) {
                (true, false) => 1,
                (true, true) => 0,
                (false, _) => 2,
            }
        } else {
            0
        };
    }

    let (bw, bh) = (4 * bw4 as i32, 4 * bh4 as i32);
    for entry in &mut s.mvs[..s.count] {
        for mv in &mut entry[..1 + usize::from(compound)] {
            mv[0] = clamp_mv_row(grid.mi_rows, row, bh4, mv[0], MV_BORDER + bh * 8);
            mv[1] = clamp_mv_col(grid.mi_cols, col, bw4, mv[1], MV_BORDER + bw * 8);
        }
    }

    (s.new_mv_ctx, s.ref_mv_ctx) = match close_matches {
        0 => (total_matches.min(1), total_matches),
        1 => (3 - usize::from(num_new > 0), 2 + total_matches),
        _ => (5 - usize::from(num_new > 0), 5),
    };
    s
}

#[inline]
pub(crate) fn is_inter_ctx(
    avail_u: bool,
    avail_l: bool,
    above_intra: bool,
    left_intra: bool,
) -> usize {
    match (avail_u, avail_l) {
        (true, true) if left_intra && above_intra => 3,
        (true, true) => usize::from(left_intra || above_intra),
        (true, false) => 2 * usize::from(above_intra),
        (false, true) => 2 * usize::from(left_intra),
        (false, false) => 0,
    }
}

#[derive(Clone, Copy)]
enum RefCdfSlot {
    CompMode(usize),
    CompRefType(usize),
    UniCompRef(usize, usize),
    CompRef(usize, usize),
    CompBwdRef(usize, usize),
    SingleRef(usize, usize),
}

#[allow(clippy::too_many_arguments)]
fn ref_frame_syms(
    reference_select: bool,
    bw4: usize,
    bh4: usize,
    avail_u: bool,
    avail_l: bool,
    above_ref: [i8; 2],
    left_ref: [i8; 2],
    ref_frame: [i8; 2],
) -> ([(RefCdfSlot, usize); 6], usize) {
    let mut syms = [(RefCdfSlot::CompMode(0), 0usize); 6];
    let mut len = 0usize;
    let mut push = |slot: RefCdfSlot, val: usize| {
        syms[len] = (slot, val);
        len += 1;
    };

    let ref_count_ctx = |a: u32, b: u32| match a.cmp(&b) {
        std::cmp::Ordering::Less => 0,
        std::cmp::Ordering::Equal => 1,
        std::cmp::Ordering::Greater => 2,
    };
    let count = |frames: &[i8]| -> u32 {
        let mut c = 0u32;
        for &f in frames {
            if avail_u {
                c += above_ref.iter().filter(|&&r| r == f).count() as u32;
            }
            if avail_l {
                c += left_ref.iter().filter(|&&r| r == f).count() as u32;
            }
        }
        c
    };
    let compound = ref_frame[1] > INTRA_FRAME;
    if reference_select && bw4.min(bh4) >= 2 {
        let above_single = above_ref[1] <= INTRA_FRAME;
        let left_single = left_ref[1] <= INTRA_FRAME;
        let above_intra = above_ref[0] <= INTRA_FRAME;
        let left_intra = left_ref[0] <= INTRA_FRAME;
        let ctx = match (avail_u, avail_l) {
            (true, true) => {
                if above_single && left_single {
                    usize::from(check_backward(above_ref[0]) ^ check_backward(left_ref[0]))
                } else if above_single {
                    2 + usize::from(check_backward(above_ref[0]) || above_intra)
                } else if left_single {
                    2 + usize::from(check_backward(left_ref[0]) || left_intra)
                } else {
                    4
                }
            }
            (true, false) if above_single => usize::from(check_backward(above_ref[0])),
            (false, true) if left_single => usize::from(check_backward(left_ref[0])),
            (true, false) | (false, true) => 3,
            (false, false) => 1,
        };
        push(RefCdfSlot::CompMode(ctx), usize::from(compound));
    }

    let ctx_l12_l3g = ref_count_ctx(
        count(&[LAST_FRAME, LAST2_FRAME]),
        count(&[LAST3_FRAME, GOLDEN_FRAME]),
    );
    let ctx_l_l2 = ref_count_ctx(count(&[LAST_FRAME]), count(&[LAST2_FRAME]));
    let ctx_l3_g = ref_count_ctx(count(&[LAST3_FRAME]), count(&[GOLDEN_FRAME]));
    let ctx_b_a2_a = ref_count_ctx(
        count(&[BWDREF_FRAME, ALTREF2_FRAME]),
        count(&[ALTREF_FRAME]),
    );
    let ctx_b_a2 = ref_count_ctx(count(&[BWDREF_FRAME]), count(&[ALTREF2_FRAME]));
    let ctx_fwd_bwd = ref_count_ctx(
        count(&[LAST_FRAME, LAST2_FRAME, LAST3_FRAME, GOLDEN_FRAME]),
        count(&[BWDREF_FRAME, ALTREF2_FRAME, ALTREF_FRAME]),
    );

    if compound {
        let [above0, above1] = above_ref;
        let [left0, left1] = left_ref;
        let above_intra = above0 <= INTRA_FRAME;
        let left_intra = left0 <= INTRA_FRAME;
        let above_comp = avail_u && !above_intra && above1 > INTRA_FRAME;
        let left_comp = avail_l && !left_intra && left1 > INTRA_FRAME;
        let above_uni = above_comp && is_samedir_ref_pair(above0, above1);
        let left_uni = left_comp && is_samedir_ref_pair(left0, left1);
        let type_ctx = if avail_u && !above_intra && avail_l && !left_intra {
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
        } else if avail_u && avail_l {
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
        };

        let unidir = is_samedir_ref_pair(ref_frame[0], ref_frame[1]);
        push(RefCdfSlot::CompRefType(type_ctx), usize::from(!unidir));
        if unidir {
            if ref_frame[0] == BWDREF_FRAME {
                push(RefCdfSlot::UniCompRef(ctx_fwd_bwd, 0), 1);
            } else {
                push(RefCdfSlot::UniCompRef(ctx_fwd_bwd, 0), 0);
                let ctx1 =
                    ref_count_ctx(count(&[LAST2_FRAME]), count(&[LAST3_FRAME, GOLDEN_FRAME]));
                if ref_frame[1] == LAST2_FRAME {
                    push(RefCdfSlot::UniCompRef(ctx1, 1), 0);
                } else {
                    push(RefCdfSlot::UniCompRef(ctx1, 1), 1);
                    push(
                        RefCdfSlot::UniCompRef(ctx_l3_g, 2),
                        usize::from(ref_frame[1] == GOLDEN_FRAME),
                    );
                }
            }
        } else {
            if matches!(ref_frame[0], LAST_FRAME | LAST2_FRAME) {
                push(RefCdfSlot::CompRef(ctx_l12_l3g, 0), 0);
                push(
                    RefCdfSlot::CompRef(ctx_l_l2, 1),
                    usize::from(ref_frame[0] == LAST2_FRAME),
                );
            } else {
                push(RefCdfSlot::CompRef(ctx_l12_l3g, 0), 1);
                push(
                    RefCdfSlot::CompRef(ctx_l3_g, 2),
                    usize::from(ref_frame[0] == GOLDEN_FRAME),
                );
            }
            if matches!(ref_frame[1], BWDREF_FRAME | ALTREF2_FRAME) {
                push(RefCdfSlot::CompBwdRef(ctx_b_a2_a, 0), 0);
                push(
                    RefCdfSlot::CompBwdRef(ctx_b_a2, 1),
                    usize::from(ref_frame[1] == ALTREF2_FRAME),
                );
            } else {
                push(RefCdfSlot::CompBwdRef(ctx_b_a2_a, 0), 1);
            }
        }
    } else {
        let r = ref_frame[0];
        if check_backward(r) {
            push(RefCdfSlot::SingleRef(ctx_fwd_bwd, 0), 1);
            if r == ALTREF_FRAME {
                push(RefCdfSlot::SingleRef(ctx_b_a2_a, 1), 1);
            } else {
                push(RefCdfSlot::SingleRef(ctx_b_a2_a, 1), 0);
                push(
                    RefCdfSlot::SingleRef(ctx_b_a2, 5),
                    usize::from(r == ALTREF2_FRAME),
                );
            }
        } else {
            push(RefCdfSlot::SingleRef(ctx_fwd_bwd, 0), 0);
            if matches!(r, LAST3_FRAME | GOLDEN_FRAME) {
                push(RefCdfSlot::SingleRef(ctx_l12_l3g, 2), 1);
                push(
                    RefCdfSlot::SingleRef(ctx_l3_g, 4),
                    usize::from(r == GOLDEN_FRAME),
                );
            } else {
                push(RefCdfSlot::SingleRef(ctx_l12_l3g, 2), 0);
                push(
                    RefCdfSlot::SingleRef(ctx_l_l2, 3),
                    usize::from(r == LAST2_FRAME),
                );
            }
        }
    }
    (syms, len)
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn ref_frames_bits(
    cdf: &Cdfs,
    reference_select: bool,
    bw4: usize,
    bh4: usize,
    avail_u: bool,
    avail_l: bool,
    above_ref: [i8; 2],
    left_ref: [i8; 2],
    ref_frame: [i8; 2],
) -> f64 {
    let (syms, len) = ref_frame_syms(
        reference_select,
        bw4,
        bh4,
        avail_u,
        avail_l,
        above_ref,
        left_ref,
        ref_frame,
    );
    let mut bits = 0.0;
    for &(slot, v) in &syms[..len] {
        let slice: &[u16; 3] = match slot {
            RefCdfSlot::CompMode(c) => &cdf.comp_mode[c],
            RefCdfSlot::CompRefType(c) => &cdf.comp_ref_type[c],
            RefCdfSlot::UniCompRef(c, i) => &cdf.uni_comp_ref[c][i],
            RefCdfSlot::CompRef(c, i) => &cdf.comp_ref[c][i],
            RefCdfSlot::CompBwdRef(c, i) => &cdf.comp_bwd_ref[c][i],
            RefCdfSlot::SingleRef(c, i) => &cdf.single_ref[c][i],
        };
        bits += cdf_sym_bits(slice, v);
    }
    bits
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn encode_ref_frames(
    enc: &mut SymbolEncoder,
    cdf: &mut Cdfs,
    reference_select: bool,
    bw4: usize,
    bh4: usize,
    avail_u: bool,
    avail_l: bool,
    above_ref: [i8; 2],
    left_ref: [i8; 2],
    ref_frame: [i8; 2],
) {
    let (syms, len) = ref_frame_syms(
        reference_select,
        bw4,
        bh4,
        avail_u,
        avail_l,
        above_ref,
        left_ref,
        ref_frame,
    );
    for &(slot, v) in &syms[..len] {
        let slice: &mut [u16; 3] = match slot {
            RefCdfSlot::CompMode(c) => &mut cdf.comp_mode[c],
            RefCdfSlot::CompRefType(c) => &mut cdf.comp_ref_type[c],
            RefCdfSlot::UniCompRef(c, i) => &mut cdf.uni_comp_ref[c][i],
            RefCdfSlot::CompRef(c, i) => &mut cdf.comp_ref[c][i],
            RefCdfSlot::CompBwdRef(c, i) => &mut cdf.comp_bwd_ref[c][i],
            RefCdfSlot::SingleRef(c, i) => &mut cdf.single_ref[c][i],
        };
        enc.symbol(slice, v);
    }
}

#[inline]
pub(crate) fn inter_mode_bits(
    cdf: &Cdfs,
    stack: &MvStack,
    compound: bool,
    mode: u8,
    ref_mv_idx: usize,
) -> f64 {
    let (nc, zc, rc) = (stack.new_mv_ctx, stack.zero_mv_ctx, stack.ref_mv_ctx);
    let mut bits = if compound {
        let ctx = usize::from(COMPOUND_MODE_CTX_MAP[rc >> 1][nc.min(4)]);
        cdf_sym_bits(
            &cdf.compound_mode[ctx],
            usize::from(mode - NEAREST_NEARESTMV),
        )
    } else {
        match mode {
            NEWMV => cdf_sym_bits(&cdf.new_mv[nc], 0),
            GLOBALMV => cdf_sym_bits(&cdf.new_mv[nc], 1) + cdf_sym_bits(&cdf.zero_mv[zc], 0),
            NEARESTMV => {
                cdf_sym_bits(&cdf.new_mv[nc], 1)
                    + cdf_sym_bits(&cdf.zero_mv[zc], 1)
                    + cdf_sym_bits(&cdf.ref_mv[rc], 0)
            }
            _ => {
                cdf_sym_bits(&cdf.new_mv[nc], 1)
                    + cdf_sym_bits(&cdf.zero_mv[zc], 1)
                    + cdf_sym_bits(&cdf.ref_mv[rc], 1)
            }
        }
    };
    let range = match mode {
        NEWMV | NEW_NEWMV => 0..2,
        NEARMV | NEAR_NEARMV | NEAR_NEWMV | NEW_NEARMV => 1..3,
        _ => 0..0,
    };
    for idx in range {
        if stack.count > idx + 1 {
            let dc = stack.drl_ctx[idx];
            if ref_mv_idx == idx {
                bits += cdf_sym_bits(&cdf.drl_mode[dc], 0);
                break;
            }
            bits += cdf_sym_bits(&cdf.drl_mode[dc], 1);
        }
    }
    bits
}

#[inline]
pub(crate) fn encode_inter_mode(
    enc: &mut SymbolEncoder,
    cdf: &mut Cdfs,
    stack: &MvStack,
    compound: bool,
    mode: u8,
    ref_mv_idx: usize,
) {
    let (nc, zc, rc) = (stack.new_mv_ctx, stack.zero_mv_ctx, stack.ref_mv_ctx);
    if compound {
        let ctx = usize::from(COMPOUND_MODE_CTX_MAP[rc >> 1][nc.min(4)]);
        enc.symbol(
            &mut cdf.compound_mode[ctx],
            usize::from(mode - NEAREST_NEARESTMV),
        );
    } else {
        match mode {
            NEWMV => enc.symbol(&mut cdf.new_mv[nc], 0),
            GLOBALMV => {
                enc.symbol(&mut cdf.new_mv[nc], 1);
                enc.symbol(&mut cdf.zero_mv[zc], 0);
            }
            NEARESTMV => {
                enc.symbol(&mut cdf.new_mv[nc], 1);
                enc.symbol(&mut cdf.zero_mv[zc], 1);
                enc.symbol(&mut cdf.ref_mv[rc], 0);
            }
            _ => {
                enc.symbol(&mut cdf.new_mv[nc], 1);
                enc.symbol(&mut cdf.zero_mv[zc], 1);
                enc.symbol(&mut cdf.ref_mv[rc], 1);
            }
        }
    }
    let range = match mode {
        NEWMV | NEW_NEWMV => 0..2,
        NEARMV | NEAR_NEARMV | NEAR_NEWMV | NEW_NEARMV => 1..3,
        _ => 0..0,
    };
    for idx in range {
        if stack.count > idx + 1 {
            let dc = stack.drl_ctx[idx];
            if ref_mv_idx == idx {
                enc.symbol(&mut cdf.drl_mode[dc], 0);
                break;
            }
            enc.symbol(&mut cdf.drl_mode[dc], 1);
        }
    }
}

/// Estimates Shannon bit cost of encoding `diff` (`allow_high_precision_mv = false`, even values).
#[inline]
pub(crate) fn mv_bits(cdf: &Cdfs, diff: [i32; 2]) -> f64 {
    let joint = match (diff[0] != 0, diff[1] != 0) {
        (false, false) => 0,
        (false, true) => 1,
        (true, false) => 2,
        (true, true) => 3,
    };
    let mut bits = cdf_sym_bits(&cdf.mv_joint[0], joint);
    for (comp, &v) in diff.iter().enumerate() {
        if v == 0 {
            continue;
        }
        bits += cdf_sym_bits(&cdf.mv_sign[0][comp], usize::from(v < 0));
        let m1 = v.unsigned_abs().max(2) - 1;
        if m1 < 16 {
            bits += cdf_sym_bits(&cdf.mv_class[0][comp], 0);
            let bit = ((m1 >> 3) & 1) as usize;
            let fr = ((m1 >> 1) & 3) as usize;
            bits += cdf_sym_bits(&cdf.mv_class0_bit[0][comp], bit);
            bits += cdf_sym_bits(&cdf.mv_class0_fr[0][comp][bit], fr);
        } else {
            let class = (m1.ilog2() as usize - 3).min(10);
            bits += cdf_sym_bits(&cdf.mv_class[0][comp], class);
            let rem = m1 - (2u32 << (class + 2));
            let d = rem >> 3;
            let fr = ((rem >> 1) & 3) as usize;
            for (i, bit_cdf) in cdf.mv_bit[0][comp].iter().enumerate().take(class) {
                bits += cdf_sym_bits(bit_cdf, ((d >> i) & 1) as usize);
            }
            bits += cdf_sym_bits(&cdf.mv_fr[0][comp], fr);
        }
    }
    bits
}

/// Writes an even MV delta `diff` (`allow_high_precision_mv = false`, `ctx = 0`).
pub(crate) fn write_mv(enc: &mut SymbolEncoder, cdf: &mut Cdfs, diff: [i32; 2]) {
    let joint = match (diff[0] != 0, diff[1] != 0) {
        (false, false) => 0,
        (false, true) => 1,
        (true, false) => 2,
        (true, true) => 3,
    };
    enc.symbol(&mut cdf.mv_joint[0], joint);
    for (comp, &v) in diff.iter().enumerate() {
        if v == 0 {
            continue;
        }
        debug_assert_eq!(v & 1, 0, "allow_high_precision_mv=false requires even MV");
        enc.symbol(&mut cdf.mv_sign[0][comp], usize::from(v < 0));
        let m1 = v.unsigned_abs() - 1;
        if m1 < 16 {
            enc.symbol(&mut cdf.mv_class[0][comp], 0);
            let bit = ((m1 >> 3) & 1) as usize;
            let fr = ((m1 >> 1) & 3) as usize;
            enc.symbol(&mut cdf.mv_class0_bit[0][comp], bit);
            enc.symbol(&mut cdf.mv_class0_fr[0][comp][bit], fr);
        } else {
            let class = (m1.ilog2() as usize - 3).min(10);
            enc.symbol(&mut cdf.mv_class[0][comp], class);
            let rem = m1 - (2u32 << (class + 2));
            let d = rem >> 3;
            let fr = ((rem >> 1) & 3) as usize;
            for (i, bit_cdf) in cdf.mv_bit[0][comp].iter_mut().enumerate().take(class) {
                enc.symbol(bit_cdf, ((d >> i) & 1) as usize);
            }
            enc.symbol(&mut cdf.mv_fr[0][comp], fr);
        }
    }
}

/// Inter-predicts a `w × h` block into `out[..w * h]` using `heifer_av1_dec::predict::block_inter`
/// (with a fast integer-pel clamped copy path when both coordinates are whole samples).
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_inter_plane<S: Sample>(
    ref_buf: &RefBuffer,
    plane: usize,
    sub_x: usize,
    sub_y: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    mv: [i32; 2],
    out: &mut Plane<S>,
) {
    match &ref_buf.planes {
        RefPlanes::U8(p) => predict_inter_plane_ref(
            &p[plane],
            ref_buf.widths[plane],
            ref_buf.heights[plane],
            ref_buf.bit_depth,
            plane,
            sub_x,
            sub_y,
            x,
            y,
            w,
            h,
            mv,
            out,
        ),
        RefPlanes::U16(p) => predict_inter_plane_ref(
            &p[plane],
            ref_buf.widths[plane],
            ref_buf.heights[plane],
            ref_buf.bit_depth,
            plane,
            sub_x,
            sub_y,
            x,
            y,
            w,
            h,
            mv,
            out,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn predict_inter_plane_ref<R: Sample, S: Sample>(
    src: &Plane<R>,
    ref_w: usize,
    ref_h: usize,
    bit_depth: u32,
    plane: usize,
    sub_x: usize,
    sub_y: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    mv: [i32; 2],
    out: &mut Plane<S>,
) {
    let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
    let last_x = ref_w as i32 - 1;
    let last_y = ref_h as i32 - 1;
    let max = (1i32 << bit_depth) - 1;
    let start_x = ((x as i32) << 10) + (((2 * mv[1]) >> sx) << 6) + 32;
    let start_y = ((y as i32) << 10) + (((2 * mv[0]) >> sy) << 6) + 32;

    if (start_x | start_y) & 1023 == 32 {
        let base_x = start_x >> 10;
        let base_y = start_y >> 10;
        if base_x >= 0 && base_x + w as i32 <= last_x + 1 {
            let bx = base_x as usize;
            for r in 0..h {
                let ry = (base_y + r as i32).clamp(0, last_y) as usize;
                let dst_i = out.idx(x, y + r);
                for (d, &s) in out.data[dst_i..dst_i + w]
                    .iter_mut()
                    .zip(&src.data[ry * src.stride + bx..][..w])
                {
                    *d = S::from_i32(s.to_i32());
                }
            }
        } else {
            for r in 0..h {
                let ry = (base_y + r as i32).clamp(0, last_y) as usize;
                let row = &src.data[ry * src.stride..];
                let dst_i = out.idx(x, y + r);
                for c in 0..w {
                    let rx = (base_x + c as i32).clamp(0, last_x) as usize;
                    out.data[dst_i + c] = S::from_i32(row[rx].to_i32());
                }
            }
        }
        return;
    }

    let rounds = if bit_depth == 12 { [5, 9] } else { [3, 11] };
    let pred = predict::block_inter(
        &src.data,
        src.stride,
        last_x,
        last_y,
        start_x,
        start_y,
        1 << 10,
        1 << 10,
        w,
        h,
        [0, 0],
        rounds,
    );
    for r in 0..h {
        let dst_i = out.idx(x, y + r);
        for c in 0..w {
            out.data[dst_i + c] = S::from_i32_clamped(pred[r * w + c], max);
        }
    }
}

/// Distance weights for `COMPOUND_DISTANCE` (§7.11.3.15): `(FwdWeight, BckWeight)`.
pub(crate) fn distance_weights(
    ref_order_hints: &[u8; 8],
    order_hint: u8,
    ref_frame: [i8; 2],
) -> (i32, i32) {
    let dist = |r: i8| {
        crate::headers::relative_dist_7(ref_order_hints[r as usize], order_hint)
            .abs()
            .clamp(0, 31)
    };
    let (d0, d1) = (dist(ref_frame[1]), dist(ref_frame[0]));
    let order = usize::from(d0 <= d1);
    let i = if d0 == 0 || d1 == 0 {
        3
    } else {
        (0..3)
            .find(|&i| {
                let c0 = i32::from(QUANT_DIST_WEIGHT[i][order]);
                let c1 = i32::from(QUANT_DIST_WEIGHT[i][1 - order]);
                if order == 1 {
                    d0 * c0 > d1 * c1
                } else {
                    d0 * c0 < d1 * c1
                }
            })
            .unwrap_or(3)
    };
    (
        i32::from(QUANT_DIST_LOOKUP[i][order]),
        i32::from(QUANT_DIST_LOOKUP[i][1 - order]),
    )
}

/// Context for the `compound_idx` symbol (`heifer_av1_dec::decode::inter::compound_idx_ctx`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compound_idx_ctx(
    ref_order_hints: &[u8; 8],
    order_hint: u8,
    ref_frame: [i8; 2],
    avail_u: bool,
    avail_l: bool,
    above_ref: [i8; 2],
    left_ref: [i8; 2],
    above_cidx: u8,
    left_cidx: u8,
) -> usize {
    let dist =
        |r: i8| crate::headers::relative_dist_7(ref_order_hints[r as usize], order_hint).abs();
    let mut ctx = if dist(ref_frame[0]) == dist(ref_frame[1]) {
        3
    } else {
        0
    };
    let mut add = |avail: bool, refs: [i8; 2], cidx: u8| {
        if avail {
            if refs[1] > INTRA_FRAME {
                ctx += usize::from(cidx);
            } else if refs[0] == ALTREF_FRAME {
                ctx += 1;
            }
        }
    };
    add(avail_u, above_ref, above_cidx);
    add(avail_l, left_ref, left_cidx);
    ctx
}

/// Compound inter-prediction (`COMPOUND_AVERAGE`, matching `heifer_av1_dec::decode::mc`) of a
/// `w × h` block using references `refs = [ref0, ref1]` and `mvs = [mv0, mv1]`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_compound_plane<S: Sample>(
    refs: [&RefBuffer; 2],
    plane: usize,
    sub_x: usize,
    sub_y: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    mvs: [[i32; 2]; 2],
    out: &mut Plane<S>,
) {
    predict_compound_plane_weighted(refs, plane, sub_x, sub_y, x, y, w, h, mvs, None, out);
}

/// Compound inter-prediction with optional `COMPOUND_DISTANCE` weights `(fwd, bck)` summing to 16.
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_compound_plane_weighted<S: Sample>(
    refs: [&RefBuffer; 2],
    plane: usize,
    sub_x: usize,
    sub_y: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    mvs: [[i32; 2]; 2],
    weights: Option<(i32, i32)>,
    out: &mut Plane<S>,
) {
    match (&refs[0].planes, &refs[1].planes) {
        (RefPlanes::U8(p0), RefPlanes::U8(p1)) => predict_compound_plane_typed(
            [&p0[plane], &p1[plane]],
            refs,
            plane,
            sub_x,
            sub_y,
            x,
            y,
            w,
            h,
            mvs,
            weights,
            out,
        ),
        (RefPlanes::U16(p0), RefPlanes::U16(p1)) => predict_compound_plane_typed(
            [&p0[plane], &p1[plane]],
            refs,
            plane,
            sub_x,
            sub_y,
            x,
            y,
            w,
            h,
            mvs,
            weights,
            out,
        ),
        _ => unreachable!("reference planes share sequence bit depth"),
    }
}

#[allow(clippy::too_many_arguments)]
fn predict_compound_plane_typed<R: Sample, S: Sample>(
    ref_planes: [&Plane<R>; 2],
    refs: [&RefBuffer; 2],
    plane: usize,
    sub_x: usize,
    sub_y: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    mvs: [[i32; 2]; 2],
    weights: Option<(i32, i32)>,
    out: &mut Plane<S>,
) {
    let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
    let bd = refs[0].bit_depth;
    let max = (1i32 << bd) - 1;
    let rounds = if bd == 12 { [5, 7] } else { [3, 7] };
    let post = 14 - (rounds[0] + rounds[1]);

    let start_pos = |mv: [i32; 2]| {
        (
            ((x as i32) << 10) + (((2 * mv[1]) >> sx) << 6) + 32,
            ((y as i32) << 10) + (((2 * mv[0]) >> sy) << 6) + 32,
        )
    };
    let (sx0, sy0) = start_pos(mvs[0]);
    let (sx1, sy1) = start_pos(mvs[1]);
    if ((sx0 | sy0 | sx1 | sy1) & 1023) == 32 {
        let bx0 = sx0 >> 10;
        let by0 = sy0 >> 10;
        let bx1 = sx1 >> 10;
        let by1 = sy1 >> 10;
        let p0 = ref_planes[0];
        let p1 = ref_planes[1];
        let (lx0, ly0) = (
            refs[0].widths[plane] as i32 - 1,
            refs[0].heights[plane] as i32 - 1,
        );
        let (lx1, ly1) = (
            refs[1].widths[plane] as i32 - 1,
            refs[1].heights[plane] as i32 - 1,
        );
        for r in 0..h {
            let r0 = &p0.data[(by0 + r as i32).clamp(0, ly0) as usize * p0.stride..];
            let r1 = &p1.data[(by1 + r as i32).clamp(0, ly1) as usize * p1.stride..];
            let dst_i = out.idx(x, y + r);
            if let Some((fwd, bck)) = weights {
                for c in 0..w {
                    let s0 = r0[(bx0 + c as i32).clamp(0, lx0) as usize].to_i32();
                    let s1 = r1[(bx1 + c as i32).clamp(0, lx1) as usize].to_i32();
                    out.data[dst_i + c] = S::from_i32_clamped((fwd * s0 + bck * s1 + 8) >> 4, max);
                }
            } else {
                for c in 0..w {
                    let s0 = r0[(bx0 + c as i32).clamp(0, lx0) as usize].to_i32();
                    let s1 = r1[(bx1 + c as i32).clamp(0, lx1) as usize].to_i32();
                    out.data[dst_i + c] = S::from_i32_clamped((s0 + s1 + 1) >> 1, max);
                }
            }
        }
        return;
    }

    let raw = [0usize, 1].map(|i| {
        let src = ref_planes[i];
        let last_x = refs[i].widths[plane] as i32 - 1;
        let last_y = refs[i].heights[plane] as i32 - 1;
        let (st_x, st_y) = start_pos(mvs[i]);
        predict::block_inter(
            &src.data,
            src.stride,
            last_x,
            last_y,
            st_x,
            st_y,
            1 << 10,
            1 << 10,
            w,
            h,
            [0, 0],
            rounds,
        )
    });
    let (fwd, bck, shift, round) = match weights {
        Some((f, b)) => (f, b, post + 4, 1i32 << (post + 3)),
        None => (1, 1, post + 1, 1i32 << post),
    };
    for r in 0..h {
        let dst_i = out.idx(x, y + r);
        for c in 0..w {
            let idx = r * w + c;
            let avg = (fwd * raw[0][idx] + bck * raw[1][idx] + round) >> shift;
            out.data[dst_i + c] = S::from_i32_clamped(avg, max);
        }
    }
}

/// Fast coarse frame-wide translation estimator returning `[dy * 8, dx * 8]` for initial MV hints.
pub(crate) fn estimate_global_mv<S: Sample>(
    src_y: &Plane<S>,
    ref_buf: &RefBuffer,
    max_disp: i32,
) -> [i32; 2] {
    match &ref_buf.planes {
        RefPlanes::U8(p) => estimate_global_mv_typed(
            src_y,
            &p[0],
            ref_buf.widths[0],
            ref_buf.heights[0],
            max_disp,
        ),
        RefPlanes::U16(p) => estimate_global_mv_typed(
            src_y,
            &p[0],
            ref_buf.widths[0],
            ref_buf.heights[0],
            max_disp,
        ),
    }
}

fn estimate_global_mv_typed<S: Sample, R: Sample>(
    src_y: &Plane<S>,
    ref_y: &Plane<R>,
    rw: usize,
    rh: usize,
    max_disp: i32,
) -> [i32; 2] {
    if rw < 32 || rh < 32 {
        return [0, 0];
    }
    // Sample central 50%..75% to avoid border cropping/uncovering artifacts.
    let x0 = rw / 6;
    let y0 = rh / 6;
    let cw = (rw * 2 / 3).max(16);
    let ch = (rh * 2 / 3).max(16);
    let coarse_sad = |dy: i32, dx: i32| -> u64 {
        let mut sum = 0u64;
        for py in (y0..y0 + ch).step_by(8) {
            let ry = (py as i32 + dy).clamp(0, rh as i32 - 1) as usize;
            let srow = &src_y.data[src_y.idx(0, py)..];
            let rrow = &ref_y.data[ry * ref_y.stride..];
            for px in (x0..x0 + cw).step_by(8) {
                let rx = (px as i32 + dx).clamp(0, rw as i32 - 1) as usize;
                sum += u64::from(srow[px].to_i32().abs_diff(rrow[rx].to_i32()));
            }
        }
        sum
    };
    let mut best_d = [0i32, 0i32];
    let mut best_sad = coarse_sad(0, 0);
    const DIRS8: [[i32; 2]; 8] = [
        [-1, 0],
        [1, 0],
        [0, -1],
        [0, 1],
        [-1, -1],
        [-1, 1],
        [1, -1],
        [1, 1],
    ];
    for step in [32i32, 16, 8, 4, 2, 1] {
        for _ in 0..4 {
            let mut improved = false;
            let base = best_d;
            for dir in DIRS8 {
                let ny = (base[0] + dir[0] * step).clamp(-max_disp, max_disp);
                let nx = (base[1] + dir[1] * step).clamp(-max_disp, max_disp);
                if [ny, nx] == base {
                    continue;
                }
                let s = coarse_sad(ny, nx);
                if s < best_sad {
                    best_sad = s;
                    best_d = [ny, nx];
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }
    [best_d[0] * 8, best_d[1] * 8]
}

/// Fast integer-pel SAD between `src` at `(x, y)` and clamped `ref_plane` shifted by `(dy, dx)`.
#[allow(clippy::too_many_arguments)]
fn integer_sad<S: Sample, R: Sample>(
    src: &Plane<S>,
    ref_p: &Plane<R>,
    ref_w: usize,
    ref_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    dy: i32,
    dx: i32,
    sub_step: usize,
) -> u64 {
    let last_x = ref_w as i32 - 1;
    let last_y = ref_h as i32 - 1;
    let bx = x as i32 + dx;
    let by = y as i32 + dy;
    let mut sum = 0u64;
    if bx >= 0 && bx + w as i32 <= ref_w as i32 {
        let ux = bx as usize;
        for r in (0..h).step_by(sub_step) {
            let ry = (by + r as i32).clamp(0, last_y) as usize;
            let sr = &src.data[src.idx(x, y + r)..][..w];
            let rr = &ref_p.data[ry * ref_p.stride + ux..][..w];
            for (&a, &b) in sr.iter().zip(rr) {
                sum += u64::from(a.to_i32().abs_diff(b.to_i32()));
            }
        }
    } else {
        for r in (0..h).step_by(sub_step) {
            let ry = (by + r as i32).clamp(0, last_y) as usize;
            let sr = &src.data[src.idx(x, y + r)..][..w];
            let rr = &ref_p.data[ry * ref_p.stride..];
            for (c, &a) in sr.iter().enumerate() {
                let rx = (bx + c as i32).clamp(0, last_x) as usize;
                sum += u64::from(a.to_i32().abs_diff(rr[rx].to_i32()));
            }
        }
    }
    if sub_step > 1 {
        sum * sub_step as u64
    } else {
        sum
    }
}

/// Estimates a clamped even quarter-pel motion vector `[drow, dcol]` (in 1/8-pel units) for
/// block `(row, col, bw4, bh4)` minimizing `SAD + lambda_sad * mv_bits(mv - pred_mv)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn estimate_mv<S: Sample>(
    src_y: &Plane<S>,
    ref_buf: &RefBuffer,
    cdf: &Cdfs,
    mi_rows: usize,
    mi_cols: usize,
    row: usize,
    col: usize,
    bw4: usize,
    bh4: usize,
    stack: &MvStack,
    pred_mv: [i32; 2],
    hint_mv: [i32; 2],
    lambda_sad: f64,
    speed: SpeedPreset,
) -> [i32; 2] {
    match &ref_buf.planes {
        RefPlanes::U8(p) => estimate_mv_typed(
            src_y, ref_buf, &p[0], cdf, mi_rows, mi_cols, row, col, bw4, bh4, stack, pred_mv,
            hint_mv, lambda_sad, speed,
        ),
        RefPlanes::U16(p) => estimate_mv_typed(
            src_y, ref_buf, &p[0], cdf, mi_rows, mi_cols, row, col, bw4, bh4, stack, pred_mv,
            hint_mv, lambda_sad, speed,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn estimate_mv_typed<S: Sample, R: Sample>(
    src_y: &Plane<S>,
    ref_buf: &RefBuffer,
    ref_y: &Plane<R>,
    cdf: &Cdfs,
    mi_rows: usize,
    mi_cols: usize,
    row: usize,
    col: usize,
    bw4: usize,
    bh4: usize,
    stack: &MvStack,
    pred_mv: [i32; 2],
    hint_mv: [i32; 2],
    lambda_sad: f64,
    speed: SpeedPreset,
) -> [i32; 2] {
    let x = col * 4;
    let y = row * 4;
    let w = bw4 * 4;
    let h = bh4 * 4;
    let (rw, rh) = (ref_buf.widths[0], ref_buf.heights[0]);
    let sub_step = if h >= 32 { 2 } else { 1 };
    let max_disp = match speed {
        SpeedPreset::Fast => 64i32,
        SpeedPreset::Medium | SpeedPreset::Thorough => 128i32,
        SpeedPreset::Slow => 160i32,
    };

    let int_cost = |dy: i32, dx: i32| -> (f64, [i32; 2]) {
        let mv = clamp_block_mv(mi_rows, mi_cols, row, col, bw4, bh4, [dy * 8, dx * 8]);
        let sad = integer_sad(src_y, ref_y, rw, rh, x, y, w, h, dy, dx, sub_step) as f64;
        let bits = mv_bits(cdf, [mv[0] - pred_mv[0], mv[1] - pred_mv[1]]);
        (sad + lambda_sad * bits, mv)
    };

    let (mut best_cost, mut best_mv) = int_cost(0, 0);
    let mut best_d = [0i32, 0i32];

    for cand in [pred_mv, hint_mv]
        .into_iter()
        .chain(stack.mvs[..stack.count.min(3)].iter().map(|e| e[0]))
    {
        let dy = ((cand[0] + 4) >> 3).clamp(-max_disp, max_disp);
        let dx = ((cand[1] + 4) >> 3).clamp(-max_disp, max_disp);
        if [dy, dx] == best_d {
            continue;
        }
        let (c, mv) = int_cost(dy, dx);
        if c < best_cost {
            best_cost = c;
            best_mv = mv;
            best_d = [dy, dx];
        }
    }

    let steps: &[i32] = match speed {
        SpeedPreset::Fast => &[16, 8, 4, 2, 1],
        SpeedPreset::Medium | SpeedPreset::Thorough => &[32, 16, 8, 4, 2, 1],
        SpeedPreset::Slow => &[64, 32, 16, 8, 4, 2, 1],
    };
    const DIRS8: [[i32; 2]; 8] = [
        [-1, 0],
        [1, 0],
        [0, -1],
        [0, 1],
        [-1, -1],
        [-1, 1],
        [1, -1],
        [1, 1],
    ];
    for &step in steps {
        let max_iters = if step >= 16 { 5 } else { 3 };
        let dirs = if step >= 4 { &DIRS8[..] } else { &DIRS8[..4] };
        for _ in 0..max_iters {
            let mut improved = false;
            let base = best_d;
            for &dir in dirs {
                let ny = (base[0] + dir[0] * step).clamp(-max_disp, max_disp);
                let nx = (base[1] + dir[1] * step).clamp(-max_disp, max_disp);
                if [ny, nx] == base {
                    continue;
                }
                let (c, mv) = int_cost(ny, nx);
                if c < best_cost {
                    best_cost = c;
                    best_mv = mv;
                    best_d = [ny, nx];
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }

    // Half-pel (and quarter-pel on Slow) refinement around integer winner.
    if speed != SpeedPreset::Fast {
        let mut pred_plane = Plane {
            data: vec![S::ZERO; w * h],
            stride: w,
            x0: x,
            y0: y,
        };
        let eval_subpel = |cand_mv: [i32; 2], best: &mut (f64, [i32; 2]), tmp: &mut Plane<S>| {
            let mv = clamp_block_mv(mi_rows, mi_cols, row, col, bw4, bh4, cand_mv);
            if mv == best.1 {
                return;
            }
            predict_inter_plane(ref_buf, 0, 0, 0, x, y, w, h, mv, tmp);
            let mut sad = 0u64;
            for r in (0..h).step_by(sub_step) {
                let sr = &src_y.data[src_y.idx(x, y + r)..][..w];
                let pr = &tmp.data[r * w..][..w];
                for (&a, &b) in sr.iter().zip(pr) {
                    sad += u64::from(a.to_i32().abs_diff(b.to_i32()));
                }
            }
            let sad = (sad * sub_step as u64) as f64;
            let bits = mv_bits(cdf, [mv[0] - pred_mv[0], mv[1] - pred_mv[1]]);
            let c = sad + lambda_sad * bits;
            if c < best.0 {
                *best = (c, mv);
            }
        };
        let mut best = (best_cost, best_mv);
        let center_hp = best.1;
        for dir in [
            [-4, 0],
            [4, 0],
            [0, -4],
            [0, 4],
            [-4, -4],
            [-4, 4],
            [4, -4],
            [4, 4],
        ] {
            eval_subpel(
                [center_hp[0] + dir[0], center_hp[1] + dir[1]],
                &mut best,
                &mut pred_plane,
            );
        }
        if speed == SpeedPreset::Slow {
            let center_qp = best.1;
            for dir in [[-2, 0], [2, 0], [0, -2], [0, 2]] {
                eval_subpel(
                    [center_qp[0] + dir[0], center_qp[1] + dir[1]],
                    &mut best,
                    &mut pred_plane,
                );
            }
        }
        best_mv = best.1;
    }

    best_mv
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_av1_dec::SymbolDecoder;

    fn read_mv_test(sd: &mut SymbolDecoder<'_>, cdf: &mut Cdfs, ctx: usize) -> [i32; 2] {
        let joint = sd.read_symbol(&mut cdf.mv_joint[ctx]).unwrap();
        let mut diff = [0i32; 2];
        for comp in 0..2 {
            let present = match comp {
                0 => joint == 2 || joint == 3,
                _ => joint == 1 || joint == 3,
            };
            if !present {
                continue;
            }
            let sign = sd.read_symbol(&mut cdf.mv_sign[ctx][comp]).unwrap() == 1;
            let class = sd.read_symbol(&mut cdf.mv_class[ctx][comp]).unwrap();
            let mag = if class == 0 {
                let bit = sd.read_symbol(&mut cdf.mv_class0_bit[ctx][comp]).unwrap();
                let fr = sd
                    .read_symbol(&mut cdf.mv_class0_fr[ctx][comp][bit])
                    .unwrap();
                (((bit << 3) | (fr << 1) | 1) + 1) as i32
            } else {
                let mut d = 0usize;
                for (i, bit_cdf) in cdf.mv_bit[ctx][comp].iter_mut().enumerate().take(class) {
                    d |= sd.read_symbol(bit_cdf).unwrap() << i;
                }
                let fr = sd.read_symbol(&mut cdf.mv_fr[ctx][comp]).unwrap();
                ((2 << (class + 2)) + ((d << 3) | (fr << 1) | 1) + 1) as i32
            };
            diff[comp] = if sign { -mag } else { mag };
        }
        diff
    }

    #[test]
    fn mv_round_trips_with_decoder() {
        let samples: &[[i32; 2]] = &[
            [0, 0],
            [2, 0],
            [0, -2],
            [4, -6],
            [-14, 16],
            [18, -32],
            [34, -64],
            [66, -128],
            [-256, 510],
            [1024, -2048],
            [4096, -8190],
            [-16382, 16382],
        ];
        let mut enc_cdf = Cdfs::new(0);
        let mut enc = SymbolEncoder::new(false);
        for &d in samples {
            write_mv(&mut enc, &mut enc_cdf, d);
        }
        let bytes = enc.finish();

        let mut dec_cdf = Cdfs::new(0);
        let mut sd = SymbolDecoder::new(&bytes, false).unwrap();
        for &expected in samples {
            let decoded = read_mv_test(&mut sd, &mut dec_cdf, 0);
            assert_eq!(decoded, expected, "MV round-trip mismatch for {expected:?}");
        }
    }
}
