//! In-loop filters (H.265 §8.7): deblocking filter, then sample adaptive offset (SAO).
//!
//! Both run on the whole picture after all coding units have been reconstructed. The boundary
//! strength of each edge (§8.7.2.4) comes from the prediction mode, the coded residual and the
//! motion on both sides.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use crate::Cancel;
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
    /// The unit belongs to a luma transform block with non-zero coefficients.
    pub coded: Vec<bool>,
    /// Motion of the unit, for the boundary strength of inter blocks.
    pub motion: Vec<EdgeMotion>,
    /// `QpY` of the coding unit covering each unit.
    pub qp_y: Vec<i8>,
    /// Samples that must not be modified by filters (PCM with loop filter disabled, or
    /// transquant bypass).
    pub no_filter: Vec<bool>,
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
pub use crate::inter::ColMotion as EdgeMotion;

/// Boundary strength of the edge between units `p` and `iq` (§8.7.2.4); `transform_edge`
/// tells whether the edge is a transform block edge.
#[inline]
fn boundary_strength(info: &FilterInfo, ip: usize, iq: usize, transform_edge: bool) -> i32 {
    if info.intra[ip] || info.intra[iq] {
        return 2;
    }
    if transform_edge && (info.coded[ip] || info.coded[iq]) {
        return 1;
    }
    if info.motion.is_empty() {
        return 0;
    }
    motion_strength(info.motion[ip], info.motion[iq])
}

/// Boundary strength between two inter blocks from their motion (§8.7.2.4): 1 when they use
/// different reference pictures, a different number of vectors, or vectors at least one
/// integer sample apart; 0 otherwise.
#[inline]
fn motion_strength(p: EdgeMotion, q: EdgeMotion) -> i32 {
    let far = |a: [i16; 2], b: [i16; 2]| {
        (i32::from(a[0]) - i32::from(b[0])).abs() >= 4
            || (i32::from(a[1]) - i32::from(b[1])).abs() >= 4
    };
    // The (POC, vector) pairs of the lists used, without allocating.
    let vectors = |m: &EdgeMotion| {
        let mut v = [(0, [0i16; 2]); 2];
        let mut n = 0;
        for l in 0..2 {
            if let Some(poc) = m.ref_poc[l] {
                v[n] = (poc, m.mv[l]);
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
struct Thresholds {
    beta: [i16; 128],
    /// For the boundary strengths 1 and 2.
    tc: [[i16; 128]; 2],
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
        Self {
            beta: by_qp(
                &|q| beta_prime((q + beta_offset).clamp(0, 51)),
                sps.bit_depth_luma,
            ),
            tc: [0, 2].map(|more| by_qp(&|q| tc(q + more), sps.bit_depth_luma)),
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
    let has_no_filter = ctx.info.no_filter.iter().any(|&v| v);
    // A picture can have a slice per block: those of the same offsets share their thresholds.
    let offsets = |slice: &SliceFilterParams| (slice.beta_offset_div2, slice.tc_offset_div2);
    let mut by_offsets = BTreeMap::new();
    for slice in &ctx.info.slices {
        by_offsets
            .entry(offsets(slice))
            .or_insert_with(|| Thresholds::new(slice, ctx.sps, ctx.pps));
    }
    let slices = ctx.info.slices.iter();
    let thresholds: &Vec<_> = &slices.map(|slice| &by_offsets[&offsets(slice)]).collect();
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
        if edges == Edges::Border {
            if c > 0 {
                deblock_chroma::<false, T>(
                    c,
                    rows,
                    first,
                    widths[c],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
            } else if ctx.sps.bit_depth_luma <= 10 {
                deblock_luma::<false, T, i16>(
                    rows,
                    first,
                    widths[0],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
            } else {
                deblock_luma::<false, T, i32>(
                    rows,
                    first,
                    widths[0],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
            }
        } else if c == 0 {
            // The filters do not overflow 16 bits up to 10 bits per sample.
            if ctx.sps.bit_depth_luma <= 10 {
                deblock_luma::<true, T, i16>(
                    rows,
                    first,
                    widths[0],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
                deblock_luma::<false, T, i16>(
                    rows,
                    first,
                    widths[0],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
            } else {
                deblock_luma::<true, T, i32>(
                    rows,
                    first,
                    widths[0],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
                deblock_luma::<false, T, i32>(
                    rows,
                    first,
                    widths[0],
                    ctx,
                    thresholds,
                    has_no_filter,
                );
            }
        } else {
            deblock_chroma::<true, T>(c, rows, first, widths[c], ctx, thresholds, has_no_filter);
            deblock_chroma::<false, T>(c, rows, first, widths[c], ctx, thresholds, has_no_filter);
        }
    });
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

    // The filter of the four lines at a place of the edge grid.
    let segment = |xq: u32, yq: u32| -> Option<Segment> {
        let iq = (yq as usize >> 2) * w4 + (xq as usize >> 2);
        let edge = info.edges[iq];
        if edge & any_edge == 0 {
            return None;
        }
        if !all_edges_filtered {
            let (xp, yp) = if VERTICAL { (xq - 1, yq) } else { (xq, yq - 1) };
            if !edge_filtered(info, sps, pps, layout, xq, yq, xp, yp) {
                return None;
            }
        }
        let ip = if VERTICAL { iq - 1 } else { iq - w4 };
        let bs = boundary_strength(info, ip, iq, edge & edge_bit != 0);
        if bs == 0 {
            return None;
        }
        let slice = if single_slice {
            0
        } else {
            usize::from(info.slice[iq])
        };
        let (table, qp) = (&thresholds[slice], mean_qp(info, ip, iq));
        let beta = i32::from(table.beta[qp]);
        let tc = i32::from(table.tc[usize::from(bs == 2)][qp]);
        let (no_p, no_q) = if has_no_filter {
            (info.no_filter[ip], info.no_filter[iq])
        } else {
            (false, false)
        };
        (beta != 0 && tc != 0).then_some(Segment {
            beta,
            tc,
            no_p,
            no_q,
        })
    };

    // Two segments at a time along the edges of the 8×8 grid.
    let (y_start, x_start) = if VERTICAL {
        (first, 8)
    } else {
        ((first + 1).next_multiple_of(8), 0)
    };
    for yq in (y_start..end).step_by(8) {
        let row = (yq as usize >> 2) * w4;
        // Most places have no edge: whether the two segments of each have one.
        let near = &info.edges[row..row + w4];
        let far = match info.edges.get(row + w4..row + 2 * w4) {
            Some(far) if VERTICAL => far,
            _ => near,
        };
        for xq in (x_start..w).step_by(8) {
            let x4 = xq as usize >> 2;
            let edges = near[x4] | if VERTICAL { far[x4] } else { near[x4 + 1] };
            if edges & any_edge == 0 {
                continue;
            }
            let two = if VERTICAL {
                [
                    segment(xq, yq),
                    (yq + 4 < end).then(|| segment(xq, yq + 4)).flatten(),
                ]
            } else {
                [segment(xq, yq), segment(xq + 4, yq)]
            };
            if two.iter().all(Option::is_none) {
                continue;
            }
            let start = if VERTICAL {
                (yq - first) as usize * stride + xq as usize - 4
            } else {
                (yq - first - 4) as usize * stride + xq as usize
            };
            let mut block = [[T::default(); 8]; 8];
            for (to, row) in block.iter_mut().zip(plane[start..].chunks(stride)) {
                to.copy_from_slice(&row[..8]);
            }
            if filter_luma::<VERTICAL, T, L>(&mut block, &two, max) {
                for (row, from) in plane[start..].chunks_mut(stride).zip(&block) {
                    row[..8].copy_from_slice(from);
                }
            }
        }
    }
}

/// How four lines across a luma edge are filtered.
struct Segment {
    beta: i32,
    tc: i32,
    /// Samples before (`p`) or after (`q`) the edge that keep their values.
    no_p: bool,
    no_q: bool,
}

/// Filters the eight lines across a luma edge in the middle of `block`, vertical or not, half of
/// them by each segment (§8.7.2.5). Returns whether there was something to filter.
#[inline(always)]
fn filter_luma<const VERTICAL: bool, T: PlaneSample, L: Lane>(
    block: &mut [[T; 8]; 8],
    segments: &[Option<Segment>; 2],
    max: i32,
) -> bool {
    // The largest changes of the samples, 0 in the lines that a filter leaves as they are: by the
    // strong filter, then by the normal one, whose second samples have their own on each side.
    let mut strong = [0; 2];
    let mut normal = [[0; 3]; 2];
    for (i, s) in segments.iter().enumerate() {
        let Some(s) = s else { continue };
        let line = |k: usize| -> [i32; 8] {
            if VERTICAL {
                block[4 * i + k].map(T::to_i32)
            } else {
                block.each_ref().map(|row| row[4 * i + k].to_i32())
            }
        };
        let (first, last) = (line(0), line(3));
        let bends = |l: &[i32; 8]| {
            (
                (l[1] - 2 * l[2] + l[3]).abs(),
                (l[6] - 2 * l[5] + l[4]).abs(),
            )
        };
        let ((dp0, dq0), (dp3, dq3)) = (bends(&first), bends(&last));
        if dp0 + dq0 + dp3 + dq3 >= s.beta {
            continue;
        }
        let flat = |l: &[i32; 8], bend: i32| {
            2 * bend < (s.beta >> 2)
                && (l[0] - l[3]).abs() + (l[4] - l[7]).abs() < (s.beta >> 3)
                && (l[3] - l[4]).abs() < ((5 * s.tc + 1) >> 1)
        };
        if flat(&first, dp0 + dq0) && flat(&last, dp3 + dq3) {
            strong[i] = 2 * s.tc;
        } else {
            let side = (s.beta + (s.beta >> 1)) >> 3;
            let second = |bend: i32| if bend < side { s.tc >> 1 } else { 0 };
            normal[i] = [s.tc, second(dp0 + dp3), second(dq0 + dq3)];
        }
    }
    if strong == [0; 2] && normal == [[0; 3]; 2] {
        return false;
    }

    let mut lines = [[L::from(0); 8]; 8];
    for (line, row) in lines.iter_mut().zip(block.iter()) {
        for (o, &v) in line.iter_mut().zip(row) {
            *o = L::of(v.to_i32());
        }
    }
    if VERTICAL {
        lines = transpose8x8(lines);
    }
    let before = lines;
    if strong != [0; 2] {
        filter_strong(&mut lines, by_line(strong));
    }
    if normal != [[0; 3]; 2] {
        let limits = [0, 1, 2].map(|k| by_line(normal.map(|n| n[k])));
        filter_normal(&mut lines, limits, L::of(max));
    }
    for (i, s) in segments.iter().enumerate() {
        let Some(s) = s else { continue };
        for (side, kept) in [s.no_p, s.no_q].into_iter().enumerate() {
            if kept {
                for (line, before) in lines.iter_mut().zip(&before).skip(4 * side).take(4) {
                    line[4 * i..][..4].copy_from_slice(&before[4 * i..][..4]);
                }
            }
        }
    }
    if VERTICAL {
        lines = transpose8x8(lines);
    }
    for (row, line) in block.iter_mut().zip(&lines) {
        for (o, &v) in row.iter_mut().zip(line) {
            *o = T::from_in_range(v.int());
        }
    }
    true
}

/// The value of each segment for its four lines. They are small enough for any lane.
#[inline(always)]
fn by_line<L: Lane>(of: [i32; 2]) -> [L; 8] {
    let [a, b] = of.map(|v| L::from(v as i16));
    [a, a, a, a, b, b, b, b]
}

/// The strong filter (§8.7.2.5.7) of the lines given by distance to the edge, `p3` to `q3`, which
/// changes samples by `limit` at most.
#[inline(always)]
fn filter_strong<L: Lane>(lines: &mut [[L; 8]; 8], limit: [L; 8]) {
    let [p3, p2, p1, p0, q0, q1, q2, q3] = *lines;
    let (two, three, four) = (L::from(2), L::from(3), L::from(4));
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

/// The normal filter (§8.7.2.5.7) of the lines given by distance to the edge. `limits` are the
/// largest changes of `p0` and `q0`, of `p1`, and of `q1`.
#[inline(always)]
fn filter_normal<L: Lane>(lines: &mut [[L; 8]; 8], limits: [[L; 8]; 3], max: L) {
    let [_, p2, p1, p0, q0, q1, q2, _] = *lines;
    let [tc, tc_p, tc_q] = limits;
    let (zero, one) = (L::from(0), L::from(1));
    for k in 0..8 {
        let delta = (L::from(9) * (q0[k] - p0[k]) - L::from(3) * (q1[k] - p1[k]) + L::from(8)) >> 4;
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

/// Swaps rows and columns, in three rounds of interleaving that are one instruction each.
#[inline(always)]
fn transpose8x8<L: Copy>(m: [[L; 8]; 8]) -> [[L; 8]; 8] {
    let round = |m: [[L; 8]; 8]| {
        let low = |a: [L; 8], b: [L; 8]| [a[0], b[0], a[1], b[1], a[2], b[2], a[3], b[3]];
        let high = |a: [L; 8], b: [L; 8]| [a[4], b[4], a[5], b[5], a[6], b[6], a[7], b[7]];
        [
            low(m[0], m[4]),
            high(m[0], m[4]),
            low(m[1], m[5]),
            high(m[1], m[5]),
            low(m[2], m[6]),
            high(m[2], m[6]),
            low(m[3], m[7]),
            high(m[3], m[7]),
        ]
    };
    round(round(round(m)))
}

/// The mean `QpY` of two units, rounded up, as [`Thresholds`] count it.
#[inline(always)]
fn mean_qp(info: &FilterInfo, ip: usize, iq: usize) -> usize {
    (((i32::from(info.qp_y[iq]) + i32::from(info.qp_y[ip]) + 1) >> 1) + 64) as usize & 127
}

/// Applies the chroma deblocking filter across vertical (`VERTICAL`) or horizontal edges of the
/// rows of component `c` from `first` on.
fn deblock_chroma<const VERTICAL: bool, T: PlaneSample>(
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
    let stride = cw as usize;
    let end = first + (plane.len() / stride) as u32;
    let bit_depth = i32::from(sps.bit_depth_chroma);
    let max = (1 << bit_depth) - 1;
    let edge_bit = if VERTICAL { 1 } else { 2 };
    let any_edge = edge_bit | (edge_bit << 2);
    let all_edges_filtered = ctx.single_area();
    let unit_y = (4 / sh).max(1) as usize;
    let unit_x = (4 / sw).max(1) as usize;

    let (yc_start, yc_step, xc_start, xc_step) = if VERTICAL {
        (first, unit_y, 8, 8)
    } else {
        ((first + 1).next_multiple_of(8), 8, 0, unit_x)
    };
    {
        // Chroma edges lie on an 8×8 grid of chroma samples, traversed row-major in 4×4-luma groups.
        for yc in (yc_start..end).step_by(yc_step) {
            let y_count = if VERTICAL {
                (end - yc).min(unit_y as u32) as usize
            } else {
                1
            };
            for xc in (xc_start..cw).step_by(xc_step) {
                let x_count = if VERTICAL {
                    1
                } else {
                    (cw - xc).min(unit_x as u32) as usize
                };
                let (xq, yq) = (xc * sw, yc * sh);
                let (xp, yp) = if VERTICAL { (xq - 1, yq) } else { (xq, yq - 1) };
                let iq = info.at(xq, yq);
                if info.edges[iq] & any_edge == 0
                    || (!all_edges_filtered
                        && !edge_filtered(info, sps, pps, layout, xq, yq, xp, yp))
                {
                    continue;
                }
                let ip = info.at(xp, yp);
                // Chroma is only filtered across edges of intra blocks (bS = 2).
                if !info.intra[ip] && !info.intra[iq] {
                    continue;
                }
                let slice = usize::from(info.slice[iq]);
                let tc = i32::from(thresholds[slice].chroma_tc[c - 1][mean_qp(info, ip, iq)]);
                if tc == 0 {
                    continue;
                }
                let (no_p, no_q) = if has_no_filter {
                    (info.no_filter[ip], info.no_filter[iq])
                } else {
                    (false, false)
                };
                if VERTICAL {
                    for dy in 0..y_count {
                        let base = ((yc - first) as usize + dy) * stride + (xc as usize - 2);
                        let s = &plane[base..base + 4];
                        let (p1, p0, q0, q1) =
                            (s[0].to_i32(), s[1].to_i32(), s[2].to_i32(), s[3].to_i32());
                        let delta = ((((q0 - p0) << 2) + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                        if !no_p {
                            plane[base + 1] = T::from_clamped(p0 + delta, max);
                        }
                        if !no_q {
                            plane[base + 2] = T::from_clamped(q0 - delta, max);
                        }
                    }
                } else {
                    let base = (yc - first - 2) as usize * stride + xc as usize;
                    let (p1, rest) = plane[base..].split_at_mut(stride);
                    let (p0, rest) = rest.split_at_mut(stride);
                    let (q0, q1) = rest.split_at_mut(stride);
                    let p = p1[..x_count].iter().zip(&mut p0[..x_count]);
                    let q = q0[..x_count].iter_mut().zip(&q1[..x_count]);
                    for ((p1, p0), (q0, q1)) in p.zip(q) {
                        let (p, q) = (p0.to_i32(), q0.to_i32());
                        let delta = (((q - p) << 2) + p1.to_i32() - q1.to_i32() + 4) >> 3;
                        let delta = delta.clamp(-tc, tc);
                        if !no_p {
                            *p0 = T::from_clamped(p + delta, max);
                        }
                        if !no_q {
                            *q0 = T::from_clamped(q - delta, max);
                        }
                    }
                }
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
    pub(crate) params: &'a [SaoParams],
    /// Units that SAO leaves as they are; empty if there are none.
    pub(crate) no_filter: &'a [bool],
}

/// Applies SAO to a row of CTBs of component `c`, on a copy in `scratch`. `around` has the lines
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

/// Applies SAO to `dst`, the row `cy` of CTBs of a colour plane. `src` holds the same samples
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
                for y in y0..y1 {
                    let row = (y - y0) as usize * stride;
                    let samples = &mut dst[row + x0 as usize..row + x1 as usize];
                    if max < 1 << 14 {
                        band_offset::<T, i16>(samples, shift, band, offsets, max);
                    } else {
                        band_offset::<T, i32>(samples, shift, band, offsets, max);
                    }
                }
            } else {
                for y in y0..y1 {
                    for x in x0..x1 {
                        if no_filter(x * sw, y * sh) {
                            continue;
                        }
                        let i = (y - y0) as usize * stride + x as usize;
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
            for y in y0..y1 {
                let above = dy == 0 || y > y0 || (all_neighbours_ok && y > 0);
                let below = dy == 0 || y + 1 < y1 || (all_neighbours_ok && y + 1 < ph);
                let interior = clean && above && below && xe > xs;
                if interior {
                    let row = (y - y0) as usize * stride;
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
                }
                let check_x = |x: u32| {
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
                    let i = (y - y0) as usize * stride + x as usize;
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
                if interior {
                    (x0..xs).chain(xe..x1).for_each(check_x);
                } else {
                    (x0..x1).for_each(check_x);
                }
            }
        }
    }
}

/// Adds the offsets of four bands of `1 << shift` values from `band` on (§8.7.3.2).
#[inline(always)]
fn band_offset<T: PlaneSample, L: Lane>(
    samples: &mut [T],
    shift: u8,
    band: u8,
    offsets: [i16; 4],
    max: i32,
) {
    // Four comparisons instead of a table: they work on many samples at a time.
    let bands = [0, 1, 2, 3].map(|k| L::from(i16::from(band.wrapping_add(k) & 31)));
    let offsets = offsets.map(L::from);
    let (zero, max) = (L::from(0), L::of(max));
    for d in samples {
        let v = L::of(d.to_i32());
        let mut offset = zero;
        for k in 0..4 {
            if v >> shift == bands[k] {
                offset = offsets[k];
            }
        }
        *d = T::from_in_range((v + offset).clamp(zero, max).int());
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
        EdgeMotion {
            mv: [l0.map_or([0; 2], |v| v.1), l1.map_or([0; 2], |v| v.1)],
            ref_poc: [l0.map(|v| v.0), l1.map(|v| v.0)],
            ref_lt: [false; 2],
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
