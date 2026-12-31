//! In-loop filters (H.265 §8.7): deblocking filter, then sample adaptive offset (SAO).
//!
//! Both run on the whole picture after all coding units have been reconstructed. The boundary
//! strength of each edge (§8.7.2.4) comes from the prediction mode, the coded residual and the
//! motion on both sides.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use crate::Cancel;
use crate::inter::{ColMotion, MotionField};
use crate::params::{Pps, Sps};
use crate::recon::{Lane, PlaneSample};
use crate::scan::CtbLayout;
use crate::syntax::{SaoParams, reset_grid};

/// Per-slice parameters used by the filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceFilterParams {
    /// `slice_deblocking_filter_disabled_flag`.
    pub deblocking_disabled: bool,
    /// `slice_beta_offset_div2`.
    pub beta_offset_div2: i8,
    /// `slice_tc_offset_div2`.
    pub tc_offset_div2: i8,
    /// `slice_loop_filter_across_slices_enabled_flag`.
    pub loop_filter_across_slices: bool,
}

impl SliceFilterParams {
    /// What its thresholds depend on.
    fn offsets(&self) -> (i8, i8) {
        (self.beta_offset_div2, self.tc_offset_div2)
    }
}

/// Information collected during reconstruction, at 4×4 luma granularity.
#[derive(Debug, Clone, Default)]
pub struct FilterInfo {
    /// Width of the grid (in 4×4 units).
    pub w4: usize,
    /// Height of the grid (in 4×4 units).
    pub h4: usize,
    /// Bit 0: transform/coding block edge on the left of the unit; bit 1: on the top. Bits 2
    /// and 3: the same for prediction block edges.
    pub edges: Vec<u8>,
    /// The unit belongs to an intra coding unit.
    pub intra: Vec<bool>,
    /// The unit belongs to a luma transform block with non-zero coefficients of an inter coding unit:
    /// the edges of the intra ones do not depend on it.
    pub coded: Vec<bool>,
    /// Motion of the unit, for the boundary strength of inter blocks.
    pub motion: Vec<EdgeMotion>,
    /// `QpY` of the coding unit covering each unit.
    pub qp_y: Vec<i8>,
    /// Samples that must not be modified by filters (PCM with loop filter disabled, or
    /// transquant bypass).
    pub no_filter: Vec<bool>,
    /// The unit belongs to a coding unit in palette mode, whose samples the deblocking filter
    /// leaves alone, unlike SAO. Empty without any.
    pub(crate) palette: Vec<bool>,
    /// Index into `slices` of the slice covering each unit (in decoding order).
    pub slice: Vec<u16>,
    /// Parameters of each slice, in decoding order.
    pub slices: Vec<SliceFilterParams>,
    /// SAO parameters per CTB, raster order.
    pub sao: Vec<SaoParams>,
}

impl FilterInfo {
    /// Starts a picture. [`reset_grids`](Self::reset_grids) follows, before the first block.
    pub(crate) fn start(&mut self, sps: &Sps) {
        self.w4 = sps.pic_width_in_luma_samples.div_ceil(4) as usize;
        self.h4 = sps.pic_height_in_luma_samples.div_ceil(4) as usize;
        self.motion.clear();
        self.palette.clear();
        self.slices.clear();
    }

    /// Clears and sizes what each block sets, for a picture of `ctbs` CTBs.
    pub(crate) fn reset_grids(&mut self, ctbs: usize) {
        let n = self.w4 * self.h4;
        reset_grid(&mut self.edges, n);
        self.intra.clear();
        self.intra.resize(n, true);
        reset_grid(&mut self.coded, n);
        reset_grid(&mut self.qp_y, n);
        reset_grid(&mut self.no_filter, n);
        reset_grid(&mut self.slice, n);
        reset_grid(&mut self.sao, ctbs);
    }

    /// The motion of every 4×4 luma block, for the pictures that use this one as collocated picture.
    pub(crate) fn into_motion(self, poc: i32) -> MotionField {
        let mut motion: Vec<_> = self.motion.iter().map(|m| m.collocated(poc)).collect();
        motion.resize(self.w4 * self.h4, ColMotion::INTRA);
        MotionField::from_blocks(self.w4, motion, poc)
    }

    /// The motion that the pictures that use this one as collocated picture read.
    pub(crate) fn collocated(&self, poc: i32) -> MotionField {
        let motion = MotionField::by_lines(self.w4 as u32 * 4, self.h4 as u32 * 4, poc);
        motion.add_lines(0, u32::MAX, &self.motion);
        motion
    }

    /// Whether the deblocking filter keeps the samples of a unit.
    #[inline]
    fn is_kept(&self, unit: usize) -> bool {
        self.no_filter.get(unit) == Some(&true) || self.palette.get(unit) == Some(&true)
    }

    fn at(&self, x: u32, y: u32) -> usize {
        (y as usize >> 2) * self.w4 + (x as usize >> 2)
    }

    /// The last line of units: what deblocking the edge below them reads.
    pub(crate) fn last_units(&self) -> Self {
        let start = self.qp_y.len() - self.w4;
        Self {
            intra: self.intra[start..].to_vec(),
            coded: self.coded[start..].to_vec(),
            motion: self.motion.get(start..).unwrap_or_default().to_vec(),
            qp_y: self.qp_y[start..].to_vec(),
            no_filter: self.no_filter[start..].to_vec(),
            ..Self::default()
        }
    }

    /// Puts the units given by [`last_units`](Self::last_units) from unit `start` on.
    pub(crate) fn set_units(&mut self, start: usize, units: &Self) {
        let line = start..start + self.w4;
        self.intra[line.clone()].copy_from_slice(&units.intra);
        self.coded[line.clone()].copy_from_slice(&units.coded);
        self.qp_y[line.clone()].copy_from_slice(&units.qp_y);
        self.no_filter[line.clone()].copy_from_slice(&units.no_filter);
        // Only P and B blocks have motion.
        if !self.motion.is_empty() && !units.motion.is_empty() {
            self.motion[line].copy_from_slice(&units.motion);
        }
    }
}

/// Motion of a 4×4 unit as the deblocking filter compares it: the vectors and the POC of the
/// pictures they point to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EdgeMotion {
    pub mv: [[i16; 2]; 2],
    refs: [Reference; 2],
}

/// The picture that a vector points to: its POC but for its two highest bits, whether it is a
/// long-term reference, and whether there is a vector at all. 0 without one.
type Reference = u32;
const USED: Reference = 1;
const LONG_TERM: Reference = 2;

impl EdgeMotion {
    /// `refs` are the POC of the pictures, and whether they are long-term references.
    pub(crate) fn new(mv: [[i16; 2]; 2], refs: [Option<(i32, bool)>; 2]) -> Self {
        let reference =
            |(poc, long_term)| (poc as u32) << 2 | if long_term { LONG_TERM } else { 0 } | USED;
        Self {
            mv: [0, 1].map(|l| if refs[l].is_some() { mv[l] } else { [0; 2] }),
            refs: refs.map(|r| r.map_or(0, reference)),
        }
    }

    /// The same for the pictures after that one, whose POC is `poc`: it tells the bits left out, as
    /// references are less than 2^15 pictures away.
    pub(crate) fn collocated(self, poc: i32) -> ColMotion {
        let known = |r: Reference| r & USED != 0;
        let of = |r: Reference| {
            let away = (r & !3).wrapping_sub((poc as u32) << 2) as i32 >> 2;
            poc.wrapping_add(away)
        };
        ColMotion {
            mv: self.mv,
            ref_poc: self.refs.map(|r| known(r).then(|| of(r))),
            ref_lt: self.refs.map(|r| r & LONG_TERM != 0),
        }
    }
}

/// Boundary strength of the edge between units `p` and `iq` (§8.7.2.4); `transform_edge` and
/// `prediction_edge` tell whether it is one of a transform block, and of a prediction block.
#[inline]
fn boundary_strength(
    info: &FilterInfo,
    ip: usize,
    iq: usize,
    transform_edge: bool,
    prediction_edge: bool,
) -> i32 {
    if info.intra[ip] || info.intra[iq] {
        return 2;
    }
    if transform_edge && (info.coded[ip] || info.coded[iq]) {
        return 1;
    }
    // A prediction block has the same motion everywhere.
    if info.motion.is_empty() || !prediction_edge {
        return 0;
    }
    motion_strength(info.motion[ip], info.motion[iq])
}

/// Boundary strength between two inter blocks from their motion (§8.7.2.4): 1 when they use
/// different reference pictures, a different number of vectors, or vectors at least one
/// integer sample apart; 0 otherwise.
#[inline]
fn motion_strength(p: EdgeMotion, q: EdgeMotion) -> i32 {
    if p == q && p.refs != [0; 2] {
        return 0;
    }
    let far = |a: [i16; 2], b: [i16; 2]| {
        (i32::from(a[0]) - i32::from(b[0])).abs() >= 4
            || (i32::from(a[1]) - i32::from(b[1])).abs() >= 4
    };
    // The (picture, vector) pairs of the lists used, without allocating.
    let vectors = |m: &EdgeMotion| {
        let mut v = [(0, [0i16; 2]); 2];
        let mut n = 0;
        for l in 0..2 {
            if m.refs[l] != 0 {
                v[n] = (m.refs[l] & !LONG_TERM, m.mv[l]);
                n += 1;
            }
        }
        (v, n)
    };
    let ((vp, np), (vq, nq)) = (vectors(&p), vectors(&q));
    match (&vp[..np], &vq[..nq]) {
        ([a], [b]) => i32::from(a.0 != b.0 || far(a.1, b.1)),
        ([a0, a1], [b0, b1]) => {
            let mut pocs_p = [a0.0, a1.0];
            let mut pocs_q = [b0.0, b1.0];
            pocs_p.sort_unstable();
            pocs_q.sort_unstable();
            if pocs_p != pocs_q {
                return 1;
            }
            if a0.0 != a1.0 {
                // Two different pictures: compare the vectors pointing at the same one.
                let (q_same, q_other) = if a0.0 == b0.0 { (b0, b1) } else { (b1, b0) };
                i32::from(far(a0.1, q_same.1) || far(a1.1, q_other.1))
            } else {
                // Both vectors point at the same picture: either pairing may match.
                i32::from(
                    (far(a0.1, b0.1) || far(a1.1, b1.1)) && (far(a0.1, b1.1) || far(a1.1, b0.1)),
                )
            }
        }
        _ => 1,
    }
}

/// `β′` for Q = 16..=51 (Table 8-12); 0 below 16.
const BETA_TABLE: [i32; 36] = [
    6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42,
    44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64,
];

/// `tC′` for Q = 18..=53 (Table 8-12); 0 below 18.
const TC_TABLE: [i32; 36] = [
    1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 9, 10, 11, 13,
    14, 16, 18, 20, 22, 24,
];

fn beta_prime(q: i32) -> i32 {
    if q < 16 {
        0
    } else {
        BETA_TABLE[(q - 16) as usize]
    }
}

fn tc_prime(q: i32) -> i32 {
    if q < 18 {
        0
    } else {
        TC_TABLE[(q - 18) as usize]
    }
}

/// Chroma QP mapping (Table 8-10) for `ChromaArrayType` 1, `Min(qPi, 51)` otherwise.
pub(crate) fn chroma_qp(qpi: i32, chroma_array_type: u8) -> i32 {
    if chroma_array_type != 1 {
        return qpi.min(51);
    }
    match qpi {
        ..30 => qpi,
        30..=43 => [29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37][(qpi - 30) as usize],
        _ => qpi - 6,
    }
}

/// Runs `work` on every job, on the threads of `ctx` and until it is cancelled. The calling thread
/// works with `state`, the others with one of their own.
fn run_jobs<J: Send, S: Default>(
    ctx: FilterContext<'_>,
    jobs: Vec<J>,
    state: &mut S,
    work: impl Fn(&mut S, J) + Sync,
) {
    let threads = ctx.threads.min(jobs.len());
    let jobs = jobs.into_iter().take_while(|_| !ctx.cancel.is_raised());
    if threads <= 1 {
        jobs.for_each(|job| work(state, job));
        return;
    }
    let jobs = Mutex::new(jobs.fuse());
    let run = |state: &mut S| {
        loop {
            let job = jobs.lock().unwrap_or_else(PoisonError::into_inner).next();
            let Some(job) = job else { break };
            work(state, job);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(|| run(&mut S::default()));
        }
        run(state);
    });
}

/// What the filters read: the same for all planes and rows.
#[derive(Clone, Copy)]
pub(crate) struct FilterContext<'a> {
    pub(crate) info: &'a FilterInfo,
    pub(crate) sps: &'a Sps,
    pub(crate) pps: &'a Pps,
    pub(crate) layout: &'a CtbLayout,
    pub(crate) threads: usize,
    pub(crate) cancel: &'a Cancel,
}

impl FilterContext<'_> {
    /// Whether no slice or tile border stops the filters.
    fn single_area(&self) -> bool {
        self.info.slices.len() == 1
            && self
                .pps
                .tiles
                .as_ref()
                .is_none_or(|t| t.loop_filter_across_tiles_enabled_flag)
    }
}

/// The thresholds of deblocking in a slice, by the mean `QpY` of the two sides of an edge, plus 64.
#[derive(Debug)]
struct Thresholds {
    /// β and tC of luma, for the boundary strengths 1 and 2.
    luma: [[[i16; 2]; 128]; 2],
    /// For Cb and Cr, whose boundary strength is always 2.
    chroma_tc: [[i16; 128]; 2],
}

impl Thresholds {
    fn new(slice: &SliceFilterParams, sps: &Sps, pps: &Pps) -> Self {
        let by_qp = |f: &dyn Fn(i32) -> i32, bit_depth: u8| {
            std::array::from_fn(|i| (f(i as i32 - 64) << (bit_depth - 8)) as i16)
        };
        let beta_offset = i32::from(slice.beta_offset_div2) << 1;
        let tc_offset = i32::from(slice.tc_offset_div2) << 1;
        let tc = |q: i32| tc_prime((q + tc_offset).clamp(0, 53));
        let beta = by_qp(
            &|q| beta_prime((q + beta_offset).clamp(0, 51)),
            sps.bit_depth_luma,
        );
        Self {
            luma: [0, 2].map(|more| {
                let tc = by_qp(&|q| tc(q + more), sps.bit_depth_luma);
                std::array::from_fn(|i| [beta[i], tc[i]])
            }),
            chroma_tc: [pps.pps_cb_qp_offset, pps.pps_cr_qp_offset].map(|offset| {
                let qp = |q| chroma_qp(q + i32::from(offset), sps.chroma_array_type());
                by_qp(&|q| tc(qp(q) + 2), sps.bit_depth_chroma)
            }),
        }
    }
}

/// The edges that [`deblock`] filters.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Edges {
    All,
    /// Those of the second row of CTBs, but for its border with the first one.
    SecondRow,
    /// The border between the first two rows of CTBs.
    Border,
}

/// The in-loop filters of a picture on one thread, which follow the rows of CTBs being decoded: the
/// samples are still in the cache.
#[derive(Debug, Default)]
pub(crate) struct FilteredRows<T> {
    planes: [FilteredPlane<T>; 3],
    /// Those of the slices so far, by their offsets.
    thresholds: BTreeMap<(i8, i8), Thresholds>,
    pub(crate) scratch: Vec<T>,
    /// Whether all the lines that can be filtered are, for others that wait, rather than whole rows
    /// of CTBs.
    pub(crate) soon: bool,
}

#[derive(Debug, Default)]
struct FilteredPlane<T> {
    /// The lines deblocked.
    lines: usize,
    /// The lines after SAO.
    done: usize,
    /// The last of them, before SAO.
    above: Vec<T>,
}

impl<T: PlaneSample> FilteredRows<T> {
    pub(crate) fn with(scratch: Vec<T>) -> Self {
        Self {
            scratch,
            ..Self::default()
        }
    }

    /// The lines of each plane that are done.
    pub(crate) fn lines(&self) -> [u32; 3] {
        std::array::from_fn(|c| self.planes[c].done as u32)
    }

    /// Filters what can be once `decoded` luma lines are, the last one of which intra prediction
    /// still reads if there are more. The planes start with the lines `held`.
    pub(crate) fn advance(
        &mut self,
        planes: &mut [Vec<T>; 3],
        held: [usize; 3],
        widths: [u32; 3],
        heights: [u32; 3],
        ctx: FilterContext<'_>,
        decoded: u32,
    ) {
        let done = decoded >= ctx.sps.pic_height_in_luma_samples;
        let disabled = ctx.info.slices.len() == 1 && ctx.info.slices[0].deblocking_disabled;
        let has_no_filter = ctx.pps.transquant_bypass_enabled_flag || ctx.sps.pcm.is_some();
        for slice in &ctx.info.slices {
            self.thresholds
                .entry(slice.offsets())
                .or_insert_with(|| Thresholds::new(slice, ctx.sps, ctx.pps));
        }
        let slices = ctx.info.slices.iter();
        let thresholds: &Vec<_> = &slices.map(|s| &self.thresholds[&s.offsets()]).collect();
        let ctbs = ctx.layout.width as usize;
        let units = ctx.info.w4 * (ctx.sps.ctb_size() / 4) as usize;
        for (c, (plane, state)) in planes.iter_mut().zip(&mut self.planes).enumerate() {
            let (stride, height, held) = (widths[c] as usize, heights[c] as usize, held[c]);
            if stride == 0 || (c > 0 && ctx.sps.chroma_array_type() == 0) {
                continue;
            }
            let (sh, bit_depth) = if c == 0 {
                (1, ctx.sps.bit_depth_luma)
            } else {
                (ctx.sps.chroma_subsampling().1, ctx.sps.bit_depth_chroma)
            };
            let filter = if bit_depth <= 10 {
                deblock_rows::<T, i16>
            } else {
                deblock_rows::<T, i32>
            };
            let ctb = (ctx.sps.ctb_size() / sh) as usize;
            // The bands end half way between two edges, after a row of CTBs or before its end.
            let (band, first_band) = if self.soon {
                (64 / sh as usize, 64 / sh as usize - 4)
            } else {
                (64, 64 + 4)
            };
            while state.lines < height && !ctx.cancel.is_raised() {
                let first = state.lines;
                let end = first + if first == 0 { first_band } else { band };
                if !done && end >= (decoded / sh) as usize {
                    break;
                }
                let end = end.min(height);
                if !disabled {
                    let rows = &mut plane[(first - held) * stride..(end - held) * stride];
                    let first = first as u32;
                    filter(
                        c,
                        rows,
                        first,
                        widths[c],
                        ctx,
                        thresholds,
                        has_no_filter || !ctx.info.palette.is_empty(),
                        true,
                    );
                }
                state.lines = end;
                loop {
                    let (cy, top) = (state.done / ctb, state.done);
                    let mut bottom = ((cy + 1) * ctb).min(height);
                    // SAO reads the line below.
                    if end < height && bottom >= end {
                        bottom = if self.soon { end - 1 } else { top };
                    }
                    if bottom <= top {
                        break;
                    }
                    let (before, below) = plane.split_at_mut((bottom - held) * stride);
                    let row = &mut before[(top - held) * stride..];
                    let last = row[row.len() - stride..].to_vec();
                    let of = SaoRow {
                        cy: cy as u32,
                        first: (top - cy * ctb) as u32,
                        params: &ctx.info.sao[cy * ctbs..][..ctbs],
                        no_filter: if has_no_filter {
                            &ctx.info.no_filter[cy * units..]
                        } else {
                            &[]
                        },
                    };
                    let above = Some(&state.above[..]).filter(|line| !line.is_empty());
                    let around = [above, below.get(..stride)];
                    let size = (widths[c], heights[c]);
                    sao_row(row, around, c, of, size, ctx, &mut self.scratch);
                    state.above = last;
                    state.done = bottom;
                }
            }
        }
    }
}

/// Applies the deblocking filter to `edges` of a picture in place (§8.7.2).
///
/// Bands of rows are independent once cut half way between two horizontal edges of the 8×8
/// grid: filtering an edge reads 4 rows and changes 3 on both sides.
pub(crate) fn deblock<T: PlaneSample>(
    planes: &mut [Vec<T>; 3],
    widths: [u32; 3],
    ctx: FilterContext<'_>,
    edges: Edges,
) {
    const BAND: usize = 64;
    if ctx.info.slices.len() == 1 && ctx.info.slices[0].deblocking_disabled {
        return;
    }
    let has_no_filter = ctx.info.no_filter.iter().any(|&v| v) || !ctx.info.palette.is_empty();
    // A picture can have a slice per block: those of the same offsets share their thresholds.
    let mut by_offsets = BTreeMap::new();
    for slice in &ctx.info.slices {
        by_offsets
            .entry(slice.offsets())
            .or_insert_with(|| Thresholds::new(slice, ctx.sps, ctx.pps));
    }
    let slices = ctx.info.slices.iter();
    let thresholds: &Vec<_> = &slices.map(|slice| &by_offsets[&slice.offsets()]).collect();
    let mut jobs = Vec::new();
    for (c, plane) in planes.iter_mut().enumerate() {
        let stride = widths[c] as usize;
        if stride == 0 || (c > 0 && ctx.sps.chroma_array_type() == 0) {
            continue;
        }
        if edges != Edges::All {
            let sh = if c == 0 {
                1
            } else {
                ctx.sps.chroma_subsampling().1
            };
            let height = (ctx.sps.ctb_size() / sh) as usize;
            let (first, last) = if edges == Edges::Border {
                (height - 4, height + 4)
            } else {
                (height, usize::MAX)
            };
            let end = last.saturating_mul(stride).min(plane.len());
            jobs.push((c, first as u32, &mut plane[first * stride..end]));
            continue;
        }
        let first_band = ((BAND + 4) * stride).min(plane.len());
        let (head, rest) = plane.split_at_mut(first_band);
        jobs.push((c, 0, head));
        for (i, rows) in rest.chunks_mut(BAND * stride).enumerate() {
            jobs.push((c, ((i + 1) * BAND + 4) as u32, rows));
        }
    }
    run_jobs(ctx, jobs, &mut (), |(), (c, first, rows)| {
        let bit_depth = if c == 0 {
            ctx.sps.bit_depth_luma
        } else {
            ctx.sps.bit_depth_chroma
        };
        // The filters do not overflow 16 bits up to 10 bits per sample.
        let filter = if bit_depth <= 10 {
            deblock_rows::<T, i16>
        } else {
            deblock_rows::<T, i32>
        };
        let vertical = edges != Edges::Border;
        filter(
            c,
            rows,
            first,
            widths[c],
            ctx,
            thresholds,
            has_no_filter,
            vertical,
        );
    });
}

/// Filters the horizontal edges of the rows of component `c` from `first` on, after the vertical
/// ones if `vertical`.
#[allow(clippy::too_many_arguments)] // what the four filters take
fn deblock_rows<T: PlaneSample, L: Lane>(
    c: usize,
    rows: &mut [T],
    first: u32,
    width: u32,
    ctx: FilterContext<'_>,
    thresholds: &[&Thresholds],
    has_no_filter: bool,
    vertical: bool,
) {
    if c == 0 {
        if vertical {
            deblock_luma::<true, T, L>(rows, first, width, ctx, thresholds, has_no_filter);
        }
        deblock_luma::<false, T, L>(rows, first, width, ctx, thresholds, has_no_filter);
    } else {
        if vertical {
            deblock_chroma::<true, T, L>(c, rows, first, width, ctx, thresholds, has_no_filter);
        }
        deblock_chroma::<false, T, L>(c, rows, first, width, ctx, thresholds, has_no_filter);
    }
}

/// Whether the edge between unit `p` (left/above) and unit `q` (the current block) at luma
/// position (`xq`, `yq`) is filtered (§8.7.2.3, filterEdgeFlag).
#[allow(clippy::too_many_arguments)]
#[inline]
fn edge_filtered(
    info: &FilterInfo,
    sps: &Sps,
    pps: &Pps,
    layout: &CtbLayout,
    xq: u32,
    yq: u32,
    xp: u32,
    yp: u32,
) -> bool {
    let (iq, ip) = (info.at(xq, yq), info.at(xp, yp));
    let slice_q = &info.slices[usize::from(info.slice[iq])];
    if slice_q.deblocking_disabled {
        return false;
    }
    if info.slice[iq] != info.slice[ip] && !slice_q.loop_filter_across_slices {
        return false;
    }
    let l = sps.log2_ctb_size;
    let ctb = |x: u32, y: u32| (y >> l) * layout.width + (x >> l);
    if let Some(t) = &pps.tiles
        && !t.loop_filter_across_tiles_enabled_flag
        && layout.tile_of_rs(ctb(xq, yq)) != layout.tile_of_rs(ctb(xp, yp))
    {
        return false;
    }
    true
}

/// Applies the luma deblocking filter (§8.7.2.4) across vertical (`VERTICAL`) or horizontal
/// edges.
///
/// `plane` holds the rows of the picture from `first` on.
///
/// `VERTICAL` is a compile-time constant so both the sample addressing and the outer/inner
/// cache-friendly row-major traversal collapse with no per-sample branch.
fn deblock_luma<const VERTICAL: bool, T: PlaneSample, L: Lane>(
    plane: &mut [T],
    first: u32,
    w: u32,
    ctx: FilterContext<'_>,
    thresholds: &[&Thresholds],
    has_no_filter: bool,
) {
    let FilterContext {
        info,
        sps,
        pps,
        layout,
        ..
    } = ctx;
    let stride = w as usize;
    let end = first + (plane.len() / stride) as u32;
    let bit_depth = i32::from(sps.bit_depth_luma);
    let max = (1 << bit_depth) - 1;
    let edge_bit = if VERTICAL { 1 } else { 2 };
    let any_edge = edge_bit | (edge_bit << 2);
    let all_edges_filtered = ctx.single_area();

    let w4 = info.w4;
    let single_slice = info.slices.len() == 1;

    // From a unit to the one on the other side of its edge.
    let back = if VERTICAL { 1 } else { w4 };
    // An intra picture that nothing divides, as photos are: all edges have the same strength.
    let still = all_edges_filtered && single_slice && info.motion.is_empty();
    // The thresholds β and tC of the four lines at a unit, 0 if they are not filtered.
    let segment = |iq: usize| -> [i16; 2] {
        let edge = info.edges[iq];
        if edge & any_edge == 0 {
            return [0; 2];
        }
        let ip = iq - back;
        let (mut slice, mut bs) = (0, 2);
        if !still {
            if !all_edges_filtered {
                let at = |i: usize| ((i % w4) as u32 * 4, (i / w4) as u32 * 4);
                let ((xq, yq), (xp, yp)) = (at(iq), at(ip));
                if !edge_filtered(info, sps, pps, layout, xq, yq, xp, yp) {
                    return [0; 2];
                }
            }
            let [transform, prediction] = [edge_bit, edge_bit << 2].map(|bit| edge & bit != 0);
            bs = boundary_strength(info, ip, iq, transform, prediction);
            if bs == 0 {
                return [0; 2];
            }
            slice = usize::from(info.slice[iq]);
        }
        thresholds[slice].luma[usize::from(bs == 2)][mean_qp(info.qp_y[ip], info.qp_y[iq])]
    };
    // Whether samples before and after the edge at a unit keep their values.
    let kept = |iq: usize| [iq - back, iq].map(|i| info.is_kept(i));

    // Two segments at a time along the edges of the 8×8 grid.
    let (y_start, first_place) = if VERTICAL {
        (first, 1)
    } else {
        ((first + 1).next_multiple_of(8), 0)
    };
    let mut places = Places::<T, L>::default();
    let mut padded = Vec::new();
    let mut with_edge = vec![0; w4 / 2 + 1];
    for yq in (y_start..end).step_by(8) {
        let row = (yq as usize >> 2) * w4;
        let near = &info.edges[row..row + w4];
        let far = match info.edges.get(row + w4..row + 2 * w4) {
            Some(far) if VERTICAL => far,
            _ => near,
        };
        // Most places have no edge.
        let mut with_edges = 0;
        for (i, (near, far)) in near
            .chunks_exact(2)
            .zip(far.chunks_exact(2))
            .enumerate()
            .skip(first_place)
        {
            with_edge[with_edges] = i as u32;
            let edges = near[0] | if VERTICAL { far[0] } else { near[1] };
            with_edges += usize::from(edges & any_edge != 0);
        }
        let top = (yq - first) as usize - if VERTICAL { 0 } else { 4 };
        let mut rows = &mut plane[top * stride..];
        // Some bands end with half a row of the grid.
        let short = rows.len() < 8 * stride;
        if short {
            padded.clear();
            padded.extend_from_slice(rows);
            padded.resize(8 * stride, T::default());
            rows = &mut padded;
        }
        let mut count = 0;
        for &place in &with_edge[..with_edges] {
            let place = place as usize;
            let iq = row + 2 * place;
            let next = if VERTICAL { iq + w4 } else { iq + 1 };
            let [a, b] = [
                segment(iq),
                if VERTICAL && short {
                    [0; 2]
                } else {
                    segment(next)
                },
            ];
            places.x[count] = 8 * place - if VERTICAL { 4 } else { 0 };
            places.beta[count] = [a[0], b[0]];
            places.tc[count] = [a[1], b[1]];
            let filtered = (a[0].min(a[1]) | b[0].min(b[1])) != 0;
            if has_no_filter && filtered {
                let kept = [kept(iq), kept(next)];
                if kept != [[false; 2]; 2] {
                    places.kept.push((count, kept));
                }
            }
            count += usize::from(filtered);
            if count == PLACES {
                places.filter::<VERTICAL>(count, rows, stride, max);
                count = 0;
            }
        }
        places.filter::<VERTICAL>(count, rows, stride, max);
        if short {
            let rows = &mut plane[top * stride..];
            rows.copy_from_slice(&padded[..rows.len()]);
        }
    }
}

/// Number of [`Places`] filtered together.
const PLACES: usize = 32;

/// Places of a row of the 8×8 grid with a luma edge: eight lines across it, half of them filtered
/// by each segment (§8.7.2.5).
///
/// Each step of the filter goes through all places before the next one: the compiler turns these
/// loops into vectors, and what the samples decide costs no mispredicted branch.
struct Places<T, L> {
    /// Column of the first sample of each.
    x: [usize; PLACES],
    /// Thresholds of the two segments, 0 for those that are not filtered.
    beta: [[i16; 2]; PLACES],
    tc: [[i16; 2]; PLACES],
    /// Places with samples that keep their values, on the sides `p` and `q` of each segment.
    kept: Vec<(usize, [[bool; 2]; 2])>,
    /// The samples, by distance to the edge, `p3` to `q3`.
    lines: [[[L; 8]; 8]; PLACES],
    /// Samples on the way to `lines` and back, for vertical edges.
    turned: [[[T; 64]; PLACES]; 2],
    /// The largest changes by the strong filter, and by the normal one: of `p0` and `q0`, of `p1`,
    /// and of `q1`.
    strong: [[L; 8]; PLACES],
    normal: [[[L; 8]; 3]; PLACES],
}

impl<T: PlaneSample, L: Lane> Default for Places<T, L> {
    fn default() -> Self {
        Self {
            x: [0; PLACES],
            beta: [[0; 2]; PLACES],
            tc: [[0; 2]; PLACES],
            kept: Vec::new(),
            lines: [[[L::from(0); 8]; 8]; PLACES],
            turned: [[[T::default(); 64]; PLACES]; 2],
            strong: [[L::from(0); 8]; PLACES],
            normal: [[[L::from(0); 8]; 3]; PLACES],
        }
    }
}

impl<T: PlaneSample, L: Lane> Places<T, L> {
    /// Filters the first `count` places, in eight `rows` of samples.
    fn filter<const VERTICAL: bool>(
        &mut self,
        count: usize,
        rows: &mut [T],
        stride: usize,
        max: i32,
    ) {
        if count == 0 {
            return;
        }
        let (x, lines) = (&self.x[..count], &mut self.lines[..count]);
        let [turned, half] = &mut self.turned;
        if VERTICAL {
            load_turned(rows, stride, x, turned);
            interleave(&turned[..count], half);
            interleave(&half[..count], turned);
            widen(turned, lines);
        } else {
            load(rows, stride, x, lines);
        }
        decide(
            lines,
            &self.beta,
            &self.tc,
            &mut self.strong,
            &mut self.normal,
        );
        // The places that each filter changes.
        let (mut strong, mut normal, mut changed) = ([0; PLACES], [0; PLACES], [0; PLACES]);
        let mut counts = [0; 3];
        for i in 0..count {
            let on = |limits: &[L; 8]| limits[0].int() | limits[4].int() != 0;
            let (on_strong, on_normal) = (on(&self.strong[i]), on(&self.normal[i][0]));
            let on = [on_strong, on_normal, on_strong | on_normal];
            for ((list, n), on) in [&mut strong, &mut normal, &mut changed]
                .into_iter()
                .zip(&mut counts)
                .zip(on)
            {
                list[*n % PLACES] = i as u8;
                *n += usize::from(on);
            }
        }
        filter_strong(lines, &strong[..counts[0]], &self.strong);
        filter_normal(lines, &normal[..counts[1]], &self.normal, L::of(max));
        for (i, kept) in self.kept.drain(..) {
            for (y, row) in split::<T, 8>(rows, stride).into_iter().enumerate() {
                for (k, &v) in row[self.x[i]..][..8].iter().enumerate() {
                    let (distance, line) = if VERTICAL { (k, y) } else { (y, k) };
                    if kept[line / 4][distance / 4] {
                        lines[i][distance][line] = L::of(v.to_i32());
                    }
                }
            }
        }
        let changed = &changed[..counts[2]];
        if VERTICAL {
            narrow(lines, changed, turned);
            interleave(&turned[..changed.len()], half);
            interleave(&half[..changed.len()], turned);
            store_turned(turned, changed, rows, stride, x);
        } else {
            store(lines, changed, rows, stride, x);
        }
    }
}

/// The first rows of `stride` samples.
#[inline(always)]
fn split<T, const ROWS: usize>(rows: &[T], stride: usize) -> [&[T]; ROWS] {
    let mut rows = rows.chunks_exact(stride);
    std::array::from_fn(|_| rows.next().expect("enough rows"))
}

#[inline(always)]
fn split_mut<T, const ROWS: usize>(rows: &mut [T], stride: usize) -> [&mut [T]; ROWS] {
    let mut rows = rows.chunks_exact_mut(stride);
    std::array::from_fn(|_| rows.next().expect("enough rows"))
}

/// Reads the samples on both sides of horizontal edges.
#[inline(never)]
fn load<T: PlaneSample, L: Lane, const ROWS: usize>(
    rows: &[T],
    stride: usize,
    x: &[usize],
    lines: &mut [[[L; 8]; ROWS]],
) {
    let rows: [_; ROWS] = split(rows, stride);
    for (&x, lines) in x.iter().zip(lines) {
        for (row, line) in rows.iter().zip(lines) {
            for (o, &v) in line.iter_mut().zip(&row[x..x + 8]) {
                *o = L::of(v.to_i32());
            }
        }
    }
}

/// Reads eight rows of samples across vertical edges and does the first of the three rounds of
/// their transposition, each of which takes one sample of the first half and one of the last in
/// turn.
#[inline(never)]
fn load_turned<T: PlaneSample, const N: usize>(
    rows: &[T],
    stride: usize,
    x: &[usize],
    to: &mut [[T; N]],
) {
    let rows: [_; 8] = split(rows, stride);
    let width = N / 8;
    for (&x, to) in x.iter().zip(to) {
        for (i, to) in to.chunks_exact_mut(2 * width).enumerate() {
            let (a, b) = (&rows[i][x..x + width], &rows[i + 4][x..x + width]);
            for k in 0..width {
                (to[2 * k], to[2 * k + 1]) = (a[k], b[k]);
            }
        }
    }
}

/// Another round.
#[inline(never)]
fn interleave<T: PlaneSample, const N: usize>(squares: &[[T; N]], to: &mut [[T; N]]) {
    for (square, to) in squares.iter().zip(to) {
        for k in 0..N / 2 {
            (to[2 * k], to[2 * k + 1]) = (square[k], square[N / 2 + k]);
        }
    }
}

#[inline(never)]
fn widen<T: PlaneSample, L: Lane, const N: usize, const D: usize>(
    squares: &[[T; N]],
    lines: &mut [[[L; 8]; D]],
) {
    for (square, lines) in squares.iter().zip(lines) {
        for (o, &v) in lines.as_flattened_mut().iter_mut().zip(square) {
            *o = L::of(v.to_i32());
        }
    }
}

/// The first round of the way back.
#[inline(never)]
fn narrow<T: PlaneSample, L: Lane>(lines: &[[[L; 8]; 8]], places: &[u8], squares: &mut [[T; 64]]) {
    for (&i, square) in places.iter().zip(squares) {
        let from = lines[usize::from(i)].as_flattened();
        for k in 0..32 {
            (square[2 * k], square[2 * k + 1]) = (
                T::from_in_range(from[k].int()),
                T::from_in_range(from[32 + k].int()),
            );
        }
    }
}

#[inline(never)]
fn store_turned<T: PlaneSample>(
    squares: &[[T; 64]],
    places: &[u8],
    rows: &mut [T],
    stride: usize,
    x: &[usize],
) {
    let mut rows: [_; 8] = split_mut(rows, stride);
    for (&i, square) in places.iter().zip(squares) {
        let x = x[usize::from(i)];
        for (row, from) in rows.iter_mut().zip(square.as_chunks::<8>().0) {
            row[x..x + 8].copy_from_slice(from);
        }
    }
}

#[inline(never)]
fn store<T: PlaneSample, L: Lane>(
    lines: &[[[L; 8]; 8]],
    places: &[u8],
    rows: &mut [T],
    stride: usize,
    x: &[usize],
) {
    let mut rows: [_; 8] = split_mut(rows, stride);
    for &i in places {
        let (lines, x) = (&lines[usize::from(i)], x[usize::from(i)]);
        for (row, line) in rows[1..7].iter_mut().zip(&lines[1..7]) {
            for (o, &v) in row[x..x + 8].iter_mut().zip(line) {
                *o = T::from_in_range(v.int());
            }
        }
    }
}

/// Chooses the filter of each segment from its first and last lines (§8.7.2.5.6).
#[inline(never)]
fn decide<L: Lane>(
    lines: &[[[L; 8]; 8]],
    beta: &[[i16; 2]],
    tc: &[[i16; 2]],
    strong: &mut [[L; 8]],
    normal: &mut [[[L; 8]; 3]],
) {
    // What the first or the last line of each segment has, for all its lines.
    let first = |v: [L; 8]| [v[0], v[0], v[0], v[0], v[4], v[4], v[4], v[4]];
    let last = |v: [L; 8]| [v[3], v[3], v[3], v[3], v[7], v[7], v[7], v[7]];
    let zero = L::from(0);
    let abs = |v: L| v.max(zero - v);
    for ((((lines, beta), tc), strong), normal) in
        lines.iter().zip(beta).zip(tc).zip(strong).zip(normal)
    {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = lines;
        let (beta, tc) = (by_line::<L>(*beta), by_line::<L>(*tc));
        let [mut dp, mut dq, mut rough] = [[zero; 8]; 3];
        for k in 0..8 {
            dp[k] = abs(p2[k] - p1[k] - p1[k] + p0[k]);
            dq[k] = abs(q2[k] - q1[k] - q1[k] + q0[k]);
            // Above 0 if the line is not flat.
            let bend = dp[k] + dq[k];
            let slope = abs(p3[k] - p0[k]) + abs(q0[k] - q3[k]);
            let step = abs(p0[k] - q0[k]);
            let limit = (L::from(5) * tc[k] + L::from(1)) >> 1;
            rough[k] = (bend + bend - (beta[k] >> 2))
                .max(slope - (beta[k] >> 3))
                .max(step - limit);
        }
        let (dp0, dp3, dq0, dq3) = (first(dp), last(dp), first(dq), last(dq));
        let (rough0, rough3) = (first(rough), last(rough));
        for k in 0..8 {
            let (dp, dq) = (dp0[k] + dp3[k], dq0[k] + dq3[k]);
            let tc = if dp + dq < beta[k] { tc[k] } else { zero };
            let flat = rough0[k].max(rough3[k]) < zero;
            let side = (beta[k] + (beta[k] >> 1)) >> 3;
            strong[k] = if flat { tc + tc } else { zero };
            let tc = if flat { zero } else { tc };
            normal[0][k] = tc;
            normal[1][k] = if dp < side { tc >> 1 } else { zero };
            normal[2][k] = if dq < side { tc >> 1 } else { zero };
        }
    }
}

/// The value of each segment for its four lines. They are small enough for any lane.
#[inline(always)]
fn by_line<L: Lane>(of: [i16; 2]) -> [L; 8] {
    let mut lines = [L::from(0); 8];
    for k in 0..4 {
        (lines[k], lines[4 + k]) = (of[0].into(), of[1].into());
    }
    lines
}

/// The strong filter (§8.7.2.5.7) of `places`, which changes samples by their limit at most, 0 in
/// the segments that it leaves alone.
#[inline(never)]
fn filter_strong<L: Lane>(lines: &mut [[[L; 8]; 8]], places: &[u8], limits: &[[L; 8]; PLACES]) {
    let (two, three, four) = (L::from(2), L::from(3), L::from(4));
    for &i in places {
        let i = usize::from(i) % PLACES;
        let (lines, limit) = (&mut lines[i], &limits[i]);
        let [p3, p2, p1, p0, q0, q1, q2, q3] = *lines;
        for k in 0..8 {
            let (edge, limit) = (p0[k] + q0[k], limit[k]);
            let near = |v: L, f: L| f.max(v - limit).min(v + limit);
            let (p, q) = (p1[k] + edge, q1[k] + edge);
            lines[1][k] = near(p2[k], (two * p3[k] + three * p2[k] + p + four) >> 3);
            lines[2][k] = near(p1[k], (p2[k] + p + two) >> 2);
            lines[3][k] = near(p0[k], (p2[k] + two * p + q1[k] + four) >> 3);
            lines[4][k] = near(q0[k], (p1[k] + two * q + q2[k] + four) >> 3);
            lines[5][k] = near(q1[k], (q + q2[k] + two) >> 2);
            lines[6][k] = near(q2[k], (q + three * q2[k] + two * q3[k] + four) >> 3);
        }
    }
}

/// The normal filter (§8.7.2.5.7) of `places`. `limits` are the largest changes of `p0` and `q0`,
/// of `p1`, and of `q1`, 0 in the segments that it leaves alone.
#[inline(never)]
fn filter_normal<L: Lane>(
    lines: &mut [[[L; 8]; 8]],
    places: &[u8],
    limits: &[[[L; 8]; 3]; PLACES],
    max: L,
) {
    let (zero, one) = (L::from(0), L::from(1));
    for &i in places {
        let i = usize::from(i) % PLACES;
        let (lines, [tc, tc_p, tc_q]) = (&mut lines[i], &limits[i]);
        let [_, p2, p1, p0, q0, q1, q2, _] = *lines;
        for k in 0..8 {
            let delta =
                (L::from(9) * (q0[k] - p0[k]) - L::from(3) * (q1[k] - p1[k]) + L::from(8)) >> 4;
            // A line with a larger step is a real edge.
            let step = L::from(10) * tc[k];
            let on = delta < step && zero - delta < step;
            let within = |v: L, limit: L| {
                let v = v.max(zero - limit).min(limit);
                if on { v } else { zero }
            };
            let change = within(delta, tc[k]);
            let dp = (((p2[k] + p0[k] + one) >> 1) - p1[k] + change) >> 1;
            let dq = (((q2[k] + q0[k] + one) >> 1) - q1[k] - change) >> 1;
            lines[2][k] = (p1[k] + within(dp, tc_p[k])).max(zero).min(max);
            lines[3][k] = (p0[k] + change).max(zero).min(max);
            lines[4][k] = (q0[k] - change).max(zero).min(max);
            lines[5][k] = (q1[k] + within(dq, tc_q[k])).max(zero).min(max);
        }
    }
}

/// The mean `QpY` of two units, rounded up, as [`Thresholds`] count it.
#[inline(always)]
fn mean_qp(p: i8, q: i8) -> usize {
    (((i32::from(p) + i32::from(q) + 1) >> 1) + 64) as usize & 127
}

/// Applies the chroma deblocking filter (§8.7.2.5.5) across vertical (`VERTICAL`) or horizontal
/// edges of the rows of component `c` from `first` on, several places of the 8×8 grid at a time.
fn deblock_chroma<const VERTICAL: bool, T: PlaneSample, L: Lane>(
    c: usize,
    plane: &mut [T],
    first: u32,
    cw: u32,
    ctx: FilterContext<'_>,
    thresholds: &[&Thresholds],
    has_no_filter: bool,
) {
    let FilterContext {
        info,
        sps,
        pps,
        layout,
        ..
    } = ctx;
    let (sw, sh) = sps.chroma_subsampling();
    let (width, sw, sh) = (cw as usize, sw as usize, sh as usize);
    let max = (1 << sps.bit_depth_chroma) - 1;
    let edge_bit = if VERTICAL { 1 } else { 2 };
    let any_edge = edge_bit | (edge_bit << 2);
    let all_edges_filtered = ctx.single_area();
    let w4 = info.w4;
    let back = if VERTICAL { 1 } else { w4 };
    let still = all_edges_filtered && info.slices.len() == 1 && info.motion.is_empty();

    // The threshold tC of the lines at a unit, 0 if they are not filtered.
    let threshold = |iq: usize| -> i16 {
        if info.edges[iq] & any_edge == 0 {
            return 0;
        }
        let ip = iq - back;
        let mut slice = 0;
        if !still {
            // Chroma is only filtered across edges of intra blocks (bS = 2).
            if !(info.intra[ip] || info.intra[iq]) {
                return 0;
            }
            if !all_edges_filtered {
                let at = |i: usize| ((i % w4) as u32 * 4, (i / w4) as u32 * 4);
                let ((xq, yq), (xp, yp)) = (at(iq), at(ip));
                if !edge_filtered(info, sps, pps, layout, xq, yq, xp, yp) {
                    return 0;
                }
            }
            slice = usize::from(info.slice[iq]);
        }
        thresholds[slice].chroma_tc[c - 1][mean_qp(info.qp_y[ip], info.qp_y[iq])]
    };

    // Units of 4×4 luma samples along the eight lines of a place, from one of its lines on.
    let units = 2 * if VERTICAL { sh } else { sw };
    let next = if VERTICAL { w4 } else { 1 };
    // Rows that the filter reads.
    let height = if VERTICAL { 8 } else { 4 };
    let stride = width.next_multiple_of(8);
    let mut padded = Vec::new();

    let mut x = [0; PLACES];
    let mut tc = [[[0; 4]; 2]; PLACES];
    let mut lines = [[[L::from(0); 8]; 4]; PLACES];
    let mut limits = [[[L::from(0); 8]; 2]; PLACES];
    let all: [u8; PLACES] = std::array::from_fn(|i| i as u8);
    let mut turned = [[[T::default(); 32]; PLACES]; 2];
    let mut filter = |x: &[usize], tc: &[[[i16; 4]; 2]], rows: &mut [T], stride: usize| {
        if x.is_empty() {
            return;
        }
        let [turned, half] = &mut turned;
        if VERTICAL {
            load_turned(rows, stride, x, turned);
            interleave(&turned[..x.len()], half);
            interleave(&half[..x.len()], turned);
            widen(turned, &mut lines[..x.len()]);
        } else {
            load(rows, stride, x, &mut lines);
        }
        by_pair(tc, &mut limits);
        filter_chroma(&mut lines, &all[..x.len()], &limits, L::of(max));
        if VERTICAL {
            let mut pairs = [[T::default(); 16]; PLACES];
            narrow_pairs(&lines[..x.len()], &mut pairs);
            store_pairs(&pairs, rows, stride, x);
        } else {
            store_middle(&lines, rows, stride, x);
        }
    };

    let end = first as usize + plane.len() / width;
    let first = first as usize;
    let start = if VERTICAL {
        first
    } else {
        (first + 1).next_multiple_of(8)
    };
    let mut marks = vec![0; w4];
    // The places with an edge, and the thresholds of their units.
    let mut with_edge = vec![(0, [0; 4]); w4 / (2 * sw) + 2];
    for yc in (start..end).step_by(8) {
        let row = yc * sh / 4 * w4;
        // The units that the picture has here.
        let here = if VERTICAL {
            units.min(((end - yc) * sh).div_ceil(4))
        } else {
            1
        };
        let above = if VERTICAL { 0 } else { w4 };
        if !still && !info.intra[row - above..row + here * w4].contains(&true) {
            continue;
        }
        marks.fill(0);
        for u in 0..here {
            for (mark, &edges) in marks.iter_mut().zip(&info.edges[row + u * w4..][..w4]) {
                *mark |= edges & any_edge;
            }
        }
        let top = yc - first - if VERTICAL { 0 } else { 2 };
        let rows = &mut plane[top * width..];
        let rows_here = (rows.len() / width).min(height);
        // The filter reads whole places.
        let whole = rows_here == height && stride == width;
        if !whole {
            padded.clear();
            for row in rows.chunks_exact(width).take(rows_here) {
                padded.extend_from_slice(row);
                padded.resize(padded.len().next_multiple_of(stride), T::default());
            }
            padded.resize(height * stride, T::default());
        }
        let mut with_edges = 0;
        for (place, marks) in marks.chunks(2 * sw).enumerate().skip(usize::from(VERTICAL)) {
            let on = if VERTICAL {
                marks[0]
            } else {
                marks.iter().fold(0, |a, b| a | b)
            };
            with_edge[with_edges] = (2 * sw * place, [0; 4]);
            with_edges += usize::from(on != 0);
        }
        let mut count = 0;
        let with_edge = &mut with_edge[..with_edges];
        for k in 0..4 {
            let u = k * units / 4;
            if VERTICAL && u >= here {
                break;
            }
            let (line, ahead) = if VERTICAL {
                (row + u * w4, 0)
            } else {
                (row, u)
            };
            if !still {
                for (at, limits) in &mut *with_edge {
                    if *at + ahead < w4 {
                        limits[k] = threshold(line + *at + ahead);
                    }
                }
                continue;
            }
            // Without a branch on the edge, which half of the units have.
            let (edges, qp) = (&info.edges[line..][..w4], &info.qp_y[line..][..w4]);
            let (above, left) = if VERTICAL { (0, 1) } else { (w4, 0) };
            let before = &info.qp_y[line - above..][..w4];
            let tc = &thresholds[0].chroma_tc[c - 1];
            for (at, limits) in &mut *with_edge {
                let at = *at + ahead;
                if at < w4 {
                    let on = -i16::from(edges[at] & any_edge != 0);
                    limits[k] = tc[mean_qp(before[at - left], qp[at])] & on;
                }
            }
        }
        for &mut (at, limits) in with_edge {
            let (place, iq) = (at / (2 * sw), row + at);
            let of = |u: usize| u < if VERTICAL { here } else { w4 - at };
            x[count] = 8 * place - if VERTICAL { 2 } else { 0 };
            tc[count] = [limits; 2];
            if has_no_filter {
                for (k, back) in [back, 0].into_iter().enumerate() {
                    for (j, limit) in tc[count][k].iter_mut().enumerate() {
                        let u = j * units / 4;
                        if of(u) && info.is_kept(iq + u * next - back) {
                            *limit = 0;
                        }
                    }
                }
            }
            count += usize::from(limits != [0; 4]);
            if count == PLACES {
                filter(
                    &x,
                    &tc,
                    if whole { &mut *rows } else { &mut padded },
                    stride,
                );
                count = 0;
            }
        }
        filter(
            &x[..count],
            &tc,
            if whole { &mut *rows } else { &mut padded },
            stride,
        );
        if !whole {
            for (row, from) in rows
                .chunks_exact_mut(width)
                .zip(padded.chunks_exact(stride))
                .take(rows_here)
            {
                row.copy_from_slice(&from[..width]);
            }
        }
    }
}

/// Gives each of the eight lines the value of its pair.
#[inline(never)]
fn by_pair<L: Lane>(pairs: &[[[i16; 4]; 2]], lines: &mut [[[L; 8]; 2]]) {
    for (pairs, lines) in pairs.iter().zip(lines) {
        for (pairs, lines) in pairs.iter().zip(lines) {
            for k in 0..4 {
                (lines[2 * k], lines[2 * k + 1]) = (pairs[k].into(), pairs[k].into());
            }
        }
    }
}

/// The chroma filter of `p1` to `q1` at `places`, which changes `p0` and `q0` by their limits at
/// most. Without a list, LLVM would make vectors of several places, sample by sample.
#[inline(never)]
fn filter_chroma<L: Lane>(
    lines: &mut [[[L; 8]; 4]; PLACES],
    places: &[u8],
    limits: &[[[L; 8]; 2]; PLACES],
    max: L,
) {
    let (zero, four) = (L::from(0), L::from(4));
    for &i in places {
        let i = usize::from(i) % PLACES;
        let (lines, [limit_p, limit_q]) = (&mut lines[i], &limits[i]);
        let [p1, p0, q0, q1] = *lines;
        for k in 0..8 {
            let delta = (four * (q0[k] - p0[k]) + p1[k] - q1[k] + four) >> 3;
            let within = |limit: L| delta.max(zero - limit).min(limit);
            lines[1][k] = (p0[k] + within(limit_p[k])).max(zero).min(max);
            lines[2][k] = (q0[k] - within(limit_q[k])).max(zero).min(max);
        }
    }
}

/// `p0` and `q0` of each line in turn.
#[inline(never)]
fn narrow_pairs<T: PlaneSample, L: Lane>(lines: &[[[L; 8]; 4]], pairs: &mut [[T; 16]]) {
    for ([_, p0, q0, _], pairs) in lines.iter().zip(pairs) {
        for k in 0..8 {
            (pairs[2 * k], pairs[2 * k + 1]) =
                (T::from_in_range(p0[k].int()), T::from_in_range(q0[k].int()));
        }
    }
}

#[inline(never)]
fn store_pairs<T: PlaneSample>(pairs: &[[T; 16]], rows: &mut [T], stride: usize, x: &[usize]) {
    let mut rows: [_; 8] = split_mut(rows, stride);
    for (&x, pairs) in x.iter().zip(pairs) {
        for (row, pair) in rows.iter_mut().zip(pairs.as_chunks::<2>().0) {
            row[x + 1..x + 3].copy_from_slice(pair);
        }
    }
}

#[inline(never)]
fn store_middle<T: PlaneSample, L: Lane>(
    lines: &[[[L; 8]; 4]],
    rows: &mut [T],
    stride: usize,
    x: &[usize],
) {
    let [_, p0, q0, _] = split_mut(rows, stride);
    for (&x, lines) in x.iter().zip(lines) {
        for (row, line) in [&mut *p0, &mut *q0].into_iter().zip(&lines[1..3]) {
            for (o, &v) in row[x..x + 8].iter_mut().zip(line) {
                *o = T::from_in_range(v.int());
            }
        }
    }
}

/// Applies SAO in place to a deblocked picture (§8.7.3), one row of CTBs at a time, on a copy of
/// that row in `scratch`: the samples before SAO.
pub(crate) fn sao<T: PlaneSample>(
    planes: &mut [Vec<T>; 3],
    widths: [u32; 3],
    heights: [u32; 3],
    ctx: FilterContext<'_>,
    scratch: &mut Vec<T>,
) {
    let num_comps = if ctx.sps.chroma_array_type() != 0 {
        3
    } else {
        1
    };
    let has_no_filter = ctx.info.no_filter.iter().any(|&v| v);
    let ctbs = ctx.layout.width as usize;
    let used = |c: usize, cy: usize| {
        let row = ctx.info.sao.chunks_exact(ctbs).nth(cy);
        row.is_some_and(|row| row.iter().any(|p| p.type_idx[c] != 0))
    };
    let mut jobs = Vec::new();
    for (c, plane) in planes.iter_mut().enumerate().take(num_comps) {
        let stride = widths[c] as usize;
        let sh = if c == 0 {
            1
        } else {
            ctx.sps.chroma_subsampling().1
        };
        let rows = (ctx.sps.ctb_size() / sh) as usize * stride;
        if rows == 0 {
            continue;
        }
        // The samples next to each row of CTBs, saved before that row or the other changes.
        let mut above: Option<Vec<T>> = None;
        let mut rest: &mut [T] = plane;
        for cy in 0..ctx.layout.height as usize {
            let (row, after) = rest.split_at_mut(rows.min(rest.len()));
            rest = after;
            if row.is_empty() {
                break;
            }
            let last = &row[row.len() - stride..];
            let next_above = used(c, cy + 1).then(|| last.to_vec());
            if used(c, cy) {
                let below = rest.get(..stride).map(<[T]>::to_vec);
                jobs.push((c, cy as u32, row, above, below));
            }
            above = next_above;
        }
    }
    let units = ctx.info.w4 * (ctx.sps.ctb_size() / 4) as usize;
    run_jobs(ctx, jobs, scratch, |scratch, (c, cy, row, above, below)| {
        let of = SaoRow {
            cy,
            first: 0,
            params: &ctx.info.sao[cy as usize * ctbs..][..ctbs],
            no_filter: if has_no_filter {
                &ctx.info.no_filter[cy as usize * units..]
            } else {
                &[]
            },
        };
        let around = [above.as_deref(), below.as_deref()];
        sao_row(row, around, c, of, (widths[c], heights[c]), ctx, scratch);
    });
}

/// What SAO reads of a row of CTBs.
pub(crate) struct SaoRow<'a> {
    pub(crate) cy: u32,
    /// The first line of the CTBs to filter, those before it being done.
    pub(crate) first: u32,
    pub(crate) params: &'a [SaoParams],
    /// Units that SAO leaves as they are; empty if there are none.
    pub(crate) no_filter: &'a [bool],
}

/// Applies SAO to lines of a row of CTBs of component `c`, on a copy in `scratch`. `around` has the lines
/// above and below it, before SAO.
pub(crate) fn sao_row<T: PlaneSample>(
    row: &mut [T],
    around: [Option<&[T]>; 2],
    c: usize,
    of: SaoRow<'_>,
    size: (u32, u32),
    ctx: FilterContext<'_>,
    scratch: &mut Vec<T>,
) {
    let has_type = |kind| of.params.iter().any(|params| params.type_idx[c] == kind);
    if !has_type(2) {
        // Band offset alone reads no other sample.
        if has_type(1) {
            sao_ctb_row(&[], row, c, of, size, ctx);
        }
        return;
    }
    let [above, below] = around;
    scratch.clear();
    match above {
        Some(line) => scratch.extend_from_slice(line),
        None => scratch.resize(size.0 as usize, T::default()),
    }
    scratch.extend_from_slice(row);
    scratch.extend_from_slice(below.unwrap_or_default());
    sao_ctb_row(scratch, row, c, of, size, ctx);
}

/// Applies SAO to `dst`, lines of the row `cy` of CTBs of a colour plane. `src` holds the same samples
/// before SAO, after one line above them (any samples for the first row) and, except at the
/// bottom of the picture, before one line below them.
fn sao_ctb_row<T: PlaneSample>(
    src: &[T],
    dst: &mut [T],
    c: usize,
    of: SaoRow<'_>,
    (pw, ph): (u32, u32),
    ctx: FilterContext<'_>,
) {
    let SaoRow {
        cy,
        first,
        params,
        no_filter,
    } = of;
    let has_no_filter = !no_filter.is_empty();
    let FilterContext {
        info,
        sps,
        pps,
        layout,
        ..
    } = ctx;
    let ctb = sps.ctb_size();
    let (sw, sh) = if c == 0 {
        (1, 1)
    } else {
        sps.chroma_subsampling()
    };
    let stride = pw as usize;
    let bit_depth = if c == 0 {
        sps.bit_depth_luma
    } else {
        sps.bit_depth_chroma
    };
    let max = (1i32 << bit_depth) - 1;
    let all_neighbours_ok = ctx.single_area();
    let first_unit = (cy * ctb) as usize / 4 * info.w4;
    let no_filter = |x: u32, y: u32| no_filter[info.at(x, y) - first_unit];
    for (cx, params) in (0..layout.width).zip(params) {
        let type_idx = params.type_idx[c];
        if type_idx == 0 {
            continue;
        }
        let offsets = params.offsets[c];
        if offsets == [0; 4] {
            continue;
        }
        let x0 = cx * ctb / sw;
        let y0 = cy * ctb / sh;
        let (x1, y1) = ((x0 + ctb / sw).min(pw), (y0 + ctb / sh).min(ph));
        let lines = y0 + first..y0 + first + (dst.len() / stride) as u32;
        let clean = !has_no_filter
            || (y0 * sh..y1 * sh)
                .step_by(4)
                .all(|yl| (x0 * sw..x1 * sw).step_by(4).all(|xl| !no_filter(xl, yl)));
        if type_idx == 1 {
            let shift = bit_depth - 5;
            let band = params.band_position[c];
            let mut band_lut = [0i32; 32];
            for (k, &off) in offsets.iter().enumerate() {
                band_lut[usize::from(band.wrapping_add(k as u8) & 31)] = i32::from(off);
            }
            if clean {
                for y in lines.clone() {
                    let row = (y - y0 - first) as usize * stride;
                    let samples = &mut dst[row + x0 as usize..row + x1 as usize];
                    T::sao_bands(samples, band, offsets, bit_depth);
                }
            } else {
                for y in lines.clone() {
                    for x in x0..x1 {
                        if no_filter(x * sw, y * sh) {
                            continue;
                        }
                        let i = (y - y0 - first) as usize * stride + x as usize;
                        let v = dst[i].to_i32();
                        let b = (v >> shift) as usize & 31;
                        dst[i] = T::from_clamped(v + band_lut[b], max);
                    }
                }
            }
        } else {
            let (dx, dy): (i32, i32) = match params.eo_class[c] {
                0 => (1, 0),
                1 => (0, 1),
                2 => (1, 1),
                _ => (-1, 1),
            };
            // Distance, in the plane, from a sample to its neighbour b (and from a to the sample).
            let step = dy as isize * stride as isize + dx as isize;
            let eo = [offsets[0], offsets[1], 0, offsets[2], offsets[3]];
            // The columns whose neighbours are all in the CTB, or in others that may be used.
            let xs = x0 + u32::from(dx != 0 && !(all_neighbours_ok && x0 > 0));
            let xe = x1 - u32::from(dx != 0 && !(all_neighbours_ok && x1 < pw));
            for y in lines {
                let above = dy == 0 || y > y0 || (all_neighbours_ok && y > 0);
                let below = dy == 0 || y + 1 < y1 || (all_neighbours_ok && y + 1 < ph);
                let interior = clean && above && below && xe > xs;
                if interior {
                    let row = (y - y0 - first) as usize * stride;
                    let (xs, xe) = (xs as usize, xe as usize);
                    let len = xe - xs;
                    let at = row + stride + xs;
                    let a_start = (at as isize - step) as usize;
                    let b_start = (at as isize + step) as usize;
                    T::sao_eo_row(
                        &mut dst[row + xs..row + xe],
                        &src[at..at + len],
                        &src[a_start..a_start + len],
                        &src[b_start..b_start + len],
                        offsets,
                        max,
                    );
                    if len == (x1 - x0) as usize {
                        continue;
                    }
                }
                let mut check_x = |x: u32| {
                    let (xl, yl) = (x * sw, y * sh);
                    if has_no_filter && no_filter(xl, yl) {
                        return;
                    }
                    let (ax, ay) = (x as i32 - dx, y as i32 - dy);
                    let (bx, by) = (x as i32 + dx, y as i32 + dy);
                    let inside =
                        |px: i32, py: i32| px >= 0 && py >= 0 && px < pw as i32 && py < ph as i32;
                    if !inside(ax, ay) || !inside(bx, by) {
                        return;
                    }
                    if !all_neighbours_ok
                        && (!sao_neighbour_ok(
                            info,
                            sps,
                            pps,
                            layout,
                            xl,
                            yl,
                            ax as u32 * sw,
                            ay as u32 * sh,
                        ) || !sao_neighbour_ok(
                            info,
                            sps,
                            pps,
                            layout,
                            xl,
                            yl,
                            bx as u32 * sw,
                            by as u32 * sh,
                        ))
                    {
                        return;
                    }
                    let i = (y - y0 - first) as usize * stride + x as usize;
                    let at = i + stride;
                    let v = src[at].to_i32();
                    let a = src[(at as isize - step) as usize].to_i32();
                    let b = src[(at as isize + step) as usize].to_i32();
                    let edge = (2 + (v - a).signum() + (v - b).signum()) as usize;
                    let off = eo[edge];
                    if off != 0 {
                        dst[i] = T::from_clamped(v + i32::from(off), max);
                    }
                };
                // Those before `xs`, then those from `xe` on.
                let (xs, xe) = if interior { (xs, xe) } else { (x1, x1) };
                (x0..xs).for_each(&mut check_x);
                (xe..x1).for_each(check_x);
            }
        }
    }
}

/// Whether a neighbouring sample may be used by edge offset (§8.7.3.2): same slice, or the
/// slice decoded later allows filtering across slices; same tile, or tiles allow it.
#[allow(clippy::too_many_arguments)]
fn sao_neighbour_ok(
    info: &FilterInfo,
    sps: &Sps,
    pps: &Pps,
    layout: &CtbLayout,
    x: u32,
    y: u32,
    xn: u32,
    yn: u32,
) -> bool {
    let (s, sn) = (info.slice[info.at(x, y)], info.slice[info.at(xn, yn)]);
    if s != sn {
        let later = s.max(sn);
        if !info.slices[usize::from(later)].loop_filter_across_slices {
            return false;
        }
    }
    let l = sps.log2_ctb_size;
    let ctb = |x: u32, y: u32| (y >> l) * layout.width + (x >> l);
    if let Some(t) = &pps.tiles
        && !t.loop_filter_across_tiles_enabled_flag
        && layout.tile_of_rs(ctb(x, y)) != layout.tile_of_rs(ctb(xn, yn))
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(l0: Option<(i32, [i16; 2])>, l1: Option<(i32, [i16; 2])>) -> EdgeMotion {
        let mv = [l0, l1].map(|v| v.map_or([0; 2], |v| v.1));
        EdgeMotion::new(mv, [l0, l1].map(|v| v.map(|v| (v.0, false))))
    }

    /// Those of `Slices::decode_plane`: a picture, and those of two other layers.
    #[test]
    fn pictures_of_other_layers_are_others() {
        for poc in [0, 1, -1, i32::MAX] {
            let layer = |n: i32| m(Some((poc.wrapping_add((1 << 29) + n), [0; 2])), None);
            let pictures = [m(Some((poc, [0; 2])), None), layer(0), layer(1)];
            for (i, &p) in pictures.iter().enumerate() {
                for (j, &q) in pictures.iter().enumerate() {
                    assert_eq!(motion_strength(p, q), i32::from(i != j));
                }
            }
        }
    }

    #[test]
    fn bi_predicted_edges() {
        let bi = m(Some((0, [0, 0])), Some((8, [16, 0])));
        // Same pictures in the other list order, vectors paired by picture.
        assert_eq!(
            motion_strength(bi, m(Some((8, [17, 0])), Some((0, [3, 0])))),
            0
        );
        assert_eq!(
            motion_strength(bi, m(Some((8, [20, 0])), Some((0, [0, 0])))),
            1
        );
        // Another picture, or one vector against two.
        assert_eq!(
            motion_strength(bi, m(Some((0, [0, 0])), Some((4, [16, 0])))),
            1
        );
        assert_eq!(motion_strength(bi, m(Some((0, [0, 0])), None)), 1);
        // Both vectors on one picture: either pairing may match.
        let same = m(Some((0, [0, 0])), Some((0, [8, 0])));
        assert_eq!(
            motion_strength(same, m(Some((0, [8, 0])), Some((0, [0, 0])))),
            0
        );
        assert_eq!(
            motion_strength(same, m(Some((0, [8, 0])), Some((0, [4, 0])))),
            1
        );
        // Uni-prediction from either list compares picture and vector.
        assert_eq!(
            motion_strength(m(None, Some((8, [1, 1]))), m(Some((8, [0, 0])), None)),
            0
        );
    }
}
