//! The loop filters run once all tiles are decoded (AV1 §7.14–§7.17): deblocking, CDEF,
//! horizontal superres upscaling (§7.16), then loop restoration.

use std::sync::{Mutex, PoisonError};

use super::inter::{GLOBAL_GLOBALMV, GLOBALMV, NEARESTMV};
use super::{FrameState, INTRA_FRAME, LrUnit, round2};
use crate::frame::RestorationType;
use crate::predict::{Plane, Sample};
use crate::spec_tables::{
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, SGR_PARAMS, SUBSAMPLED_SIZE, TX_HEIGHT, TX_WIDTH,
};

const SEG_LVL_ALT_LF_Y_V: usize = 1;
const MAX_LOOP_FILTER: i32 = 63;

const CDEF_UV_DIR: [[[usize; 8]; 2]; 2] = [
    [[0, 1, 2, 3, 4, 5, 6, 7], [1, 2, 2, 2, 3, 4, 6, 0]],
    [[7, 0, 2, 4, 5, 6, 6, 6], [0, 1, 2, 3, 4, 5, 6, 7]],
];
const CDEF_DIRECTIONS: [[[isize; 2]; 2]; 8] = [
    [[-1, 1], [-2, 2]],
    [[0, 1], [-1, 2]],
    [[0, 1], [0, 2]],
    [[0, 1], [1, 2]],
    [[1, 1], [2, 2]],
    [[1, 0], [2, 1]],
    [[1, 0], [2, 0]],
    [[1, 0], [2, -1]],
];
const CDEF_PRI_TAPS: [[i16; 2]; 2] = [[4, 2], [3, 3]];
const CDEF_SEC_TAPS: [i16; 2] = [2, 1];
/// What the CDEF filter finds where cdef_get_at() has no sample.
/// Far from every sample, so it never adds to the sum; the maximum is signed and the minimum
/// unsigned, so neither keeps it.
const UNAVAILABLE: i16 = -(1 << 14);
/// Side of the padded block CDEF filters: 8 samples and 2 on each side.
const CDEF_BUF: usize = 12;

const SGRPROJ_RST_BITS: u32 = 4;
const SGRPROJ_PRJ_BITS: u32 = 7;
const SGRPROJ_MTABLE_BITS: u32 = 20;
const SGRPROJ_RECIP_BITS: u32 = 12;
const SGRPROJ_SGR_BITS: u32 = 8;
const FILTER_BITS: u32 = 7;

/// Normative 8-tap polyphase filter for AV1 §7.16 horizontal super-resolution upscaling.
const UPSCALING_FILTER: [[i16; 8]; 64] = [
    [0, 0, 0, 128, 0, 0, 0, 0],
    [0, 0, -1, 128, 2, -1, 0, 0],
    [0, 1, -3, 127, 4, -2, 1, 0],
    [0, 1, -4, 127, 6, -3, 1, 0],
    [0, 2, -6, 126, 8, -3, 1, 0],
    [0, 2, -7, 125, 11, -4, 1, 0],
    [-1, 2, -8, 125, 13, -5, 2, 0],
    [-1, 3, -9, 124, 15, -6, 2, 0],
    [-1, 3, -10, 123, 18, -6, 2, -1],
    [-1, 3, -11, 122, 20, -7, 3, -1],
    [-1, 4, -12, 121, 22, -8, 3, -1],
    [-1, 4, -13, 120, 25, -9, 3, -1],
    [-1, 4, -14, 118, 28, -9, 3, -1],
    [-1, 4, -15, 117, 30, -10, 4, -1],
    [-1, 5, -16, 116, 32, -11, 4, -1],
    [-1, 5, -16, 114, 35, -12, 4, -1],
    [-1, 5, -17, 112, 38, -12, 4, -1],
    [-1, 5, -18, 111, 40, -13, 5, -1],
    [-1, 5, -18, 109, 43, -14, 5, -1],
    [-1, 6, -19, 107, 45, -14, 5, -1],
    [-1, 6, -19, 105, 48, -15, 5, -1],
    [-1, 6, -19, 103, 51, -16, 5, -1],
    [-1, 6, -20, 101, 53, -16, 6, -1],
    [-1, 6, -20, 99, 56, -17, 6, -1],
    [-1, 6, -20, 97, 58, -17, 6, -1],
    [-1, 6, -20, 95, 61, -18, 6, -1],
    [-2, 7, -20, 93, 64, -18, 6, -2],
    [-2, 7, -20, 91, 66, -19, 6, -1],
    [-2, 7, -20, 88, 69, -19, 6, -1],
    [-2, 7, -20, 86, 71, -19, 6, -1],
    [-2, 7, -20, 84, 74, -20, 7, -2],
    [-2, 7, -20, 81, 76, -20, 7, -1],
    [-2, 7, -20, 79, 79, -20, 7, -2],
    [-1, 7, -20, 76, 81, -20, 7, -2],
    [-2, 7, -20, 74, 84, -20, 7, -2],
    [-1, 6, -19, 71, 86, -20, 7, -2],
    [-1, 6, -19, 69, 88, -20, 7, -2],
    [-1, 6, -19, 66, 91, -20, 7, -2],
    [-2, 6, -18, 64, 93, -20, 7, -2],
    [-1, 6, -18, 61, 95, -20, 6, -1],
    [-1, 6, -17, 58, 97, -20, 6, -1],
    [-1, 6, -17, 56, 99, -20, 6, -1],
    [-1, 6, -16, 53, 101, -20, 6, -1],
    [-1, 5, -16, 51, 103, -19, 6, -1],
    [-1, 5, -15, 48, 105, -19, 6, -1],
    [-1, 5, -14, 45, 107, -19, 6, -1],
    [-1, 5, -14, 43, 109, -18, 5, -1],
    [-1, 5, -13, 40, 111, -18, 5, -1],
    [-1, 4, -12, 38, 112, -17, 5, -1],
    [-1, 4, -12, 35, 114, -16, 5, -1],
    [-1, 4, -11, 32, 116, -16, 5, -1],
    [-1, 4, -10, 30, 117, -15, 4, -1],
    [-1, 3, -9, 28, 118, -14, 4, -1],
    [-1, 3, -9, 25, 120, -13, 4, -1],
    [-1, 3, -8, 22, 121, -12, 4, -1],
    [-1, 3, -7, 20, 122, -11, 3, -1],
    [-1, 2, -6, 18, 123, -10, 3, -1],
    [0, 2, -6, 15, 124, -9, 3, -1],
    [0, 2, -5, 13, 125, -8, 2, -1],
    [0, 1, -4, 11, 125, -7, 2, 0],
    [0, 1, -3, 8, 126, -6, 2, 0],
    [0, 1, -3, 6, 127, -4, 1, 0],
    [0, 1, -2, 4, 127, -3, 1, 0],
    [0, 0, -1, 2, 128, -1, 0, 0],
];

impl<S: Sample> FrameState<'_, S> {
    /// Runs all loop-filter stages that follow deblocking (CDEF, superres upscaling, loop restoration).
    pub(super) fn apply_post_deblock_filters(&mut self, threads: usize) {
        let uses_cdef = self.cdef_idx.iter().any(|&i| i != -1);
        let uses_superres = self.fh.upscaled_width != self.fh.frame_width;
        let uses_lr = self.lr_units.iter().any(|u| !u.is_empty());
        if !uses_cdef && !uses_superres && !uses_lr {
            return;
        }
        // Restoration reads deblocked rows next to its stripes only: saved before CDEF, or after
        // the upscaling that they need too.
        let deblocked = (uses_superres && uses_lr && uses_cdef).then(|| self.planes.clone());
        let mut edges = Vec::new();
        if uses_lr && !uses_superres {
            edges = self.stripe_edges(&self.planes);
        }
        if uses_cdef {
            self.cdef(threads);
        }
        if uses_superres {
            self.planes = self.upscale_planes(&self.planes, threads);
            if uses_lr {
                edges = match deblocked {
                    Some(planes) => self.stripe_edges(&self.upscale_planes(&planes, threads)),
                    None => self.stripe_edges(&self.planes),
                };
            }
        }
        if uses_lr {
            self.restore(&edges, threads);
        }
    }

    /// The filtering steps of `decode_frame_wrapup()`.
    pub(super) fn apply_filters(&mut self, mut threads: usize) {
        if !self.fh.is_intra() {
            // Most of an inter frame needs little filtering: starting a thread must be worth it.
            threads = threads.min(1 + 16 * self.mi_rows * self.mi_cols / super::INTER_AREA);
        }
        let lf = &self.fh.loop_filter;
        if lf.level[0] != 0 || lf.level[1] != 0 {
            self.deblock(threads);
        }
        self.apply_post_deblock_filters(threads);
    }

    /// §7.16 horizontal super-resolution upscaling (`upscale()`).
    fn upscale_planes(&self, src: &[Plane<S>], threads: usize) -> Vec<Plane<S>> {
        let max_sample = (1i32 << self.bit_depth) - 1;
        let mut out = Vec::with_capacity(self.num_planes);
        for (plane_idx, p) in src.iter().enumerate() {
            let (sx, sy) = self.sub(plane_idx);
            let down_w = ((self.fh.frame_width as usize) + sx) >> sx;
            let up_w = ((self.fh.upscaled_width as usize) + sx) >> sx;
            let rows = (p.data.len() / p.stride).max(((self.fh.frame_height as usize) + sy) >> sy);
            let mut dst = Plane {
                data: vec![S::ZERO; rows * up_w],
                stride: up_w,
                x0: 0,
                y0: 0,
            };
            if down_w == up_w {
                for (d, s) in dst.data.chunks_mut(up_w).zip(p.data.chunks(p.stride)) {
                    d.copy_from_slice(&s[..up_w]);
                }
                out.push(dst);
                continue;
            }
            let dw = down_w as i64;
            let uw = up_w as i64;
            let step = ((dw << 14) + uw / 2) / uw;
            let err = uw * step - (dw << 14);
            let initial_subpel_x = (((-(uw - dw) << 13) + uw / 2) / uw) + (1 << 7) - err / 2;
            let max_x = (((self.mi_cols >> sx) * 4).min(p.stride)) as isize - 1;
            let band_rows = (64 >> sy).max(1);
            let s_data = &p.data;
            let s_stride = p.stride;
            let jobs: Vec<_> = dst.data.chunks_mut(band_rows * up_w).enumerate().collect();
            run(jobs, threads, |(chunk_idx, band)| {
                let first_row = chunk_idx * band_rows;
                for (local_y, out_row) in band.chunks_mut(up_w).enumerate() {
                    let y = first_row + local_y;
                    let src_row = &s_data[y * s_stride..(y + 1) * s_stride];
                    let mut subpel_x = initial_subpel_x;
                    for out_px in out_row.iter_mut() {
                        let int_x = (subpel_x >> 14) as isize;
                        let phase = ((subpel_x >> 8) & 63) as usize;
                        let coeffs = &UPSCALING_FILTER[phase];
                        let mut sum = 0i32;
                        for (k, &c) in coeffs.iter().enumerate() {
                            let sx = (int_x + k as isize - 3).clamp(0, max_x) as usize;
                            sum += src_row[sx].to_i32() * i32::from(c);
                        }
                        *out_px = S::from_i32(round2(sum, FILTER_BITS).clamp(0, max_sample));
                        subpel_x += step;
                    }
                }
            });
            out.push(dst);
        }
        out
    }

    /// The first luma row of each band of 64 rows that the filters split the frame into.
    fn band_starts(&self) -> Vec<usize> {
        let rows = self.planes[0].data.len() / self.planes[0].stride;
        (0..rows).step_by(64).collect()
    }

    /// The bands of every plane that start at luma rows `starts`.
    pub(super) fn bands<'a>(
        &self,
        planes: &'a mut [Plane<S>],
        starts: &[usize],
    ) -> Vec<Vec<Band<'a, S>>> {
        let mut per_plane: Vec<_> = planes
            .iter_mut()
            .enumerate()
            .map(|(plane, p)| {
                let sy = self.sub(plane).1;
                let cuts: Vec<usize> = starts.iter().map(|&y| y >> sy).collect();
                bands(&mut p.data, p.stride, &cuts).into_iter()
            })
            .collect();
        starts
            .iter()
            .map(|_| per_plane.iter_mut().filter_map(Iterator::next).collect())
            .collect()
    }

    // §7.14: deblocking, in place.

    /// Precomputed uniform loop filter levels for `[y_v, y_h, u, v]` when no per-block deltas apply.
    pub(super) fn deblock_uniform_levels(&self) -> Option<[i32; 4]> {
        let fh = self.fh;
        let uniform = !fh.delta_lf_present
            && !fh.segmentation.enabled
            && (!fh.loop_filter.delta_enabled || fh.is_intra());
        uniform.then(|| {
            [(0, 0), (0, 1), (1, 0), (2, 0)]
                .map(|(plane, pass)| self.filter_level(self.mi_row0, self.mi_col0, plane, pass))
        })
    }

    /// Deblocks pass 0 (vertical) and interior pass 1 (horizontal, skipping the first row of
    /// non-top bands) for a single 64-row band across all planes.
    pub(super) fn deblock_band(
        &self,
        bands: &mut [Band<'_, S>],
        levels: &Option<[i32; 4]>,
        limits: &[Limits<S>; 64],
    ) {
        for group in filter_planes(self.num_planes, self.fh.loop_filter.level, *levels) {
            let plane = group.start;
            let bands = &mut bands[group];
            let band = &bands[0];
            let sy = self.sub(plane).1;
            let first = (band.first << sy) / 4;
            let end = (((band.first + band.rows()) << sy) / 4).min(self.mi_rows);
            if first >= end {
                continue;
            }
            self.deblock_area(plane, 0, first..end, 0..self.mi_cols, bands, levels, limits);
            let skip = if first > 0 { 1 << sy } else { 0 };
            self.deblock_area(
                plane,
                1,
                first + skip..end,
                0..self.mi_cols,
                bands,
                levels,
                limits,
            );
        }
    }

    /// Deblocks the horizontal seam between `above` (owned by `above_state`) and `below` (owned
    /// by `self`) in place without copying the surrounding rows.
    pub(super) fn deblock_seam(
        &self,
        above_state: &Self,
        above: &mut [Band<'_, S>],
        below: &mut [Band<'_, S>],
        levels: &Option<[i32; 4]>,
        limits: &[Limits<S>; 64],
    ) {
        let is_intra = self.fh.is_intra();
        let cols = 0..self.mi_cols.min(self.fh.frame_width.div_ceil(4) as usize);
        for group in filter_planes(self.num_planes, self.fh.loop_filter.level, *levels) {
            let plane = group.start;
            let (sx, sy) = self.sub(plane);
            let row = (below[group.start].first << sy) / 4;
            if row >= self.mi_rows.min(self.fh.frame_height.div_ceil(4) as usize) {
                continue;
            }
            let uniform = levels.map(|l| l[if plane == 0 { 1 } else { plane + 1 }]);
            if uniform == Some(0) {
                continue;
            }
            let (a_band, a_other) = above[group.clone()].split_first_mut().expect("plane");
            let (b_band, b_other) = below[group.clone()].split_first_mut().expect("plane");
            let mut chroma_v = a_other
                .first_mut()
                .zip(b_other.first_mut())
                .zip(levels.as_ref())
                .map(|((av, bv), lvls)| (av, bv, GroupLimits::Uniform(&limits[lvls[3] as usize])));
            let g_limits = match uniform {
                Some(lvl) => GroupLimits::Uniform(&limits[lvl as usize]),
                None => GroupLimits::PerEdge(limits),
            };
            let max_s = if plane == 0 { 2 } else { 1 };
            let y_b = (row - self.mi_row0) >> sy;
            let y_a = (row - (1 << sy) - above_state.mi_row0) >> sy;
            let find = |row: usize, col: usize, units: usize| {
                let x = col >> sx;
                let at_b = y_b * self.mi_stride + x;
                let at_a = y_a * above_state.mi_stride + x;
                let (mut after, mut before) = ([0; UNITS], [0; UNITS]);
                after[..units].copy_from_slice(&self.lf_sizes[plane][at_b..][..units]);
                before[..units].copy_from_slice(&above_state.lf_sizes[plane][at_a..][..units]);
                let mut found = edges_between::<4>(&after, &before, (row >> sy) as u8, max_s, 0);
                found[units..].fill(0);
                if (uniform.is_none() || !is_intra) && found != [0; UNITS] {
                    self.edge_levels(
                        &mut found,
                        (row, col),
                        plane,
                        1,
                        uniform.is_none(),
                        above_state,
                    );
                }
                found
            };
            for_each_group(
                1,
                row..row + 1,
                cols.clone(),
                (sx, sy),
                find,
                |_row, col, groups, edges| {
                    let x = (col * 4) >> sx;
                    let bit_depth = self.bit_depth;
                    deblock_seam_groups(
                        a_band, b_band, x, plane, groups, edges, g_limits, bit_depth,
                    );
                    if let Some((av, bv, v_limits)) = &mut chroma_v {
                        deblock_seam_groups(av, bv, x, 2, groups, edges, *v_limits, bit_depth);
                    }
                },
            );
        }
    }

    /// Runs CDEF on a single 64-row band using pre-saved 2-row above and below neighbor buffers.
    pub(super) fn cdef_band_with_edges(
        &self,
        bands: &mut [Band<'_, S>],
        above_edges: &[&[S]],
        below_edges: &[&[S]],
    ) {
        let stride = self.mi_stride / 16;
        let first = bands[0].first / 4;
        let end = (first + (bands[0].rows() / 4)).min(self.mi_rows);
        if first >= end {
            return;
        }
        let mut patch = Box::new([S::ZERO; CDEF_PATCH_LEN]);
        let mut left = [[[S::ZERO; 2]; 64]; 3];
        let mut left_saved = [false; 3];
        let cdef = self.fh.cdef;
        for c0 in (0..self.mi_cols).step_by(16) {
            let mut blocks = [(0, 0); 64];
            let mut n = 0;
            let idx = self.cdef_idx[(first / 16 - self.mi_row0 / 16) * stride + (c0 >> 4)];
            if idx != -1 {
                for r in (first..end).step_by(2) {
                    for c in (c0..(c0 + 16).min(self.mi_cols)).step_by(2) {
                        let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
                            .iter()
                            .all(|&(r, c)| self.skips[self.mi(r, c)]);
                        if !skip {
                            blocks[n] = (r, c);
                            n += 1;
                        }
                    }
                }
            }
            if n == 0 {
                left_saved = [false; 3];
                continue;
            }
            let idx = idx as usize;
            let y_active = cdef.y_pri_strength[idx] != 0 || cdef.y_sec_strength[idx] != 0;
            let uv_active = cdef.uv_pri_strength[idx] != 0 || cdef.uv_sec_strength[idx] != 0;
            if !y_active && !uv_active {
                left_saved = [false; 3];
                continue;
            }
            let blocks = &blocks[..n];
            let mut dirs = [(0, 0); 64];
            if y_active {
                self.cdef_patch_rows(
                    &mut patch,
                    above_edges[0],
                    below_edges[0],
                    &bands[0],
                    0,
                    c0,
                    &mut left[0],
                    left_saved[0],
                );
                self.cdef_blocks(&patch, &mut bands[0], 0, c0, idx, blocks, &mut dirs);
                left_saved[0] = true;
            } else {
                if cdef.uv_pri_strength[idx] != 0 {
                    self.cdef_patch_rows(
                        &mut patch,
                        above_edges[0],
                        below_edges[0],
                        &bands[0],
                        0,
                        c0,
                        &mut left[0],
                        left_saved[0],
                    );
                    cdef_directions_patch(&patch, first, c0, blocks, &mut dirs, self.bit_depth - 8);
                }
                left_saved[0] = false;
            }
            if uv_active {
                for (plane, band) in bands.iter_mut().enumerate().skip(1) {
                    self.cdef_patch_rows(
                        &mut patch,
                        above_edges[plane],
                        below_edges[plane],
                        band,
                        plane,
                        c0,
                        &mut left[plane],
                        left_saved[plane],
                    );
                    self.cdef_blocks(&patch, band, plane, c0, idx, blocks, &mut dirs);
                    left_saved[plane] = true;
                }
            } else {
                left_saved[1] = false;
                left_saved[2] = false;
            }
        }
    }

    /// The band variant of [`cdef_patch`](Self::cdef_patch), reading 2-row `above` and `below` slices directly.
    #[allow(clippy::too_many_arguments)]
    fn cdef_patch_rows(
        &self,
        patch: &mut [S; CDEF_PATCH_LEN],
        above: &[S],
        below: &[S],
        band: &Band<'_, S>,
        plane: usize,
        c0: usize,
        left: &mut [[S; 2]; 64],
        left_saved: bool,
    ) {
        let (sx, sy) = self.sub(plane);
        let stride = band.stride;
        let max_x = (self.mi_cols * 4) >> sx;
        let x_sb = (c0 * 4) >> sx;
        let w = (64 >> sx).min(max_x - x_sb);
        let h = (64 >> sy).min(band.rows());
        let (x_lo, x_hi) = (x_sb.saturating_sub(2), (x_sb + w + 2).min(max_x));
        let dst_off = x_lo + 2 - x_sb;
        let len = x_hi - x_lo;
        macro_rules! copy_patch_fixed {
            ($n:expr, $w_const:expr) => {{
                let mut rows = patch.chunks_exact_mut(CDEF_PATCH);
                for (to, row) in (&mut rows).take(2).zip(above.chunks(stride).take(2)) {
                    let src: &[S; $n] = row[x_lo..].first_chunk().expect("patch above row");
                    *to.first_chunk_mut::<$n>().expect("patch row") = *src;
                }
                for ((to, row), l) in (&mut rows)
                    .take(h)
                    .zip(band.data.chunks(stride).take(h))
                    .zip(left.iter_mut())
                {
                    let src: &[S; $n] = row[x_lo..].first_chunk().expect("patch own row");
                    *to.first_chunk_mut::<$n>().expect("patch row") = *src;
                    if left_saved {
                        to[0] = l[0];
                        to[1] = l[1];
                    }
                    l[0] = to[$w_const];
                    l[1] = to[$w_const + 1];
                }
                for (to, row) in rows.take(2).zip(below.chunks(stride).take(2)) {
                    let src: &[S; $n] = row[x_lo..].first_chunk().expect("patch below row");
                    *to.first_chunk_mut::<$n>().expect("patch row") = *src;
                }
            }};
        }
        if dst_off == 0 && len == 68 && w == 64 {
            copy_patch_fixed!(68, 64);
        } else if dst_off == 0 && len == 36 && w == 32 {
            copy_patch_fixed!(36, 32);
        } else {
            let mut rows = patch.chunks_exact_mut(CDEF_PATCH);
            for (to, row) in (&mut rows).take(2).zip(above.chunks(stride).take(2)) {
                to[dst_off..][..len].copy_from_slice(&row[x_lo..x_hi]);
            }
            for ((to, row), l) in (&mut rows)
                .take(h)
                .zip(band.data.chunks(stride).take(h))
                .zip(left.iter_mut())
            {
                to[dst_off..][..len].copy_from_slice(&row[x_lo..x_hi]);
                if left_saved {
                    to[..2].copy_from_slice(l);
                }
                l.copy_from_slice(&to[w..w + 2]);
            }
            for (to, row) in rows.take(2).zip(below.chunks(stride).take(2)) {
                to[dst_off..][..len].copy_from_slice(&row[x_lo..x_hi]);
            }
        }
    }

    /// Vertical edges (pass 0) only change their own rows. Two horizontal edges of a column never
    /// reach the same sample, because a filter is no longer than the transforms on both sides, and
    /// transforms do not cross a 64-row band: only the edges on the first row of a band reach into
    /// the band above, and they are filtered once the bands are.
    fn deblock(&mut self, threads: usize) {
        let starts = self.band_starts();
        let mut planes = std::mem::take(&mut self.planes);
        // Without per-block deltas (intra frames only use the one of INTRA_FRAME), every block has
        // the level of the first.
        let fh = self.fh;
        let uniform = !fh.delta_lf_present
            && !fh.segmentation.enabled
            && (!fh.loop_filter.delta_enabled || fh.is_intra());
        let levels = uniform.then(|| {
            [(0, 0), (0, 1), (1, 0), (2, 0)]
                .map(|(plane, pass)| self.filter_level(0, 0, plane, pass))
        });
        let limits = Limits::table(fh.loop_filter.sharpness, self.bit_depth);
        let run_edges =
            |plane: usize, pass: usize, bands: &mut [Band<'_, S>], rows: std::ops::Range<usize>| {
                if self.tile_areas.is_empty() {
                    self.deblock_area(plane, pass, rows, 0..self.mi_cols, bands, &levels, &limits);
                    return;
                }
                // Rows of the same 64 samples are in the same tiles.
                let step = if pass == 0 {
                    16
                } else {
                    1 << self.sub(plane).1
                };
                for row in rows.clone().step_by(step) {
                    for cols in self.columns_left(pass, row) {
                        let rows = row..(row + step).min(rows.end);
                        self.deblock_area(plane, pass, rows, cols, bands, &levels, &limits);
                    }
                }
            };
        run(self.bands(&mut planes, &starts), threads, |mut bands| {
            for group in filter_planes(self.num_planes, self.fh.loop_filter.level, levels) {
                let plane = group.start;
                let bands = &mut bands[group];
                let band = &bands[0];
                let sy = self.sub(plane).1;
                let first = (band.first << sy) / 4;
                let end = (((band.first + band.rows()) << sy) / 4).min(self.mi_rows);
                run_edges(plane, 0, bands, first..end);
                let skip = if first > 0 { 1 << sy } else { 0 };
                run_edges(plane, 1, bands, first + skip..end);
            }
        });
        let around: Vec<usize> = starts.iter().map(|y| y.saturating_sub(32)).collect();
        run(self.bands(&mut planes, &around), 1, |mut bands| {
            for group in filter_planes(self.num_planes, self.fh.loop_filter.level, levels) {
                let plane = group.start;
                let bands = &mut bands[group];
                let band = &bands[0];
                let row = ((band.first << self.sub(plane).1) + 32) / 4;
                if band.first > 0 && row < self.mi_rows {
                    run_edges(plane, 1, bands, row..row + 1);
                }
            }
        });
        self.planes = planes;
    }

    /// Deblocks the edges of a tile whose filters stay in it, 64 columns from its sides: what the
    /// neighbours change there is not known yet. `columns_left()` gives the others.
    pub(super) fn deblock_inside(&mut self) {
        let lf = &self.fh.loop_filter;
        let (rows, cols) = (self.mi_row0..self.mi_row_end, self.mi_col0..self.mi_col_end);
        if (lf.level[0] == 0 && lf.level[1] == 0) || cols.len() < 2 * TILE_MARGIN {
            return;
        }
        let fh = self.fh;
        let uniform = !fh.delta_lf_present
            && !fh.segmentation.enabled
            && (!fh.loop_filter.delta_enabled || fh.is_intra());
        let levels = uniform.then(|| {
            [(0, 0), (0, 1), (1, 0), (2, 0)]
                .map(|(plane, pass)| self.filter_level(self.mi_row0, self.mi_col0, plane, pass))
        });
        let limits = Limits::table(fh.loop_filter.sharpness, self.bit_depth);
        let first_col = cols.start + TILE_MARGIN;
        let mut planes = std::mem::take(&mut self.planes);
        let mut bands: Vec<_> = planes
            .iter_mut()
            .map(|p| Band {
                data: &mut p.data,
                first: p.y0,
                stride: p.stride,
            })
            .collect();
        for group in filter_planes(self.num_planes, self.fh.loop_filter.level, levels) {
            let plane = group.start;
            let bands = &mut bands[group];
            let sy = self.sub(plane).1;
            for start in rows.clone().step_by(16) {
                for pass in 0..2 {
                    let end = if pass == 0 {
                        cols.end
                    } else {
                        last_inside(&cols)
                    };
                    // The edges on the first row of the tile are not inside.
                    let skip = if pass == 1 && start == rows.start {
                        1 << sy
                    } else {
                        0
                    };
                    let rows = start + skip..(start + 16).min(rows.end);
                    let cols = first_col..end;
                    self.deblock_area(plane, pass, rows, cols, bands, &levels, &limits);
                }
            }
        }
        self.planes = planes;
        self.deblocked_inside = true;
    }

    /// The columns of `row` whose edges `deblock_inside()` did not filter.
    fn columns_left(&self, pass: usize, row: usize) -> Vec<std::ops::Range<usize>> {
        let mut left = Vec::new();
        for (rows, cols, inside) in &self.tile_areas {
            if !rows.contains(&row) {
                continue;
            }
            if !inside || (pass == 1 && row == rows.start) {
                left.push(cols.clone());
                continue;
            }
            left.push(cols.start..cols.start + TILE_MARGIN);
            if pass == 1 {
                left.push(last_inside(cols)..cols.end);
            }
        }
        left
    }

    /// Deblocks the edges of a pass that start in `rows` and `cols`.
    #[allow(clippy::too_many_arguments)] // The area, then what the bands share.
    fn deblock_area(
        &self,
        plane: usize,
        pass: usize,
        rows: std::ops::Range<usize>,
        cols: std::ops::Range<usize>,
        bands: &mut [Band<'_, S>],
        levels: &Option<[i32; 4]>,
        limits: &[Limits<S>; 64],
    ) {
        let (sx, sy) = self.sub(plane);
        let edges = TransformEdges {
            sizes: &self.lf_sizes[plane],
            stride: self.mi_stride,
            first: (self.mi_row0, self.mi_col0),
            sub: (sx, sy),
            pass,
            plane,
        };
        let rows = rows.start..rows.end.min(self.fh.frame_height.div_ceil(4) as usize);
        let cols = cols.start..cols.end.min(self.fh.frame_width.div_ceil(4) as usize);
        let uniform = levels.map(|levels| levels[if plane == 0 { pass } else { plane + 1 }]);
        if uniform == Some(0) {
            return;
        }
        let (band, other) = bands.split_first_mut().expect("at least one plane");
        let mut chroma_v = other
            .first_mut()
            .zip(levels.as_ref())
            .map(|(v, levels)| (v, GroupLimits::Uniform(&limits[levels[3] as usize])));
        let limits = match uniform {
            Some(lvl) => GroupLimits::Uniform(&limits[lvl as usize]),
            None => GroupLimits::PerEdge(limits),
        };
        let is_intra = self.fh.is_intra();
        let find = |row, col, units| {
            let mut found = edges.find(row, col, units, 0);
            // Uniform limits are passed separately, so only per-edge levels need packing.
            if (uniform.is_none() || !is_intra) && found != [0; UNITS] {
                self.edge_levels(&mut found, (row, col), plane, pass, uniform.is_none(), self);
            }
            found
        };
        for_each_group(
            pass,
            rows,
            cols,
            (sx, sy),
            find,
            |row, col, groups, edges| {
                let x = ((col - self.mi_col0) * 4) >> sx;
                let y = (row * 4) >> sy;
                let bit_depth = self.bit_depth;
                // The two six-tap filters fit side by side in one square.
                // Partial groups at the bottom use the single-plane path.
                if pass == 0 && groups.0 == 2 && size_of::<S>() == 1 {
                    if let (GroupLimits::Uniform(ul), Some((v, GroupLimits::Uniform(vl)))) =
                        (limits, &mut chroma_v)
                    {
                        if vertical_chroma(band, v, (x, y), groups.1, edges, [ul, vl]) {
                            return;
                        }
                    }
                }
                deblock_groups(band, x, y, pass, plane, groups, edges, limits, bit_depth);
                if let Some((v, limits)) = &mut chroma_v {
                    deblock_groups(v, x, y, pass, 2, groups, edges, *limits, bit_depth);
                }
            },
        );
    }

    /// Removes the `edges` from `(row, col)` that are inside a skipped inter block, where only the
    /// edges of prediction blocks are filtered, and adds the levels of the others if they are
    /// `per_edge`: the level of the block after the edge, or else of the block before. Goes from
    /// block to block, as the units of a block only differ in being on its side or not. `before` has
    /// the blocks before the edges.
    fn edge_levels(
        &self,
        edges: &mut Edges,
        (row, col): (usize, usize),
        plane: usize,
        pass: usize,
        per_edge: bool,
        before: &Self,
    ) {
        let (sx, sy) = self.sub(plane);
        let row_mi = row | sy;
        let [one, two, three] = groups_by_size(edges).map(|(_, bits)| bits);
        let mut left = one | two | three;
        while left != 0 {
            let first = left.trailing_zeros() as usize;
            let col = col + (first << sx);
            let col_mi = col | sx;
            let mi = self.mi(row_mi, col_mi);
            let size = self.mi_sizes[mi];
            let w4 = usize::from(NUM_4X4_BLOCKS_WIDE[usize::from(size)]);
            let units = ((col_mi & !(w4 - 1)) + w4 - col).div_ceil(1 << sx);
            // The edges of this block: at most 32 units.
            let mut block = left & (((1 << units) - 1) << first);
            left &= !block;
            let mut side = !inside_block(size, row, col, (sx, sy), pass);
            // Intra frames may have no `units`.
            let skipped =
                !self.fh.is_intra() && self.skips[mi] && self.units[mi].refs[0] > INTRA_FRAME;
            let lvl = if per_edge && (side || !skipped) {
                self.filter_level(row_mi, col_mi, plane, pass)
            } else {
                0
            };
            while block != 0 {
                let i = block.trailing_zeros() as usize;
                block &= block - 1;
                let lvl = match lvl {
                    0 if !side || !per_edge => 0,
                    0 if pass == 0 => before.filter_level(row_mi, col_mi - (1 << sx), plane, 0),
                    0 => {
                        let col = col_mi + ((i - first) << sx);
                        before.filter_level(row_mi - (1 << sy), col, plane, 1)
                    }
                    lvl => lvl,
                };
                if (skipped && !side) || (per_edge && lvl == 0) {
                    edges[i] = 0;
                } else {
                    edges[i] |= (lvl as u8) << 2;
                }
                // Only the first vertical edge can be on the side.
                side &= pass == 1;
            }
        }
    }

    /// The adaptive filter strength selection process (§7.14.4, §7.14.5): `lvl`.
    fn filter_level(&self, row: usize, col: usize, plane: usize, pass: usize) -> i32 {
        let lf = &self.fh.loop_filter;
        let mi = self.mi(row, col);
        let i = if plane == 0 { pass } else { plane + 1 };
        let delta = if self.fh.delta_lf_present {
            self.delta_lfs[mi][if self.fh.delta_lf_multi { i } else { 0 }]
        } else {
            0
        };
        let mut lvl = (i32::from(delta) + i32::from(lf.level[i])).clamp(0, MAX_LOOP_FILTER);
        let seg = &self.fh.segmentation;
        if seg.enabled {
            let segment = usize::from(self.segment_ids[mi]);
            if seg.feature_enabled[segment][SEG_LVL_ALT_LF_Y_V + i] {
                let data = i32::from(seg.feature_data[segment][SEG_LVL_ALT_LF_Y_V + i]);
                lvl = (lvl + data).clamp(0, MAX_LOOP_FILTER);
            }
        }
        if lf.delta_enabled {
            let n_shift = lvl >> 5;
            let r = if self.fh.is_intra() && !self.fh.allow_intrabc {
                INTRA_FRAME as usize
            } else {
                self.units[mi].refs[0].max(INTRA_FRAME) as usize
            };
            lvl += i32::from(lf.ref_deltas[r]) << n_shift;
            if r > 0 {
                // modeType: 1 for the inter modes other than GLOBALMV and GLOBAL_GLOBALMV.
                let mode = self.y_modes[mi];
                let mode_type =
                    usize::from(mode >= NEARESTMV && mode != GLOBALMV && mode != GLOBAL_GLOBALMV);
                lvl += i32::from(lf.mode_deltas[mode_type]) << n_shift;
            }
            lvl = lvl.clamp(0, MAX_LOOP_FILTER);
        }
        lvl
    }

    // §7.15: CDEF, in place.

    /// CDEF reads deblocked samples up to 2 rows around its own 8×8 blocks. The ones next to the
    /// bands are saved first, so bands are independent; inside a band, a window of one row of
    /// blocks keeps the samples that the filter overwrites.
    fn cdef(&mut self, threads: usize) {
        let starts = self.band_starts();
        let mut planes = std::mem::take(&mut self.planes);
        let stride = self.mi_stride / 16;
        // For every band, the 2 rows before it and its first 2 rows (zeros where there are none).
        let edges: Vec<Vec<S>> = planes
            .iter()
            .enumerate()
            .map(|(plane, p)| {
                let mut edges = vec![S::ZERO; (starts.len() + 1) * 4 * p.stride];
                for (edge, &start) in edges.chunks_exact_mut(4 * p.stride).zip(&starts).skip(1) {
                    let from = ((start >> self.sub(plane).1) - 2) * p.stride;
                    let rows = &p.data[from..p.data.len().min(from + edge.len())];
                    edge[..rows.len()].copy_from_slice(rows);
                }
                edges
            })
            .collect();
        run(self.bands(&mut planes, &starts), threads, |mut bands| {
            let first = bands[0].first / 4;
            let end = (first + (bands[0].rows() / 4)).min(self.mi_rows);
            let mut patch = Box::new([S::ZERO; CDEF_PATCH_LEN]);
            // The 2 columns on the left of a 64×64 block, before CDEF, per plane and row: the
            // block before has changed them in the band.
            let mut left = [[[S::ZERO; 2]; 64]; 3];
            let mut left_saved = [false; 3];
            for c0 in (0..self.mi_cols).step_by(16) {
                let mut blocks = [(0, 0); 64];
                let mut n = 0;
                let idx = self.cdef_idx[(first >> 4) * stride + (c0 >> 4)];
                if idx != -1 {
                    for r in (first..end).step_by(2) {
                        for c in (c0..(c0 + 16).min(self.mi_cols)).step_by(2) {
                            let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
                                .iter()
                                .all(|&(r, c)| self.skips[self.mi(r, c)]);
                            if !skip {
                                blocks[n] = (r, c);
                                n += 1;
                            }
                        }
                    }
                }
                let cdef = self.fh.cdef;
                if n == 0 {
                    // Nothing changes: the band keeps the samples left of the next block.
                    left_saved = [false; 3];
                    continue;
                }
                let idx = idx as usize;
                let y_active = cdef.y_pri_strength[idx] != 0 || cdef.y_sec_strength[idx] != 0;
                let uv_active = cdef.uv_pri_strength[idx] != 0 || cdef.uv_sec_strength[idx] != 0;
                if !y_active && !uv_active {
                    left_saved = [false; 3];
                    continue;
                }
                let blocks = &blocks[..n];
                let mut dirs = [(0, 0); 64];
                if y_active {
                    self.cdef_patch(
                        &mut patch,
                        &edges[0],
                        &bands[0],
                        0,
                        c0,
                        &mut left[0],
                        left_saved[0],
                    );
                    self.cdef_blocks(&patch, &mut bands[0], 0, c0, idx, blocks, &mut dirs);
                    left_saved[0] = true;
                } else {
                    if cdef.uv_pri_strength[idx] != 0 {
                        // Luma is not modified, but chroma primary taps still need luma directions.
                        self.cdef_patch(
                            &mut patch,
                            &edges[0],
                            &bands[0],
                            0,
                            c0,
                            &mut left[0],
                            left_saved[0],
                        );
                        cdef_directions_patch(
                            &patch,
                            first,
                            c0,
                            blocks,
                            &mut dirs,
                            self.bit_depth - 8,
                        );
                    }
                    left_saved[0] = false;
                }
                if uv_active {
                    for (plane, band) in bands.iter_mut().enumerate().skip(1) {
                        self.cdef_patch(
                            &mut patch,
                            &edges[plane],
                            band,
                            plane,
                            c0,
                            &mut left[plane],
                            left_saved[plane],
                        );
                        self.cdef_blocks(&patch, band, plane, c0, idx, blocks, &mut dirs);
                        left_saved[plane] = true;
                    }
                } else {
                    left_saved[1] = false;
                    left_saved[2] = false;
                }
            }
        });
        self.planes = planes;
    }

    /// Copies into `patch` the 64×64 block of `band` that starts at column `c0` (in 4×4 units of
    /// luma) with the 2 samples around it, as they were before CDEF: the rows above and below the
    /// band come from `edges`, and the 2 columns on the left from `left` where `left_saved`.
    /// `left` then gets the block's own 2 last columns.
    #[allow(clippy::too_many_arguments)] // A block of a band, its edges and its left columns.
    fn cdef_patch(
        &self,
        patch: &mut [S; CDEF_PATCH_LEN],
        edges: &[S],
        band: &Band<'_, S>,
        plane: usize,
        c0: usize,
        left: &mut [[S; 2]; 64],
        left_saved: bool,
    ) {
        let (sx, sy) = self.sub(plane);
        let stride = band.stride;
        let max_x = (self.mi_cols * 4) >> sx;
        let x_sb = (c0 * 4) >> sx;
        let w = (64 >> sx).min(max_x - x_sb);
        let h = (64 >> sy).min(band.rows());
        let (x_lo, x_hi) = (x_sb.saturating_sub(2), (x_sb + w + 2).min(max_x));
        let k = (band.first << sy) / 64 * 4;
        let dst_off = x_lo + 2 - x_sb;
        let len = x_hi - x_lo;
        // Fast path for interior 64×64 luma (68 samples) and 32×32 chroma (36 samples):
        // fixed-size copies compile to inline NEON loads/stores instead of memcpy calls, and
        // `left` restore/save is fused into the single pass over `own`.
        macro_rules! copy_patch_fixed {
            ($n:expr, $w_const:expr) => {{
                let mut rows = patch.chunks_exact_mut(CDEF_PATCH);
                for (to, row) in (&mut rows)
                    .take(2)
                    .zip(edges[k * stride..].chunks(stride).take(2))
                {
                    let src: &[S; $n] = row[x_lo..].first_chunk().expect("patch above row");
                    *to.first_chunk_mut::<$n>().expect("patch row") = *src;
                }
                for ((to, row), l) in (&mut rows)
                    .take(h)
                    .zip(band.data.chunks(stride).take(h))
                    .zip(left.iter_mut())
                {
                    let src: &[S; $n] = row[x_lo..].first_chunk().expect("patch own row");
                    *to.first_chunk_mut::<$n>().expect("patch row") = *src;
                    if left_saved {
                        to[0] = l[0];
                        to[1] = l[1];
                    }
                    l[0] = to[$w_const];
                    l[1] = to[$w_const + 1];
                }
                for (to, row) in rows
                    .take(2)
                    .zip(edges[(k + 6) * stride..].chunks(stride).take(2))
                {
                    let src: &[S; $n] = row[x_lo..].first_chunk().expect("patch below row");
                    *to.first_chunk_mut::<$n>().expect("patch row") = *src;
                }
            }};
        }
        if dst_off == 0 && len == 68 && w == 64 {
            copy_patch_fixed!(68, 64);
        } else if dst_off == 0 && len == 36 && w == 32 {
            copy_patch_fixed!(36, 32);
        } else {
            let mut rows = patch.chunks_exact_mut(CDEF_PATCH);
            for (to, row) in (&mut rows)
                .take(2)
                .zip(edges[k * stride..].chunks(stride).take(2))
            {
                to[dst_off..][..len].copy_from_slice(&row[x_lo..x_hi]);
            }
            for ((to, row), l) in (&mut rows)
                .take(h)
                .zip(band.data.chunks(stride).take(h))
                .zip(left.iter_mut())
            {
                to[dst_off..][..len].copy_from_slice(&row[x_lo..x_hi]);
                if left_saved {
                    to[..2].copy_from_slice(l);
                }
                l.copy_from_slice(&to[w..w + 2]);
            }
            for (to, row) in rows
                .take(2)
                .zip(edges[(k + 6) * stride..].chunks(stride).take(2))
            {
                to[dst_off..][..len].copy_from_slice(&row[x_lo..x_hi]);
            }
        }
    }

    /// The CDEF block process (§7.15.1) on `blocks` of one plane of a 64×64 block, from its
    /// `patch` into `band`. The luma plane finds the directions, kept in `dirs` for the others.
    #[allow(clippy::too_many_arguments)] // The blocks of a plane, from a patch to a band.
    fn cdef_blocks(
        &self,
        patch: &[S; CDEF_PATCH_LEN],
        band: &mut Band<'_, S>,
        plane: usize,
        c0: usize,
        idx: usize,
        blocks: &[(usize, usize)],
        dirs: &mut [(usize, i32); 64],
    ) {
        let cdef = self.fh.cdef;
        let coeff_shift = self.bit_depth - 8;
        let damping = u32::from(cdef.damping) + coeff_shift;
        let (sx, sy) = self.sub(plane);
        let first = (band.first << sy) / 4;
        let (w, h) = (8 >> sx, 8 >> sy);
        let (max_y, max_x) = ((self.mi_rows * 4) >> sy, (self.mi_cols * 4) >> sx);
        let x_sb = (c0 * 4) >> sx;
        let stride = band.stride;
        let sb_interior = x_sb >= 2
            && x_sb + (64 >> sx) + 2 <= max_x
            && band.first >= 2
            && band.first + (64 >> sy) + 2 <= max_y;
        let make_taps = |strength: i32, d: u32, weights: [i16; 2]| CdefTaps {
            strength: strength as u16,
            adj: if strength == 0 {
                0
            } else {
                d.saturating_sub(strength.ilog2())
            },
            weights,
        };
        if plane == 0 {
            let need_dir = cdef.y_pri_strength[idx] != 0 || cdef.uv_pri_strength[idx] != 0;
            if need_dir {
                cdef_directions_patch(patch, first, c0, blocks, dirs, coeff_shift);
            }
            let base_pri = i32::from(cdef.y_pri_strength[idx]) << coeff_shift;
            let sec_str = i32::from(cdef.y_sec_strength[idx]) << coeff_shift;
            let sec_taps = make_taps(sec_str, damping, CDEF_SEC_TAPS);
            for (&(r, c), &dir_val) in blocks.iter().zip(dirs.iter()) {
                let (y_dir, var) = if need_dir { dir_val } else { (0, 0) };
                let dir = if base_pri == 0 { 0 } else { y_dir };
                let var_str = if var >> 6 != 0 {
                    (var >> 6).ilog2().min(12) as i32
                } else {
                    0
                };
                let pri = if var != 0 {
                    (base_pri * (4 + var_str) + 8) >> 4
                } else {
                    0
                };
                if pri == 0 && sec_str == 0 {
                    continue;
                }
                let taps = ((pri >> coeff_shift) & 1) as usize;
                let pri_taps = make_taps(pri, damping, CDEF_PRI_TAPS[taps]);
                let (x0, y0) = (c * 4, r * 4);
                let start = (y0 + 2 - band.first) * CDEF_PATCH + x0 + 2 - x_sb;
                if sb_interior || (x0 >= 2 && y0 >= 2 && x0 + 10 <= max_x && y0 + 10 <= max_y) {
                    let out = &mut band.data[(y0 - band.first) * stride..][..8 * stride];
                    match (pri_taps.strength != 0, sec_taps.strength != 0) {
                        (true, true) => cdef_patch_rows::<8, true, true, S>(
                            patch,
                            start,
                            dir,
                            [&pri_taps, &sec_taps],
                            out,
                            x0,
                            stride,
                            8,
                        ),
                        (true, false) => cdef_patch_rows::<8, true, false, S>(
                            patch,
                            start,
                            dir,
                            [&pri_taps, &sec_taps],
                            out,
                            x0,
                            stride,
                            8,
                        ),
                        _ => cdef_patch_rows::<8, false, true, S>(
                            patch,
                            start,
                            dir,
                            [&pri_taps, &sec_taps],
                            out,
                            x0,
                            stride,
                            8,
                        ),
                    }
                } else {
                    self.cdef_filter_edge(
                        patch,
                        band,
                        plane,
                        c0,
                        r,
                        c,
                        [&pri_taps, &sec_taps],
                        dir,
                    );
                }
            }
        } else {
            let pri_str = i32::from(cdef.uv_pri_strength[idx]) << coeff_shift;
            let sec_str = i32::from(cdef.uv_sec_strength[idx]) << coeff_shift;
            if pri_str == 0 && sec_str == 0 {
                return;
            }
            let d = damping - 1;
            let taps = ((pri_str >> coeff_shift) & 1) as usize;
            let pri_taps = make_taps(pri_str, d, CDEF_PRI_TAPS[taps]);
            let sec_taps = make_taps(sec_str, d, CDEF_SEC_TAPS);
            let uv_dir_map = CDEF_UV_DIR[self.sub_x][self.sub_y];
            let rows_fn = match (w, pri_taps.strength != 0, sec_taps.strength != 0) {
                (8, true, true) => cdef_patch_rows::<8, true, true, S>,
                (8, true, _) => cdef_patch_rows::<8, true, false, S>,
                (8, ..) => cdef_patch_rows::<8, false, true, S>,
                (_, true, true) => cdef_patch_rows::<4, true, true, S>,
                (_, true, _) => cdef_patch_rows::<4, true, false, S>,
                _ => cdef_patch_rows::<4, false, true, S>,
            };
            for (&(r, c), dir) in blocks.iter().zip(dirs.iter()) {
                let dir = if pri_str == 0 { 0 } else { uv_dir_map[dir.0] };
                let (x0, y0) = ((c * 4) >> sx, (r * 4) >> sy);
                let start = (y0 + 2 - band.first) * CDEF_PATCH + x0 + 2 - x_sb;
                if sb_interior || (x0 >= 2 && y0 >= 2 && x0 + w + 2 <= max_x && y0 + h + 2 <= max_y)
                {
                    let out = &mut band.data[(y0 - band.first) * stride..][..h * stride];
                    rows_fn(
                        patch,
                        start,
                        dir,
                        [&pri_taps, &sec_taps],
                        out,
                        x0,
                        stride,
                        h,
                    );
                } else {
                    self.cdef_filter_edge(
                        patch,
                        band,
                        plane,
                        c0,
                        r,
                        c,
                        [&pri_taps, &sec_taps],
                        dir,
                    );
                }
            }
        }
    }

    /// The CDEF filter process (§7.15.3) on blocks whose 2-sample halo reaches outside the frame.
    #[allow(clippy::too_many_arguments)] // A block of a patch, its taps and its band.
    #[cold]
    fn cdef_filter_edge(
        &self,
        patch: &[S; CDEF_PATCH_LEN],
        band: &mut Band<'_, S>,
        plane: usize,
        c0: usize,
        r: usize,
        c: usize,
        [pri, sec]: [&CdefTaps; 2],
        dir: usize,
    ) {
        let (sx, sy) = self.sub(plane);
        let (x0, y0) = ((c * 4) >> sx, (r * 4) >> sy);
        let (w, h) = (8 >> sx, 8 >> sy);
        let stride = band.stride;
        let x_sb = (c0 * 4) >> sx;
        let at = |x: usize, y: usize| (y + 2 - band.first) * CDEF_PATCH + x + 2 - x_sb;
        let (max_y, max_x) = ((self.mi_rows * 4) >> sy, (self.mi_cols * 4) >> sx);
        let out = &mut band.data[(y0 - band.first) * stride + x0..];
        let mut buf = [UNAVAILABLE as u16; CDEF_BUF * CDEF_BUF];
        let (x_lo, x_hi) = (x0.max(2) - 2, (x0 + w + 2).min(max_x));
        for y in y0.max(2) - 2..(y0 + h + 2).min(max_y) {
            let to = (y + 2 - y0) * CDEF_BUF + x_lo + 2 - x0;
            let row = &patch[at(x_lo, y)..][..x_hi - x_lo];
            for (d, &s) in buf[to..][..x_hi - x_lo].iter_mut().zip(row) {
                *d = s.to_u16();
            }
        }
        dispatch_cdef_rows(
            w,
            &buf,
            2 * CDEF_BUF + 2,
            CDEF_BUF,
            dir,
            [pri, sec],
            out,
            stride,
            h,
        );
    }

    // §7.17: loop restoration, in place.

    /// The last row of a plane after upscaling, and the rows where its stripes start.
    fn stripes(&self, plane: usize) -> (usize, Vec<usize>) {
        let (_, sy) = self.sub(plane);
        let end_y = round2(self.fh.frame_height as i32, sy as u32) as usize - 1;
        let starts = (0..).map(|n: usize| (n * 64).saturating_sub(8) >> sy);
        (end_y, starts.take_while(|&y| y <= end_y).collect())
    }

    /// For every stripe of every restored plane, the 2 rows before it and its first 2 rows; the
    /// rows outside the plane repeat the nearest.
    fn stripe_edges(&self, planes: &[Plane<S>]) -> Vec<Vec<S>> {
        let edges = |(plane, p): (usize, &Plane<S>)| {
            let mut edges = Vec::new();
            if self.fh.restoration.types[plane] != RestorationType::None {
                let (end_y, starts) = self.stripes(plane);
                for start in starts {
                    for y in [
                        start.saturating_sub(2),
                        start.saturating_sub(1),
                        start,
                        start + 1,
                    ] {
                        edges.extend_from_slice(&p.data[y.min(end_y) * p.stride..][..p.stride]);
                    }
                }
            }
            edges
        };
        planes.iter().enumerate().map(edges).collect()
    }

    /// The loop restoration process, run on regions that share a stripe and a restoration unit
    /// rather than on 4×4 blocks, which gives the same output.
    /// Stripes only read their own rows and the saved `edges`, so they are filtered on their own.
    fn restore(&mut self, edges: &[Vec<S>], threads: usize) {
        let mut planes = std::mem::take(&mut self.planes);
        struct RestorePlaneMeta {
            plane: usize,
            sy: usize,
            unit_size: usize,
            unit_rows: usize,
            unit_cols: usize,
            end_x: usize,
            end_y: usize,
        }
        let mut metas = Vec::with_capacity(planes.len());
        let mut jobs = Vec::new();
        for (plane, p) in planes.iter_mut().enumerate() {
            if self.fh.restoration.types[plane] == RestorationType::None {
                continue;
            }
            let (sx, sy) = self.sub(plane);
            let unit_size = usize::from(self.fh.restoration.unit_size[plane]);
            let (unit_rows, unit_cols) = self.lr_unit_counts(plane);
            let end_x = round2(self.fh.upscaled_width as i32, sx as u32) as usize - 1;
            let (end_y, cuts) = self.stripes(plane);
            let meta_idx = metas.len();
            metas.push(RestorePlaneMeta {
                plane,
                sy,
                unit_size,
                unit_rows,
                unit_cols,
                end_x,
                end_y,
            });
            for (stripe_num, band) in bands(&mut p.data, p.stride, &cuts).into_iter().enumerate() {
                jobs.push((meta_idx, stripe_num, band));
            }
        }
        run(jobs, threads, |(meta_idx, stripe_num, band)| {
            let m = &metas[meta_idx];
            let y = band.first;
            let h = (((stripe_num * 64 + 56) >> m.sy) - 1).min(m.end_y) + 1 - y;
            // unitRow of every 4×4 block of the stripe.
            let unit_row = (m.unit_rows - 1).min(((stripe_num * 64) >> m.sy) / m.unit_size);
            let units = &self.lr_units[m.plane][unit_row * m.unit_cols..][..m.unit_cols];
            if units.iter().all(|unit| !matches!(unit.kind, 1 | 2)) {
                return;
            }
            let row = |k: usize| &edges[m.plane][(stripe_num * 4 + k) * band.stride..];
            let mut src = Source {
                above: (y > 0).then(|| [row(0), row(1)]),
                below: (y + h <= m.end_y).then(|| [row(6), row(7)]),
                rows: band.data,
                left: [[S::ZERO; LR_PAD]; STRIPE],
                stride: band.stride,
                width: m.end_x + 1,
            };
            let mut scratch = LrScratch::default();
            for (unit_col, unit) in units.iter().enumerate() {
                let x = unit_col * m.unit_size;
                let last = if unit_col + 1 == m.unit_cols {
                    m.end_x
                } else {
                    x + m.unit_size - 1
                };
                let region = Region {
                    x,
                    w: last + 1 - x,
                    h,
                };
                let next_left = src.columns_before(last + 1, h);
                filter_unit(&mut src, unit, &region, self.bit_depth, &mut scratch);
                src.left = next_left;
            }
        });
        self.planes = planes;
    }
}

/// Units `deblock_inside()` leaves at the sides of a tile: the largest transform.
const TILE_MARGIN: usize = 16;

/// The column where `deblock_inside()` stops along horizontal edges: no transform crosses it.
fn last_inside(cols: &std::ops::Range<usize>) -> usize {
    (cols.end - TILE_MARGIN) & !(TILE_MARGIN - 1)
}

/// Rows `first..` of a plane, as far as the band goes.
pub(super) struct Band<'a, S: Sample = u16> {
    pub(super) data: &'a mut [S],
    pub(super) first: usize,
    pub(super) stride: usize,
}

impl<S: Sample> Band<'_, S> {
    pub(super) fn rows(&self) -> usize {
        self.data.len() / self.stride
    }
}

/// The bands of `data` that start at rows `cuts` (increasing, the first 0).
pub(super) fn bands<'a, S: Sample>(
    mut data: &'a mut [S],
    stride: usize,
    cuts: &[usize],
) -> Vec<Band<'a, S>> {
    let mut out = Vec::with_capacity(cuts.len());
    for (k, &first) in cuts.iter().enumerate() {
        let rows = cuts
            .get(k + 1)
            .map_or(data.len() / stride, |&next| next - first);
        let (band, rest) = std::mem::take(&mut data).split_at_mut(rows * stride);
        out.push(Band {
            data: band,
            first,
            stride,
        });
        data = rest;
    }
    out
}

fn make_plane_bands<'a, S: Sample>(
    planes: &'a mut [Plane<S>],
    sub_y: usize,
    cuts: &[usize],
) -> Vec<Vec<Band<'a, S>>> {
    let mut per_plane: Vec<_> = planes
        .iter_mut()
        .enumerate()
        .map(|(plane, p)| {
            let sy = if plane > 0 { sub_y } else { 0 };
            let plane_cuts: Vec<usize> = cuts.iter().map(|&y| y >> sy).collect();
            bands(&mut p.data, p.stride, &plane_cuts).into_iter()
        })
        .collect();
    cuts.iter()
        .map(|_| per_plane.iter_mut().filter_map(Iterator::next).collect())
        .collect()
}

/// Runs `f` on every job, on up to `threads` threads that each take the next one.
pub fn run<T: Send>(mut jobs: Vec<T>, threads: usize, f: impl Fn(T) + Sync) {
    let count = threads.min(jobs.len());
    if count <= 1 {
        for job in jobs {
            f(job);
        }
        return;
    }
    jobs.reverse();
    let queue = Mutex::new(jobs);
    let work = || loop {
        let Some(job) = queue.lock().unwrap_or_else(PoisonError::into_inner).pop() else {
            break;
        };
        f(job);
    };
    std::thread::scope(|scope| {
        for _ in 1..count {
            scope.spawn(work);
        }
        work();
    });
}

/// The size of each transform as the loop filter wants it: its width, then its height in the high
/// bits, both in units of 4 samples and minus 1.
pub(super) const EDGE_SIZES: [u8; TX_WIDTH.len()] = {
    let mut sizes = [0; TX_WIDTH.len()];
    let mut tx = 0;
    while tx < sizes.len() {
        sizes[tx] = (TX_WIDTH[tx] / 4 - 1) | (TX_HEIGHT[tx] / 4 - 1) << 4;
        tx += 1;
    }
    sizes
};

/// How many units of 4 samples along a row are searched for edges at once.
const UNITS: usize = 64;

/// The filter of the edge before each unit of a row: `level << 2 | size`, where the size is 1 for
/// 4 samples, 2 for 8 and 3 for 16, or 0 without an edge to filter.
type Edges = [u8; UNITS];

/// The chroma planes use the same transform sizes and skip flags. When
/// both levels are uniform, find their edges once and apply the two sets
/// of limits independently.
fn filter_planes(
    num_planes: usize,
    level: [u8; 4],
    levels: Option<[i32; 4]>,
) -> impl Iterator<Item = std::ops::Range<usize>> {
    let paired = num_planes == 3
        && level[2] != 0
        && level[3] != 0
        && levels.is_some_and(|l| l[2] != 0 && l[3] != 0);
    (0..num_planes).filter_map(move |p| match p {
        1 if paired => Some(1..3),
        2 if paired => None,
        _ if p == 0 || level[1 + p] != 0 => Some(p..p + 1),
        _ => None,
    })
}

/// Finds the edges of the transforms of a plane, for one pass (§7.14.2).
struct TransformEdges<'a> {
    /// [`EDGE_SIZES`] of the transform of each unit.
    sizes: &'a [u8],
    stride: usize,
    /// The row and the column of the first of `sizes`, in luma units.
    first: (usize, usize),
    sub: (usize, usize),
    pass: usize,
    plane: usize,
}

impl TransformEdges<'_> {
    /// The edges of the `units` first units from `row` and `col`, all of level `lvl`.
    fn find(&self, row: usize, col: usize, units: usize, lvl: u8) -> Edges {
        let (sx, sy) = self.sub;
        let (x, y) = (col >> sx, row >> sy);
        // Nothing is filtered on the sides of the picture.
        if self.pass == 1 && y == 0 {
            return [0; UNITS];
        }
        let at = ((row - self.first.0) >> sy) * self.stride + ((col - self.first.1) >> sx);
        let max = if self.plane == 0 { 2 } else { 1 };
        // Full runs away from the left border already have both slices. Avoid
        // copying and padding them before the fixed-width comparison.
        if units == UNITS && (self.pass == 1 || x != 0) {
            let after = self.sizes[at..].first_chunk().expect("full edge row");
            if self.pass == 0 {
                let before = self.sizes[at - 1..].first_chunk().expect("previous column");
                return edges_between::<0>(after, before, x as u8, max, lvl);
            }
            let before = self.sizes[at - self.stride..]
                .first_chunk()
                .expect("previous row");
            return edges_between::<4>(after, before, y as u8, max, lvl);
        }
        let (mut after, mut before) = ([0; UNITS], [0; UNITS]);
        after[..units].copy_from_slice(&self.sizes[at..][..units]);
        let mut edges = if self.pass == 0 {
            let skip = usize::from(x == 0);
            before[skip..units].copy_from_slice(&self.sizes[at + skip - 1..][..units - skip]);
            let mut edges = edges_between::<0>(&after, &before, x as u8, max, lvl);
            if x == 0 {
                edges[0] = 0;
            }
            edges
        } else {
            before[..units].copy_from_slice(&self.sizes[at - self.stride..][..units]);
            edges_between::<4>(&after, &before, y as u8, max, lvl)
        };
        edges[units..].fill(0);
        edges
    }
}

/// The edges between units of sizes `before` and `after`, at `pos` in units: the first of the row
/// for the vertical edges (`SHIFT` 0), the row for the horizontal ones (`SHIFT` 4). Like the
/// functions on lines, it is not inlined and has no exit, to be vectorized.
#[inline(never)]
fn edges_between<const SHIFT: u8>(
    after: &Edges,
    before: &Edges,
    pos: u8,
    max: u8,
    lvl: u8,
) -> Edges {
    let mut edges = [0; UNITS];
    for i in 0..UNITS {
        let (length, length_before) = (after[i] >> SHIFT & 15, before[i] >> SHIFT & 15);
        let pos = if SHIFT == 0 {
            pos.wrapping_add(i as u8)
        } else {
            pos
        };
        // Transforms start at multiples of their size.
        let starts = u8::from(pos & length == 0).wrapping_neg();
        edges[i] = ((length.min(length_before).min(max) + 1) | (lvl << 2)) & starts;
    }
    edges
}

/// Whether an edge is inside a block of size `mi_size`, and not on its side.
fn inside_block(
    mi_size: u8,
    row: usize,
    col: usize,
    (sx, sy): (usize, usize),
    pass: usize,
) -> bool {
    let size = usize::from(SUBSAMPLED_SIZE[usize::from(mi_size)][sx][sy]);
    let (pos, blocks) = if pass == 0 {
        (col >> sx, NUM_4X4_BLOCKS_WIDE[size])
    } else {
        (row >> sy, NUM_4X4_BLOCKS_HIGH[size])
    };
    pos & (usize::from(blocks) - 1) != 0
}

/// Finds the edges of `rows` and `cols` with `find`, from a row, a column and how many units
/// follow it, and gives `f` the groups of 4 units that are filtered together, by size: the first
/// row and column of their area, their size and the bits of the groups of that size, then the
/// edges of the area. Vertical edges (pass 0) are grouped down: 4 rows of edges, and bit `i` for
/// the column `col + (i << sx)`. Horizontal ones are grouped to the right: a row of edges, and bit
/// `g` for its units `4 * g..4 * g + 4`. The order of the groups does not matter, as no edge reads
/// a sample that another one of the same pass changes.
fn for_each_group(
    pass: usize,
    rows: std::ops::Range<usize>,
    cols: std::ops::Range<usize>,
    (sx, sy): (usize, usize),
    find: impl Fn(usize, usize, usize) -> Edges,
    mut f: impl FnMut(usize, usize, (u8, u64), &[Edges; 4]),
) {
    if pass == 1 {
        for row in rows.step_by(1 << sy) {
            for col in cols.clone().step_by(UNITS << sx) {
                let units = (cols.end - col).div_ceil(1 << sx).min(UNITS);
                let mut edges = [[0; UNITS]; 4];
                edges[0] = find(row, col, units);
                if edges[0] == [0; UNITS] {
                    continue;
                }
                let groups: &[[u8; 4]; UNITS / 4] =
                    edges[0].as_chunks().0.try_into().expect("16 groups");
                let largest = groups.map(|g| (g[0] & 3).max(g[1] & 3).max(g[2] & 3).max(g[3] & 3));
                for (size, bits) in groups_by_size(&largest) {
                    if bits != 0 {
                        f(row, col, (size, bits), &edges);
                    }
                }
            }
        }
        return;
    }
    let step = 4 << sy;
    for start in rows.clone().step_by(step) {
        let lines = (start..(start + step).min(rows.end)).step_by(1 << sy);
        for col in cols.clone().step_by(UNITS << sx) {
            let units = (cols.end - col).div_ceil(1 << sx).min(UNITS);
            let mut edges = [[0; UNITS]; 4];
            for (edges, row) in edges.iter_mut().zip(lines.clone()) {
                *edges = find(row, col, units);
            }
            let largest = largest_sizes(&edges);
            for (size, bits) in groups_by_size(&largest) {
                if bits != 0 {
                    f(start, col, (size, bits), &edges);
                }
            }
        }
    }
}

/// The largest filter size of each column of 4 rows of [`Edges`].
#[inline(never)]
fn largest_sizes(edges: &[Edges; 4]) -> Edges {
    let mut largest = [0; UNITS];
    for i in 0..UNITS {
        largest[i] = (edges[0][i] & 3)
            .max(edges[1][i] & 3)
            .max(edges[2][i] & 3)
            .max(edges[3][i] & 3);
    }
    largest
}

/// One mask per nonzero size (1, 2, 3). Pack the two bits of each size separately,
/// eight bytes at a time, then combine the two masks to select groups of each size.
fn groups_by_size<const N: usize>(sizes: &[u8; N]) -> [(u8, u64); 3] {
    const { assert!(N <= 64 && N % 8 == 0) }
    let (mut lo, mut hi) = (0, 0);
    for (k, chunk) in sizes.as_chunks::<8>().0.iter().enumerate() {
        let v = u64::from_le_bytes(*chunk);
        let pack = |x: u64| {
            let flags = x & 0x0101_0101_0101_0101;
            (flags.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (8 * k)
        };
        lo |= pack(v);
        hi |= pack(v >> 1);
    }
    [(1, lo & !hi), (2, hi & !lo), (3, lo & hi)]
}

/// Filters the groups of one size of [`for_each_group`]: the vertical edges of the 16 lines from
/// the row that starts at `row`, before the columns `x0 + 4 * i` for the bits `i` of `bits`, or the
/// horizontal edges above that row, from the columns `x0 + 16 * g` for the bits `g` of `bits`.
#[allow(clippy::too_many_arguments)]
fn deblock_groups<S: Sample>(
    band: &mut Band<'_, S>,
    x0: usize,
    y: usize,
    pass: usize,
    plane: usize,
    (size, bits): (u8, u64),
    edges: &[Edges; 4],
    limits: GroupLimits<'_, S>,
    bit_depth: u32,
) {
    let stride = band.stride;
    let row = (y - band.first) * stride;
    let d = &mut *band.data;
    let at = (row, x0, stride);
    let g = (bits, edges, limits, bit_depth);
    match (pass, size, plane) {
        (0, 1, _) => vertical_groups::<2, 4, 8, S>(d, at, g),
        (0, _, 1..) => vertical_groups::<3, 6, 8, S>(d, at, g),
        (0, 2, _) => vertical_groups::<4, 8, 8, S>(d, at, g),
        (0, ..) => vertical_groups::<7, 14, 16, S>(d, at, g),
        (_, 1, _) => horizontal_groups::<2, 4, S>(d, at, g),
        (_, _, 1..) => horizontal_groups::<3, 6, S>(d, at, g),
        (_, 2, _) => horizontal_groups::<4, 8, S>(d, at, g),
        _ => horizontal_groups::<7, 14, S>(d, at, g),
    }
}

/// Expand the four edge sizes to one size per line.
#[inline(always)]
fn group_sizes(edges: [u8; 4]) -> &'static [u8; LINES] {
    let sizes = edges
        .iter()
        .rev()
        .fold(0, |c, e| c << 2 | usize::from(e & 3));
    &SIZE_LANES[sizes]
}

/// The sizes and limits of a group, including any per-edge levels.
#[inline(always)]
fn group_lanes<'a, S: Sample>(
    edges: [u8; 4],
    limits: GroupLimits<'a, S>,
    mixed: &'a mut Option<Limits<S>>,
) -> (&'static [u8; LINES], &'a Limits<S>) {
    let limits = match limits {
        GroupLimits::Uniform(limits) => limits,
        GroupLimits::PerEdge(table) => mixed.insert(Limits::mixed(edges, table)),
    };
    (group_sizes(edges), limits)
}

/// When a whole pass has the same level, look up its limits just once.
#[derive(Clone, Copy)]
enum GroupLimits<'a, S> {
    Uniform(&'a Limits<S>),
    PerEdge(&'a [Limits<S>; 64]),
}

/// The bits, edges, filter limits and bit depth shared by groups of one size.
type Groups<'a, S> = (u64, &'a [Edges; 4], GroupLimits<'a, S>, u32);

/// Transpose eight samples from each chroma plane together. The edge
/// sizes are shared, but each plane keeps its own filter thresholds.
/// Returns false if the band cannot supply all 16 rows.
#[inline(never)]
fn vertical_chroma<S: Sample>(
    u: &mut Band<'_, S>,
    v: &mut Band<'_, S>,
    (x0, y): (usize, usize),
    mut bits: u64,
    edges: &[Edges; 4],
    [ul, vl]: [&Limits<S>; 2],
) -> bool {
    let stride = u.stride;
    let row = (y - u.first) * stride;
    let span = row..row + LINES * stride;
    let (Some(ub), Some(vb)) = (u.data.get_mut(span.clone()), v.data.get_mut(span)) else {
        return false;
    };
    let mut ur = ub.chunks_exact_mut(stride);
    let mut vr = vb.chunks_exact_mut(stride);
    let u: [&mut [S]; LINES] = std::array::from_fn(|_| ur.next().expect("16 rows"));
    let v: [&mut [S]; LINES] = std::array::from_fn(|_| vr.next().expect("16 rows"));
    while bits != 0 {
        let i = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let Some(left) = (x0 + 4 * i).checked_sub(4) else {
            continue;
        };
        let sizes = group_sizes([edges[0][i], edges[1][i], edges[2][i], edges[3][i]]);
        let lines = std::array::from_fn(|k| {
            let mut line = [S::ZERO; LINES];
            line[..8].copy_from_slice(&u[k][left..left + 8]);
            line[8..].copy_from_slice(&v[k][left..left + 8]);
            line
        });
        let mut cols = transpose_square(&lines);
        let filter = |columns: &mut [Lines<S>], limits: &Limits<S>| {
            filter_group::<3, 6, S>(
                columns[1..].first_chunk_mut().expect("six samples"),
                limits,
                sizes,
                8,
            )
        };
        let filtered_u = filter(&mut cols[..8], ul);
        let filtered_v = filter(&mut cols[8..], vl);
        if filtered_u || filtered_v {
            let lines = transpose_square(&cols);
            for (k, line) in lines.iter().enumerate() {
                u[k][left..left + 8].copy_from_slice(&line[..8]);
                v[k][left..left + 8].copy_from_slice(&line[8..]);
            }
        }
    }
    true
}

/// Filters the 16 lines of the vertical edges of [`deblock_groups`]: rows are lines. `H` samples
/// are read on each side, `L` in all. The transforms have `C / 2` columns or more on each side.
#[inline(never)]
fn vertical_groups<const H: usize, const L: usize, const C: usize, S: Sample>(
    d: &mut [S],
    (row, x0, stride): (usize, usize, usize),
    (mut bits, edges, limits, bit_depth): Groups<'_, S>,
) {
    let mut mixed = None;
    let Some(block) = d.get_mut(row..row + LINES * stride) else {
        // At the bottom of a plane: through a copy of the rows it has.
        let rows = d.len().saturating_sub(row) / stride;
        while bits != 0 {
            let i = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let Some(left) = (x0 + 4 * i).checked_sub(C / 2) else {
                continue;
            };
            let mut copy = [S::ZERO; LINES * 16];
            for (k, to) in copy.chunks_exact_mut(C).take(rows).enumerate() {
                to.copy_from_slice(&d[row + k * stride + left..][..C]);
            }
            let mut one = [[0; UNITS]; 4];
            for k in 0..4 {
                one[k][0] = edges[k][i];
            }
            let g = (1, &one, limits, bit_depth);
            vertical_groups::<H, L, C, S>(&mut copy, (0, C / 2, C), g);
            for (k, from) in copy.chunks_exact(C).take(rows).enumerate() {
                d[row + k * stride + left..][..C].copy_from_slice(from);
            }
        }
        return;
    };
    // The rows have the same length: their bounds are checked once for each group.
    let mut rows = block.chunks_exact_mut(stride);
    let mut rows: [&mut [S]; LINES] = std::array::from_fn(|_| rows.next().expect("16 rows"));
    while bits != 0 {
        let i = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let x = x0 + 4 * i;
        let Some(left) = x.checked_sub(C / 2) else {
            continue;
        };
        let group = [edges[0][i], edges[1][i], edges[2][i], edges[3][i]];
        let (sizes, limits) = group_lanes(group, limits, &mut mixed);
        // Transposed in registers: through memory, the loads would wait for the stores of
        // smaller parts of them.
        let mut v = [[S::ZERO; LINES]; C];
        if C == LINES {
            let lines = std::array::from_fn(|k| {
                *rows[k][left..].first_chunk::<LINES>().expect("16 samples")
            });
            v.copy_from_slice(&transpose_square(&lines));
        } else if size_of::<S>() == 2 {
            // Lines of 16-bit samples take two vectors: compilers do the steps of [`transpose`] on
            // them sample by sample. The loads here have the size of the stores before.
            let lines = std::array::from_fn(|k| *rows[k][left..].first_chunk().expect("8 samples"));
            transpose_wide(&lines, v.first_chunk_mut().expect("C == 8"));
        } else {
            let lines: [Lines<S>; LINES] = std::array::from_fn(|k| {
                let row = &rows[k][left..left + 8];
                std::array::from_fn(|i| row[i % 8])
            });
            *v.first_chunk_mut().expect("C == 8") = transpose(&lines);
        }
        if H < 4 {
            // Keep only the columns the filter reads. For short filters this
            // lets the compiler omit the unused columns of the transpose.
            let mut active: [Lines<S>; L] = std::array::from_fn(|i| v[C / 2 - H + i]);
            if filter_group::<H, L, S>(&mut active, limits, sizes, bit_depth) {
                let mut lines = [[S::ZERO; 4]; LINES];
                transpose_4(active[H - 2..].first_chunk().expect("H >= 2"), &mut lines);
                for (line, row) in lines.iter().zip(&mut rows) {
                    row[x - 2..x + 2].copy_from_slice(line);
                }
            }
            continue;
        }
        let filtered = v[C / 2 - H..].first_chunk_mut::<L>().expect("C >= L");
        if !filter_group::<H, L, S>(filtered, limits, sizes, bit_depth) {
            continue;
        }
        if C == LINES {
            let lines = transpose_square(v.first_chunk().expect("C == LINES"));
            for (line, row) in lines.iter().zip(&mut rows) {
                row[left..left + LINES].copy_from_slice(line);
            }
        } else {
            let mut lines = [[S::ZERO; 8]; LINES];
            transpose_back(v.first_chunk().expect("C == 8"), &mut lines);
            for (line, row) in lines.iter().zip(&mut rows) {
                row[left..left + 8].copy_from_slice(line);
            }
        }
    }
}

/// Deblocks the horizontal seam between the bottom rows of `above` and top rows of `below`.
#[allow(clippy::too_many_arguments)]
fn deblock_seam_groups<S: Sample>(
    above: &mut Band<'_, S>,
    below: &mut Band<'_, S>,
    x0: usize,
    plane: usize,
    (size, bits): (u8, u64),
    edges: &[Edges; 4],
    limits: GroupLimits<'_, S>,
    bit_depth: u32,
) {
    let stride = below.stride;
    let g = (bits, edges, limits, bit_depth);
    match (size, plane) {
        (1, _) => horizontal_seam::<2, 4, S>(above, below, (x0, stride), g),
        (_, 1..) => horizontal_seam::<3, 6, S>(above, below, (x0, stride), g),
        (2, _) => horizontal_seam::<4, 8, S>(above, below, (x0, stride), g),
        _ => horizontal_seam::<7, 14, S>(above, below, (x0, stride), g),
    }
}

#[inline(never)]
fn horizontal_seam<const H: usize, const L: usize, S: Sample>(
    above: &mut Band<'_, S>,
    below: &mut Band<'_, S>,
    (x0, stride): (usize, usize),
    g: Groups<'_, S>,
) {
    let Some(a_start) = above.data.len().checked_sub(H * stride) else {
        return;
    };
    let (Some(a_blk), Some(b_blk)) = (
        above.data.get_mut(a_start..),
        below.data.get_mut(..H * stride),
    ) else {
        return;
    };
    let mut a_rows = a_blk.chunks_exact_mut(stride);
    let mut b_rows = b_blk.chunks_exact_mut(stride);
    let mut rows: [&mut [S]; L] = std::array::from_fn(|i| {
        if i < H {
            a_rows.next().expect("above H rows")
        } else {
            b_rows.next().expect("below H rows")
        }
    });
    horizontal_groups_rows::<H, L, S>(&mut rows, (x0, stride), g);
}

/// [`vertical_groups`] for horizontal edges: columns are lines.
#[inline(never)]
fn horizontal_groups<const H: usize, const L: usize, S: Sample>(
    d: &mut [S],
    (row, x0, stride): (usize, usize, usize),
    g: Groups<'_, S>,
) {
    let Some(top) = row.checked_sub(H * stride) else {
        return;
    };
    let Some(block) = d.get_mut(top..top + L * stride) else {
        return;
    };
    let mut rows = block.chunks_exact_mut(stride);
    let mut rows: [&mut [S]; L] = std::array::from_fn(|_| rows.next().expect("L rows"));
    horizontal_groups_rows::<H, L, S>(&mut rows, (x0, stride), g);
}

#[inline(always)]
fn horizontal_groups_rows<const H: usize, const L: usize, S: Sample>(
    rows: &mut [&mut [S]; L],
    (x0, stride): (usize, usize),
    (mut bits, edges, limits, bit_depth): Groups<'_, S>,
) {
    let mut mixed = None;
    // The samples that the filters change: 2 on each side, 3 for size 8, 6 for size 16.
    let changed = match H {
        7 => 6,
        4 => 3,
        _ => 2,
    };
    while bits != 0 {
        let g = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let x = x0 + 16 * g;
        let group = *edges[0][4 * g..].first_chunk().expect("4 edges");
        let (sizes, limits) = group_lanes(group, limits, &mut mixed);
        let mut v = [[S::ZERO; LINES]; L];
        // Keep the width check outside the row loops so full groups use fixed-size
        // loads and stores. The last group can have as few as four samples.
        if x + LINES <= stride {
            for (v, row) in v.iter_mut().zip(rows.iter()) {
                v.copy_from_slice(&row[x..x + LINES]);
            }
            if filter_group::<H, L, S>(&mut v, limits, sizes, bit_depth) {
                for j in H - changed..H + changed {
                    rows[j][x..x + LINES].copy_from_slice(&v[j]);
                }
            }
        } else {
            let lines = stride - x;
            for (v, row) in v.iter_mut().zip(rows.iter()) {
                v[..lines].copy_from_slice(&row[x..]);
            }
            if filter_group::<H, L, S>(&mut v, limits, sizes, bit_depth) {
                for j in H - changed..H + changed {
                    rows[j][x..].copy_from_slice(&v[j][..lines]);
                }
            }
        }
    }
}

/// Deblocks frame `planes` in place using `lf_tx_sizes` and uniform `[y_v, y_h, u, v]` filter
/// levels (mirroring AV1 §7.14). When `inter_skip` is `Some((skips, is_inters, mi_sizes))`,
/// internal edges inside skipped inter blocks are skipped just like [`Frame::deblock_edge`].
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn deblock_planes<S: Sample>(
    planes: &mut [Plane<S>],
    lf_tx_sizes: &[Vec<u8>; 3],
    mi_rows: usize,
    mi_cols: usize,
    mi_stride: usize,
    sub_x: usize,
    sub_y: usize,
    bit_depth: u32,
    width: usize,
    height: usize,
    level: [u8; 4],
    sharpness: u8,
    threads: usize,
    inter_skip: Option<(&[bool], &[bool], &[u8])>,
) {
    if level == [0; 4] {
        return;
    }
    let sizes = [0, 1, 2].map(|plane: usize| -> Vec<u8> {
        let tx_sizes = lf_tx_sizes[plane].iter();
        tx_sizes.map(|&tx| EDGE_SIZES[usize::from(tx)]).collect()
    });
    let starts: Vec<usize> = (0..planes[0].data.len() / planes[0].stride)
        .step_by(64)
        .collect();
    let limits = Limits::table(sharpness, bit_depth);
    let filtered = |plane: usize| plane == 0 || level[1 + plane] != 0;
    let run_edges =
        |plane: usize, pass: usize, band: &mut Band<'_, S>, rows: std::ops::Range<usize>| {
            let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
            let lvl = level[if plane == 0 { pass } else { plane + 1 }];
            if lvl == 0 {
                return;
            }
            let edges = TransformEdges {
                sizes: &sizes[plane],
                stride: mi_stride,
                first: (0, 0),
                sub: (sx, sy),
                pass,
                plane,
            };
            let limits = GroupLimits::Uniform(&limits[usize::from(lvl & 63)]);
            let find = |row: usize, col: usize, units: usize| {
                let mut found = edges.find(row, col, units, lvl & 63);
                let Some((skips, is_inters, mi_sizes)) = inter_skip else {
                    return found;
                };
                for (i, edge) in found.iter_mut().enumerate().filter(|(_, e)| **e != 0) {
                    let col = col + (i << sx);
                    let mi = (row | sy) * mi_stride + (col | sx);
                    if skips[mi]
                        && is_inters[mi]
                        && inside_block(mi_sizes[mi], row, col, (sx, sy), pass)
                    {
                        *edge = 0;
                    }
                }
                found
            };
            let rows = rows.start..rows.end.min(height.div_ceil(4));
            let cols = 0..mi_cols.min(width.div_ceil(4));
            for_each_group(
                pass,
                rows,
                cols,
                (sx, sy),
                find,
                |row, col, groups, edges| {
                    let (x, y) = ((col * 4) >> sx, (row * 4) >> sy);
                    deblock_groups(band, x, y, pass, plane, groups, edges, limits, bit_depth);
                },
            );
        };
    run(
        make_plane_bands(planes, sub_y, &starts),
        threads,
        |mut bands| {
            for (plane, band) in bands.iter_mut().enumerate().filter(|(p, _)| filtered(*p)) {
                let sy = if plane > 0 { sub_y } else { 0 };
                let first = (band.first << sy) / 4;
                let end = (((band.first + band.rows()) << sy) / 4).min(mi_rows);
                run_edges(plane, 0, band, first..end);
                let skip = if first > 0 { 1 << sy } else { 0 };
                run_edges(plane, 1, band, first + skip..end);
            }
        },
    );
    let around: Vec<usize> = starts.iter().map(|y| y.saturating_sub(32)).collect();
    run(make_plane_bands(planes, sub_y, &around), 1, |mut bands| {
        for (plane, band) in bands.iter_mut().enumerate().filter(|(p, _)| filtered(*p)) {
            let sy = if plane > 0 { sub_y } else { 0 };
            let row = ((band.first << sy) + 32) / 4;
            if band.first > 0 && row < mi_rows {
                run_edges(plane, 1, band, row..row + 1);
            }
        }
    });
}

/// Deblocks intra-coded frame `planes` in place using `lf_tx_sizes` and uniform `[y_v, y_h, u, v]`
/// filter levels (mirroring AV1 §7.14).
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn deblock_intra_planes<S: Sample>(
    planes: &mut [Plane<S>],
    lf_tx_sizes: &[Vec<u8>; 3],
    mi_rows: usize,
    mi_cols: usize,
    mi_stride: usize,
    sub_x: usize,
    sub_y: usize,
    bit_depth: u32,
    width: usize,
    height: usize,
    level: [u8; 4],
    sharpness: u8,
    threads: usize,
) {
    deblock_planes(
        planes,
        lf_tx_sizes,
        mi_rows,
        mi_cols,
        mi_stride,
        sub_x,
        sub_y,
        bit_depth,
        width,
        height,
        level,
        sharpness,
        threads,
        None,
    );
}

/// Computes CDEF primary direction and variance for an 8×8 luma block at 4×4 MI `(r, c)`.
#[doc(hidden)]
pub fn cdef_find_dir<S: Sample>(y: &Plane<S>, r: usize, c: usize, bit_depth: u32) -> (usize, i32) {
    cdef_direction(&y.data[r * 4 * y.stride + c * 4..], y.stride, bit_depth - 8)
}

/// Runs the AV1 CDEF filter on a single 8×8 luma (or subsampled chroma) block from `src` into `out`.
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn cdef_filter_block<S: Sample>(
    src: &Plane<S>,
    out: &mut [S],
    out_stride: usize,
    (sx, sy): (usize, usize),
    (mi_rows, mi_cols): (usize, usize),
    r: usize,
    c: usize,
    pri: i32,
    sec: i32,
    damping: u32,
    dir: usize,
    bit_depth: u32,
) {
    let (x0, y0) = ((c * 4) >> sx, (r * 4) >> sy);
    let (w, h) = (8 >> sx, 8 >> sy);
    if pri == 0 && sec == 0 {
        for i in 0..h {
            out[i * out_stride..][..w]
                .copy_from_slice(&src.data[(y0 + i) * src.stride + x0..][..w]);
        }
        return;
    }
    let coeff_shift = bit_depth - 8;
    let (max_y, max_x) = ((mi_rows * 4) >> sy, (mi_cols * 4) >> sx);
    let taps = ((pri >> coeff_shift) & 1) as usize;
    let adj = |strength: i32| {
        if strength == 0 {
            0
        } else {
            damping.saturating_sub(strength.ilog2())
        }
    };
    let pri = CdefTaps {
        strength: pri as u16,
        adj: adj(pri),
        weights: CDEF_PRI_TAPS[taps],
    };
    let sec = CdefTaps {
        strength: sec as u16,
        adj: adj(sec),
        weights: CDEF_SEC_TAPS,
    };
    if x0 >= 2 && y0 >= 2 && x0 + w + 2 <= max_x && y0 + h + 2 <= max_y {
        dispatch_cdef_rows(
            w,
            &src.data[..],
            y0 * src.stride + x0,
            src.stride,
            dir,
            [&pri, &sec],
            out,
            out_stride,
            h,
        );
    } else {
        let mut buf = [UNAVAILABLE as u16; CDEF_BUF * CDEF_BUF];
        let (x_lo, x_hi) = (x0.max(2) - 2, (x0 + w + 2).min(max_x));
        for y in y0.max(2) - 2..(y0 + h + 2).min(max_y) {
            let to = (y + 2 - y0) * CDEF_BUF + x_lo + 2 - x0;
            for (d, &s) in buf[to..][..x_hi - x_lo]
                .iter_mut()
                .zip(&src.data[y * src.stride..][x_lo..x_hi])
            {
                *d = s.to_u16();
            }
        }
        dispatch_cdef_rows(
            w,
            &buf,
            2 * CDEF_BUF + 2,
            CDEF_BUF,
            dir,
            [&pri, &sec],
            out,
            out_stride,
            h,
        );
    }
}

/// Maps `y_dir` to chroma CDEF direction.
#[doc(hidden)]
pub fn cdef_uv_dir(sub_x: usize, sub_y: usize, y_dir: usize) -> usize {
    CDEF_UV_DIR[sub_x][sub_y][y_dir]
}

/// Runs the AV1 Wiener loop restoration filter (§7.17.4) on one stripe region.
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn lr_wiener_region<S: Sample>(
    cur: &Plane<S>,
    cdef: &Plane<S>,
    end_x: isize,
    end_y: isize,
    stripe_start: isize,
    stripe_end: isize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    wiener_taps: [[i32; 3]; 2],
    bit_depth: u32,
) -> Vec<S> {
    let unit = LrUnit {
        kind: 1,
        wiener: wiener_taps,
        sgr_set: 0,
        sgr_xqd: [0; 2],
    };
    let (end, stripe) = ((end_x, end_y), [stripe_start, stripe_end]);
    restored_region(cur, cdef, end, stripe, (x, y), (w, h), &unit, bit_depth)
}

/// Runs the AV1 self-guided (SGR) loop restoration filter (§7.17.2) on one stripe region.
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn lr_sgr_region<S: Sample>(
    cur: &Plane<S>,
    cdef: &Plane<S>,
    end_x: isize,
    end_y: isize,
    stripe_start: isize,
    stripe_end: isize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    sgr_set: u8,
    sgr_xqd: [i32; 2],
    bit_depth: u32,
) -> Vec<S> {
    let unit = LrUnit {
        kind: 2,
        wiener: [[0; 3]; 2],
        sgr_set,
        sgr_xqd,
    };
    let (end, stripe) = ((end_x, end_y), [stripe_start, stripe_end]);
    restored_region(cur, cdef, end, stripe, (x, y), (w, h), &unit, bit_depth)
}

/// A region of `size` at `at` filtered as `unit` says, from deblocked and CDEF planes.
#[allow(clippy::too_many_arguments)] // Those of its callers.
fn restored_region<S: Sample>(
    cur: &Plane<S>,
    cdef: &Plane<S>,
    (end_x, end_y): (isize, isize),
    stripe: [isize; 2],
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    unit: &LrUnit,
    bit_depth: u32,
) -> Vec<S> {
    // Only the columns that the filters read.
    let first = x.saturating_sub(LR_PAD);
    let stride = (x + w + LR_PAD).min(end_x as usize + 1) - first;
    let mut rows = Vec::with_capacity(h * stride);
    for row in cdef.data[y * cdef.stride..].chunks(cdef.stride).take(h) {
        rows.extend_from_slice(&row[first..][..stride]);
    }
    let row = |y: isize| &cur.data[y.clamp(0, end_y) as usize * cur.stride + first..];
    let mut src = Source {
        above: (stripe[0] > 0).then(|| [row(stripe[0] - 2), row(stripe[0] - 1)]),
        below: (stripe[1] < end_y).then(|| [row(stripe[1] + 1), row(stripe[1] + 2)]),
        rows: &mut rows,
        left: [[S::ZERO; LR_PAD]; STRIPE],
        stride,
        width: stride,
    };
    let region = Region { x: x - first, w, h };
    src.left = src.columns_before(region.x, h);
    filter_unit(
        &mut src,
        unit,
        &region,
        bit_depth,
        &mut LrScratch::default(),
    );
    let rows = rows.chunks(stride);
    rows.flat_map(|row| &row[region.x..][..w])
        .copied()
        .collect()
}

/// How many lines that cross an edge are filtered together.
const LINES: usize = 16;

/// One sample of each line.
type Lines<S> = [S; LINES];

/// The filter size of each line of a group of 4 edges, from their 4 sizes of 2 bits.
static SIZE_LANES: [[u8; LINES]; 256] = {
    let mut lanes = [[0; LINES]; 256];
    let mut sizes = 0;
    while sizes < 256 {
        let mut k = 0;
        while k < LINES {
            lanes[sizes][k] = (sizes >> (2 * (k / 4)) & 3) as u8;
            k += 1;
        }
        sizes += 1;
    }
    lanes
};

/// `limit`, `blimit` and `thresh` of the lines of a group (§7.14.4), for their bit depth.
#[derive(Clone, Copy)]
pub(super) struct Limits<S> {
    limit: Lines<S>,
    blimit: Lines<S>,
    thresh: Lines<S>,
}

impl<S: Sample> Limits<S> {
    /// The limits of each level, the same on every line.
    pub(super) fn table(sharpness: u8, bit_depth: u32) -> Box<[Self; 64]> {
        let shift = match sharpness {
            0 => 0,
            1..=4 => 1,
            _ => 2,
        };
        let cap = if sharpness > 0 {
            9 - sharpness
        } else {
            u8::MAX
        };
        let scaled = |v: u8| [S::from_u16(u16::from(v) << (bit_depth - 8)); LINES];
        Box::new(std::array::from_fn(|lvl| {
            let lvl = lvl as u8;
            let limit = (lvl >> shift).min(cap).max(1);
            Self {
                limit: scaled(limit),
                // 193 at most.
                blimit: scaled(2 * lvl + 4 + limit),
                thresh: scaled(lvl >> 4),
            }
        }))
    }

    /// The limits of 4 [`Edges`] of different levels, 4 lines each.
    fn mixed(edges: [u8; 4], table: &[Self; 64]) -> Self {
        let of = |k: usize| &table[usize::from(edges[k / 4] >> 2)];
        Self {
            limit: std::array::from_fn(|k| of(k).limit[k]),
            blimit: std::array::from_fn(|k| of(k).blimit[k]),
            thresh: std::array::from_fn(|k| of(k).thresh[k]),
        }
    }
}

/// All ones where `b` is true. The masks of the filters have the size of the samples, and their
/// loops on the lines have no exit: only such loops are vectorized, with 16 lanes for 8 bits.
#[inline(always)]
fn mask<S: Sample>(b: bool) -> S {
    if b { !S::ZERO } else { S::ZERO }
}

#[inline(always)]
fn any<S: Sample>(mask: &Lines<S>) -> bool {
    mask.iter().fold(S::ZERO, |any, &m| any | m) != S::ZERO
}

/// `zip1` and `zip2` of Arm: the lanes of `a` and `b` in turn, from their low halves, then from
/// their high halves.
#[inline(always)]
fn zip<S: Sample>(a: Lines<S>, b: Lines<S>) -> (Lines<S>, Lines<S>) {
    let low = std::array::from_fn(|i| if i % 2 == 0 { a[i / 2] } else { b[i / 2] });
    let high = std::array::from_fn(|i| {
        if i % 2 == 0 {
            a[8 + i / 2]
        } else {
            b[8 + i / 2]
        }
    });
    (low, high)
}

/// Transposes 16 rows of 8 samples, in the low halves of `rows`, into 8 columns. Rows `k` and
/// `k + 8` are interleaved first; each step of [`zip`] then rotates the 7 bits of the position of
/// a sample (3 for the vector, 4 for the lane) by one, and 3 steps make the column the vector.
#[inline(always)]
fn transpose<S: Sample>(rows: &[Lines<S>; LINES]) -> [Lines<S>; 8] {
    let mut x: [Lines<S>; 8] = std::array::from_fn(|k| zip(rows[k], rows[k + 8]).0);
    for _ in 0..3 {
        let mut y = x;
        for i in 0..4 {
            (y[2 * i], y[2 * i + 1]) = zip(x[i], x[i + 4]);
        }
        x = y;
    }
    x
}

/// Takes one value of each of the `N` parts of `from` in turn, `LEN` in all.
#[inline(always)]
fn interleave<const N: usize, const LEN: usize, S: Sample>(from: &[S], to: &mut [S]) {
    let (from, to) = (&from[..LEN], &mut to[..LEN]);
    for k in 0..LEN / N {
        for j in 0..N {
            to[N * k + j] = from[LEN / N * j + k];
        }
    }
}

/// [`transpose`] for samples of 16 bits, through memory.
#[inline(never)]
fn transpose_wide<S: Sample>(rows: &[[S; 8]; LINES], columns: &mut [Lines<S>; 8]) {
    let mut half = [S::ZERO; 8 * LINES];
    interleave::<4, 128, S>(rows.as_flattened(), &mut half);
    interleave::<4, 128, S>(&half, columns.as_flattened_mut());
}

/// Transposes all 16 columns of a long vertical filter together, in either direction.
#[inline(never)]
fn transpose_square<S: Sample>(rows: &[Lines<S>; LINES]) -> [Lines<S>; LINES] {
    let mut half = [S::ZERO; LINES * LINES];
    let mut columns = [[S::ZERO; LINES]; LINES];
    interleave::<4, 256, S>(rows.as_flattened(), &mut half);
    interleave::<4, 256, S>(&half, columns.as_flattened_mut());
    columns
}

/// The reverse of [`transpose`], through memory. Like the function below, it is not inlined:
/// in a larger function, its loop is not vectorized.
#[inline(never)]
fn transpose_back<S: Sample>(columns: &[Lines<S>; 8], rows: &mut [[S; 8]; LINES]) {
    let mut half = [S::ZERO; 8 * LINES];
    interleave::<4, 128, S>(columns.as_flattened(), &mut half);
    interleave::<2, 128, S>(&half, rows.as_flattened_mut());
}

/// Transposes 4 columns into rows.
#[inline(never)]
fn transpose_4<S: Sample>(columns: &[Lines<S>; 4], rows: &mut [[S; 4]; LINES]) {
    interleave::<4, 64, S>(columns.as_flattened(), rows.as_flattened_mut());
}

/// The sample filtering process (§7.14.6) on the 16 lines of a group: `v` has the `H` samples
/// before the edge, then the `H` after. Each line is filtered with `limits` and the size of its edge, which
/// can be smaller than `H`: `sizes` has their sizes, as [`Edges`]. Returns whether any line
/// changes.
#[inline(never)]
fn filter_group<const H: usize, const L: usize, S: Sample>(
    v: &mut [Lines<S>; L],
    limits: &Limits<S>,
    sizes: &[u8; LINES],
    bit_depth: u32,
) -> bool {
    // For long filters, check the endpoints first. Comparing the overlapping
    // slices then checks that the first 13 samples of each line are equal.
    if H == 7 && v[0] == v[L - 1] && v[..L - 2] == v[1..L - 1] {
        return false;
    }
    let (q0, p0) = (H, H - 1);
    let one = S::from_u16(1 << (bit_depth - 8));
    let before = *v;
    let at = |i: usize, k: usize| before[i][k];
    let mut changes = [S::ZERO; LINES];
    let [mut filtered, mut hev, mut flat, mut mid] = [[S::ZERO; LINES]; 4];
    for k in 0..LINES {
        mid[k] = mask(sizes[k] >= 2);
    }
    for k in 0..LINES {
        let (vp1, vp0, vq0, vq1) = (at(p0 - 1, k), at(p0, k), at(q0, k), at(q0 + 1, k));
        let inner = vp1.abs_diff(vp0).max(vq1.abs_diff(vq0));
        // The largest distance between neighbours, then to the samples next to the edge.
        let (mut outer, mut far) = (inner, inner);
        if H >= 3 {
            let (vp2, vq2) = (at(p0 - 2, k), at(q0 + 2, k));
            outer = vp2.abs_diff(vp1).max(vq2.abs_diff(vq1));
            far = far.max(vp2.abs_diff(vp0)).max(vq2.abs_diff(vq0));
            if H >= 4 {
                let (vp3, vq3) = (at(p0 - 3, k), at(q0 + 3, k));
                outer = outer.max(vp3.abs_diff(vp2)).max(vq3.abs_diff(vq2));
                far = far.max(vp3.abs_diff(vp0)).max(vq3.abs_diff(vq0));
            }
            // Edges of size 4 only read 2 samples on each side.
            outer = inner.max(outer & mid[k]);
        }
        let across = vp0.abs_diff(vq0);
        // With constant sides and a step of at most one, the four-tap
        // adjustment rounds to zero. The six-tap average gives the opposite
        // side at most 3/8 of the weight, so it also rounds back to the input.
        if H == 3 {
            changes[k] = outer | (across >> 1);
        }
        // For 8-bit samples a saturated sum exceeds the maximum `blimit` of 193.
        let across = across
            .saturating_add(across)
            .saturating_add(vp1.abs_diff(vq1) >> 1);
        filtered[k] = mask::<S>(outer <= limits.limit[k])
            & mask(across <= limits.blimit[k])
            & mask(sizes[k] != 0);
        hev[k] = mask(inner > limits.thresh[k]);
        if H >= 3 {
            flat[k] = filtered[k] & mid[k] & mask(far <= one);
        }
    }
    if H == 3 && !any(&changes) {
        return false;
    }
    if !any(&filtered) {
        return false;
    }
    // The narrow filter process on every filtered line, without a branch: the wide filters
    // below read `before` and overwrite all the samples it changed on the flat lines.
    let near = v[p0 - 1..].first_chunk_mut().expect("H >= 2");
    if size_of::<S>() == 1 {
        narrow_8bit(near, &filtered, &hev);
    } else {
        narrow(near, &filtered, &hev, bit_depth);
    }
    if H == 2 {
        return true;
    }
    let mut flatter = [S::ZERO; LINES];
    if H == 7 {
        let mut far = [S::ZERO; LINES];
        for i in 4..7 {
            for (k, far) in far.iter_mut().enumerate() {
                let p = at(p0 - i, k).abs_diff(at(p0, k));
                *far = (*far).max(p).max(at(q0 + i, k).abs_diff(at(q0, k)));
            }
        }
        for k in 0..LINES {
            flatter[k] = flat[k] & mask(sizes[k] == 3) & mask(far[k] <= one);
        }
    }
    if H == 3 {
        // Expand wide::<2, 1, 3> into four independent sums. The two
        // sides and the middle four samples are shared between outputs.
        for k in 0..LINES {
            let at = |i: usize| before[i][k].to_u16();
            let p = at(0) + at(1) + at(2);
            let q = at(3) + at(4) + at(5);
            let middle = at(1) + at(2) + at(3) + at(4);
            let sums = [
                2 * p + at(0) + at(3),
                p + middle + at(3),
                q + middle + at(2),
                2 * q + at(5) + at(2),
            ];
            for (i, sum) in sums.into_iter().enumerate() {
                let average = S::from_u16((sum + 4) >> 3);
                v[i + 1][k] = (average & flat[k]) | (v[i + 1][k] & !flat[k]);
            }
        }
    } else {
        wide::<3, 0, 3, S>(&before, v, &flat);
    }
    if any(&flatter) {
        wide::<6, 1, 4, S>(&before, v, &flatter);
    }
    true
}

/// The narrow filter process on the 2 samples on each side of the edge, where `filtered` is set.
#[inline(always)]
fn narrow<S: Sample>(v: &mut [Lines<S>; 4], filtered: &Lines<S>, hev: &Lines<S>, bit_depth: u32) {
    let (lo, hi) = (-(1 << (bit_depth - 1)), (1 << (bit_depth - 1)) - 1);
    let off = 1 << (bit_depth - 1);
    for k in 0..LINES {
        let clamp = |v: i16| v.max(lo).min(hi);
        let signed = |v: S| v.to_i16() - off;
        let (ps1, ps0) = (signed(v[0][k]), signed(v[1][k]));
        let (qs0, qs1) = (signed(v[2][k]), signed(v[3][k]));
        let (filtered, hev) = (filtered[k].to_i16(), hev[k].to_i16());
        let filter = clamp(ps1 - qs1) & hev;
        let filter = clamp(filter + 3 * (qs0 - ps0)) & filtered;
        let filter1 = clamp(filter + 4) >> 3;
        let filter2 = clamp(filter + 3) >> 3;
        let outer = ((filter1 + 1) >> 1) & !hev;
        v[0][k] = S::from_i16(clamp(ps1 + outer) + off);
        v[1][k] = S::from_i16(clamp(ps0 + filter2) + off);
        v[2][k] = S::from_i16(clamp(qs0 - filter1) + off);
        v[3][k] = S::from_i16(clamp(qs1 - outer) + off);
    }
}

/// [`narrow`] for samples of 8 bits, where saturating replaces `clamp`: also at each of the 3
/// additions, which all go in the same direction.
#[inline(always)]
fn narrow_8bit<S: Sample>(v: &mut [Lines<S>; 4], filtered: &Lines<S>, hev: &Lines<S>) {
    for k in 0..LINES {
        let signed = |v: S| (v.to_u16() as u8 ^ 0x80) as i8;
        let (ps1, ps0) = (signed(v[0][k]), signed(v[1][k]));
        let (qs0, qs1) = (signed(v[2][k]), signed(v[3][k]));
        let (filtered, hev) = (filtered[k].to_u16() as i8, hev[k].to_u16() as i8);
        let step = qs0.saturating_sub(ps0);
        let filter = (ps1.saturating_sub(qs1) & hev)
            .saturating_add(step)
            .saturating_add(step)
            .saturating_add(step)
            & filtered;
        let filter1 = filter.saturating_add(4) >> 3;
        let filter2 = filter.saturating_add(3) >> 3;
        let outer = ((filter1 + 1) >> 1) & !hev;
        let sample = |v: i8| S::from_u16(u16::from(v as u8 ^ 0x80));
        v[0][k] = sample(ps1.saturating_add(outer));
        v[1][k] = sample(ps0.saturating_add(filter2));
        v[2][k] = sample(qs0.saturating_sub(filter1));
        v[3][k] = sample(qs1.saturating_sub(outer));
    }
}

/// The wide filter process, where `mask` is set: each sample becomes the average of the `2N + 1`
/// around it, the nearest `2 * N2 + 1` counted twice.
#[inline(always)]
fn wide<const N: usize, const N2: usize, const LOG2: u32, S: Sample>(
    v: &[Lines<S>],
    out: &mut [Lines<S>],
    mask: &Lines<S>,
) {
    let first = v.len() / 2 - N - 1;
    let v = &v[first..][..2 * N + 2];
    let out = &mut out[first..][..2 * N + 2];
    let last = 2 * N + 1;
    // 16 samples of 12 bits use the sign bit: `sum` is unsigned.
    let mut sum = [0u16; LINES];
    for k in 0..LINES {
        sum[k] = N as u16 * v[0][k].to_u16();
    }
    for v in &v[1..N + 2] {
        for k in 0..LINES {
            sum[k] += v[k].to_u16();
        }
    }
    for i in 1..last {
        let (entering, leaving) = (&v[(i + 1 + N).min(last)], &v[i.saturating_sub(N)]);
        let (before, at, after) = (&v[i - 1], &v[i], &v[i + 1]);
        let mut average = [S::ZERO; LINES];
        for k in 0..LINES {
            let mut total = sum[k] + at[k].to_u16();
            if N2 == 1 {
                total += before[k].to_u16() + after[k].to_u16();
            }
            average[k] = S::from_u16((total + (1 << (LOG2 - 1))) >> LOG2);
            sum[k] = sum[k] + entering[k].to_u16() - leaving[k].to_u16();
        }
        for (out, (average, mask)) in out[i].iter_mut().zip(average.into_iter().zip(*mask)) {
            *out = (average & mask) | (*out & !mask);
        }
    }
}

struct CdefTaps {
    strength: u16,
    adj: u32,
    weights: [i16; 2],
}

#[allow(clippy::too_many_arguments)]
fn dispatch_cdef_rows<F: Sample, S: Sample>(
    w: usize,
    from: &[F],
    start: usize,
    from_stride: usize,
    dir: usize,
    taps: [&CdefTaps; 2],
    out: &mut [S],
    stride: usize,
    h: usize,
) {
    let rows = match (w, taps[0].strength != 0, taps[1].strength != 0) {
        (8, true, true) => cdef_rows::<8, true, true, F, S>,
        (8, true, _) => cdef_rows::<8, true, false, F, S>,
        (8, ..) => cdef_rows::<8, false, true, F, S>,
        (_, true, true) => cdef_rows::<4, true, true, F, S>,
        (_, true, _) => cdef_rows::<4, true, false, F, S>,
        _ => cdef_rows::<4, false, true, F, S>,
    };
    rows(from, start, from_stride, dir, taps, out, stride, h);
}

/// Samples that CDEF filters at once: 2 rows of 8, or 4 of 4.
const CDEF_LANES: usize = 16;
/// Row length of the patch of a 64×64 block for CDEF, with the 2 samples on each side.
const CDEF_PATCH: usize = 72;
/// Above the last index of a patch: 68 rows of 72.
const CDEF_PATCH_MASK: usize = 8191;
/// Length of a patch, with the lanes read past the mask.
const CDEF_PATCH_LEN: usize = CDEF_PATCH_MASK + 1 + CDEF_LANES;

/// Filters the `h` rows of `W` samples of a CDEF block that starts at `start`, [`CDEF_LANES`]
/// samples at a time so that the loops vectorize. The primary taps follow `dir`.
#[allow(clippy::too_many_arguments)] // A block in two images.
fn cdef_rows<const W: usize, const PRI: bool, const SEC: bool, F: Sample, S: Sample>(
    from: &[F],
    start: usize,
    from_stride: usize,
    dir: usize,
    taps: [&CdefTaps; 2],
    out: &mut [S],
    stride: usize,
    h: usize,
) {
    // The block and the 2 samples around it, in rows of 16.
    let mut block = [F::ZERO; 256 + CDEF_LANES];
    let rows = from[start - 2 * from_stride - 2..].chunks(from_stride);
    for (to, row) in block.chunks_exact_mut(16).zip(rows).take(h + 4) {
        to[..W].copy_from_slice(&row[..W]);
        to[W..W + 4].copy_from_slice(&row[W..W + 4]);
    }
    cdef_block_rows::<W, 16, 255, { 256 + CDEF_LANES }, PRI, SEC, false, F, S>(
        &block,
        2 * 16 + 2,
        dir,
        taps,
        out,
        0,
        stride,
        h,
    );
}

/// [`cdef_rows`] on the patch of a 64×64 block, without a copy.
#[allow(clippy::too_many_arguments)] // A block in two images.
fn cdef_patch_rows<const W: usize, const PRI: bool, const SEC: bool, S: Sample>(
    patch: &[S; CDEF_PATCH_LEN],
    start: usize,
    dir: usize,
    taps: [&CdefTaps; 2],
    out: &mut [S],
    x0: usize,
    stride: usize,
    h: usize,
) {
    cdef_block_rows::<W, CDEF_PATCH, CDEF_PATCH_MASK, CDEF_PATCH_LEN, PRI, SEC, true, S, S>(
        patch, start, dir, taps, out, x0, stride, h,
    );
}

/// The filter of [`cdef_rows`] on `block`, rows `STRIDE` apart, the block starting at `start`:
/// every index is in range, which `MASK` shows to the compiler.
#[allow(clippy::too_many_arguments)] // A block in two images.
#[inline(always)]
fn cdef_block_rows<
    const W: usize,
    const STRIDE: usize,
    const MASK: usize,
    const LEN: usize,
    const PRI: bool,
    const SEC: bool,
    const EXACT_OUT: bool,
    F: Sample,
    S: Sample,
>(
    block: &[F; LEN],
    start: usize,
    dir: usize,
    taps: [&CdefTaps; 2],
    out: &mut [S],
    x0: usize,
    stride: usize,
    h: usize,
) {
    // The shift, at most 6 for samples of 8 bits, does not need its check in the loop.
    let in_range = |adj: u32| adj & (8 * size_of::<F>() as u32 - 1);
    let [pri, sec] = taps.map(|t| (F::from_u16(t.strength), in_range(t.adj), t.weights));
    let offset = |d: usize, k: usize| {
        let [oy, ox] = CDEF_DIRECTIONS[d & 7][k];
        oy * STRIDE as isize + ox
    };
    let offsets = [0, 1].map(|k| [offset(dir, k), offset(dir + 6, k), offset(dir + 2, k)]);
    let rows = CDEF_LANES / W;
    assert!(x0 + W <= stride);
    enum OutRows<'a, S> {
        Exact(std::slice::ChunksExactMut<'a, S>),
        Var(std::slice::ChunksMut<'a, S>),
    }
    let mut out_rows = if EXACT_OUT {
        OutRows::Exact(out[..h * stride].chunks_exact_mut(stride))
    } else {
        OutRows::Var(out.chunks_mut(stride))
    };
    let mut row_start = start;
    for _ in (0..h).step_by(rows) {
        let load = |off: isize| {
            let mut lanes = [F::ZERO; CDEF_LANES];
            for (k, lanes) in lanes.as_chunks_mut::<W>().0.iter_mut().enumerate() {
                let at = (row_start + k * STRIDE).wrapping_add_signed(off);
                *lanes = *block[at & MASK..]
                    .first_chunk()
                    .expect("a row of the block");
            }
            lanes
        };
        let v = load(0);
        // What the taps add and take away: at most 12 × 15 + 12 × 4 for samples of 8 bits, so
        // these sums fit in the type of the samples.
        let (mut more, mut less) = ([F::ZERO; CDEF_LANES], [F::ZERO; CDEF_LANES]);
        let (mut max, mut min) = (v, v);
        if PRI && !SEC {
            // Sum the two symmetric primary taps at distance `k` before multiplying by `weight`,
            // halving NEON `mul`/`mla` count (2 × 15 = 30 <= 255 for u8, 2 × 240 <= 65535 for u16).
            let (strength, adj, weights) = pri;
            for (k, offsets) in offsets.iter().enumerate() {
                let weight = F::from_i16(weights[k]);
                let off = offsets[0];
                let (mut m, mut l) = ([F::ZERO; CDEF_LANES], [F::ZERO; CDEF_LANES]);
                for p in [load(off), load(-off)] {
                    for j in 0..CDEF_LANES {
                        let up = p[j].saturating_sub(v[j]);
                        let down = v[j].saturating_sub(p[j]);
                        let limit = strength.saturating_sub((up | down) >> adj);
                        m[j] = m[j] + up.min(limit);
                        l[j] = l[j] + down.min(limit);
                    }
                }
                for j in 0..CDEF_LANES {
                    more[j] = more[j] + m[j] * weight;
                    less[j] = less[j] + l[j] * weight;
                }
            }
        } else {
            for (k, offsets) in offsets.iter().enumerate() {
                for (t, off) in offsets.iter().enumerate() {
                    if if t == 0 { !PRI } else { !SEC } {
                        continue;
                    }
                    // Copied out, or the loop below does not vectorize.
                    let (strength, adj, weights) = if t == 0 { pri } else { sec };
                    let weight = F::from_i16(weights[k]);
                    for p in [load(*off), load(-off)] {
                        for j in 0..CDEF_LANES {
                            // constrain(), where one of `up` and `down` is 0.
                            let up = p[j].saturating_sub(v[j]);
                            let down = v[j].saturating_sub(p[j]);
                            let limit = strength.saturating_sub((up | down) >> adj);
                            more[j] = more[j] + up.min(limit) * weight;
                            less[j] = less[j] + down.min(limit) * weight;
                            // With one kind of taps, the result stays in the range of the samples.
                            if PRI && SEC {
                                // UNAVAILABLE is negative in an i16.
                                let available = p[j].to_i16() >= 0;
                                max[j] = max[j].max(if available { p[j] } else { v[j] });
                                min[j] = min[j].min(p[j]);
                            }
                        }
                    }
                }
            }
        }
        let mut filtered = [S::ZERO; CDEF_LANES];
        for j in 0..CDEF_LANES {
            let round = |sum: F| (sum + F::from_i16(8)) >> 4;
            let s = v[j]
                .saturating_add(round(more[j].saturating_sub(less[j])))
                .saturating_sub(round(less[j].saturating_sub(more[j])));
            let s = if PRI && SEC {
                s.max(min[j]).min(max[j])
            } else {
                s
            };
            filtered[j] = S::from_u16(s.to_u16());
        }
        match out_rows {
            OutRows::Exact(ref mut rows) => {
                for row in filtered.as_chunks::<W>().0.iter() {
                    if let Some(out_row) = rows.next() {
                        out_row[x0..][..W].copy_from_slice(row);
                    }
                }
            }
            OutRows::Var(ref mut rows) => {
                for row in filtered.as_chunks::<W>().0.iter() {
                    if let Some(out_row) = rows.next() {
                        out_row[x0..][..W].copy_from_slice(row);
                    }
                }
            }
        }
        row_start += rows * STRIDE;
    }
}

/// Computes CDEF directions (§7.15.2) for all `blocks` of a 64×64 block in `patch`,
/// processing 8 blocks at a time in SOA vector layout for NEON auto-vectorization.
fn cdef_directions_patch<S: Sample>(
    patch: &[S; CDEF_PATCH_LEN],
    first: usize,
    c0: usize,
    blocks: &[(usize, usize)],
    dirs: &mut [(usize, i32); 64],
    coeff_shift: u32,
) {
    let mut chunks = blocks.chunks_exact(8);
    let mut out_idx = 0;
    for chunk in &mut chunks {
        let ats = std::array::from_fn(|b| {
            let (r, c) = chunk[b];
            ((r - first) * 4 + 2) * CDEF_PATCH + (c - c0) * 4 + 2
        });
        let res = cdef_direction_patch_8(patch, ats, coeff_shift);
        dirs[out_idx..out_idx + 8].copy_from_slice(&res);
        out_idx += 8;
    }
    for &(r, c) in chunks.remainder() {
        let at = ((r - first) * 4 + 2) * CDEF_PATCH + (c - c0) * 4 + 2;
        dirs[out_idx] = cdef_direction_patch(patch, at, coeff_shift);
        out_idx += 1;
    }
}

/// 8-block SOA CDEF direction process (§7.15.2) on `patch` (`stride = CDEF_PATCH`).
/// Each lane `0..8` holds one 8×8 block, so every partial-sum addition and weighted
/// square-sum compiles to pure 8-lane NEON (`add.8h`, `smull.4s`/`smlal.4s`, `mla.4s`)
/// with zero scalar multiplies.
#[inline(never)]
fn cdef_direction_patch_8<S: Sample>(
    patch: &[S; CDEF_PATCH_LEN],
    ats: [usize; 8],
    coeff_shift: u32,
) -> [(usize, i32); 8] {
    #[inline(always)]
    fn transpose_8x8_u8(m: [[u8; 8]; 8]) -> [[u8; 8]; 8] {
        let mut t1 = [[0u8; 8]; 8];
        for i in 0..4 {
            let a = m[2 * i];
            let b = m[2 * i + 1];
            t1[2 * i] = [a[0], b[0], a[2], b[2], a[4], b[4], a[6], b[6]];
            t1[2 * i + 1] = [a[1], b[1], a[3], b[3], a[5], b[5], a[7], b[7]];
        }
        let mut t2 = [[0u8; 8]; 8];
        for g in 0..2 {
            let base = g * 4;
            for j in 0..2 {
                let a = t1[base + j];
                let b = t1[base + j + 2];
                t2[base + j] = [a[0], a[1], b[0], b[1], a[4], a[5], b[4], b[5]];
                t2[base + j + 2] = [a[2], a[3], b[2], b[3], a[6], a[7], b[6], b[7]];
            }
        }
        let mut t3 = [[0u8; 8]; 8];
        for j in 0..4 {
            let a = t2[j];
            let b = t2[j + 4];
            t3[j] = [a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]];
            t3[j + 4] = [a[4], a[5], a[6], a[7], b[4], b[5], b[6], b[7]];
        }
        t3
    }
    #[inline(always)]
    fn slanted_cost(p: &[[i16; 8]; 11]) -> [i32; 8] {
        let mut mid = [0i32; 8];
        for row in &p[3..8] {
            for b in 0..8 {
                let x = i32::from(row[b]);
                mid[b] += x * x;
            }
        }
        let mut out = [0i32; 8];
        for b in 0..8 {
            out[b] = mid[b] * 105;
        }
        const SLANT_W: [i32; 3] = [420, 210, 140];
        for k in 0..3 {
            let w = SLANT_W[k];
            let pk = p[k];
            let pm = p[10 - k];
            for b in 0..8 {
                let x = i32::from(pk[b]);
                let y = i32::from(pm[b]);
                out[b] += (x * x + y * y) * w;
            }
        }
        out
    }

    let blocks: [&[S; 7 * CDEF_PATCH + 8]; 8] =
        std::array::from_fn(|b| patch[ats[b]..].first_chunk().expect("8x8 block in patch"));

    let mut p0 = [[0i16; 8]; 15];
    let mut p1 = [[0i16; 8]; 11];
    let mut p2 = [[0i16; 8]; 8];
    let mut p3 = [[0i16; 8]; 11];
    let mut p4 = [[0i16; 8]; 15];
    let mut p5 = [[0i16; 8]; 11];
    let mut p6 = [[0i16; 8]; 8];
    let mut p7 = [[0i16; 8]; 11];

    for i2 in 0..4 {
        let mut r2 = [[0i16; 8]; 8];
        for sub in 0..2 {
            let i = 2 * i2 + sub;
            let row_off = i * CDEF_PATCH;
            let raw: [[u8; 8]; 8] = if size_of::<S>() == 1 {
                std::array::from_fn(|b| {
                    let src: &[S; 8] = blocks[b][row_off..].first_chunk().expect("8 samples");
                    std::array::from_fn(|j| src[j].to_u16() as u8)
                })
            } else {
                std::array::from_fn(|b| {
                    let src: &[S; 8] = blocks[b][row_off..].first_chunk().expect("8 samples");
                    std::array::from_fn(|j| (src[j].to_u16() >> coeff_shift) as u8)
                })
            };
            let raw_t = transpose_8x8_u8(raw);
            let mut r = [[0i16; 8]; 8];
            for j in 0..8 {
                for b in 0..8 {
                    r[j][b] = i16::from(raw_t[j][b]) - 128;
                }
            }
            for j in 0..8 {
                for b in 0..8 {
                    let x = r[j][b];
                    r2[j][b] += x;
                    p0[i + j][b] += x;
                    p4[i + 7 - j][b] += x;
                }
            }
            let mut pair = [[0i16; 8]; 4];
            for k in 0..4 {
                for b in 0..8 {
                    let s = r[2 * k][b] + r[2 * k + 1][b];
                    pair[k][b] = s;
                    p1[i + k][b] += s;
                    p3[i + 3 - k][b] += s;
                }
            }
            for b in 0..8 {
                p2[i][b] = (pair[0][b] + pair[1][b]) + (pair[2][b] + pair[3][b]);
            }
        }
        for j in 0..8 {
            for b in 0..8 {
                let s = r2[j][b];
                p6[j][b] += s;
                p7[i2 + j][b] += s;
                p5[3 - i2 + j][b] += s;
            }
        }
    }

    const DIAG_W: [i32; 7] = [840, 420, 280, 210, 168, 140, 120];
    let mut c2 = [0i32; 8];
    let mut c6 = [0i32; 8];
    for k in 0..8 {
        for b in 0..8 {
            let a = i32::from(p2[k][b]);
            let c = i32::from(p6[k][b]);
            c2[b] += a * a;
            c6[b] += c * c;
        }
    }
    for b in 0..8 {
        c2[b] *= 105;
        c6[b] *= 105;
    }
    let mut c0 = [0i32; 8];
    let mut c4 = [0i32; 8];
    for b in 0..8 {
        let m0 = i32::from(p0[7][b]);
        let m4 = i32::from(p4[7][b]);
        c0[b] = m0 * m0 * 105;
        c4[b] = m4 * m4 * 105;
    }
    for k in 0..7 {
        let w = DIAG_W[k];
        for b in 0..8 {
            let a0 = i32::from(p0[k][b]);
            let b0 = i32::from(p0[14 - k][b]);
            c0[b] += (a0 * a0 + b0 * b0) * w;
            let a4 = i32::from(p4[k][b]);
            let b4 = i32::from(p4[14 - k][b]);
            c4[b] += (a4 * a4 + b4 * b4) * w;
        }
    }
    let cost = [
        c0,
        slanted_cost(&p1),
        c2,
        slanted_cost(&p3),
        c4,
        slanted_cost(&p5),
        c6,
        slanted_cost(&p7),
    ];

    let mut best_cost = [0i32; 8];
    let mut best_dir = [0i32; 8];
    for (d, row) in cost.iter().enumerate() {
        for b in 0..8 {
            let gt = row[b] > best_cost[b];
            best_cost[b] = if gt { row[b] } else { best_cost[b] };
            best_dir[b] = if gt { d as i32 } else { best_dir[b] };
        }
    }
    std::array::from_fn(|b| {
        let y_dir = best_dir[b] as usize;
        (y_dir, (best_cost[b] - cost[(y_dir + 4) & 7][b]) >> 10)
    })
}

/// Single-block CDEF direction (§7.15.2) on `patch` (`stride = CDEF_PATCH`), used for tail blocks.
#[inline(never)]
fn cdef_direction_patch<S: Sample>(
    patch: &[S; CDEF_PATCH_LEN],
    at: usize,
    coeff_shift: u32,
) -> (usize, i32) {
    let block: &[S; 7 * CDEF_PATCH + 8] = patch[at..].first_chunk().expect("8x8 block in patch");
    cdef_direction(block, CDEF_PATCH, coeff_shift)
}

/// The CDEF direction process (§7.15.2): `yDir` and `var`. One direction at a time, its partial
/// sums split in two halves of 8 lanes, so that they stay in registers.
fn cdef_direction<S: Sample>(data: &[S], stride: usize, coeff_shift: u32) -> (usize, i32) {
    type Half = [i16; 8];
    #[inline(always)]
    fn add<const N: usize>(lo: &mut Half, hi: &mut Half, at: usize, v: [i16; N]) {
        for k in 0..8 {
            if k >= at && k < at + N {
                lo[k] += v[k - at];
            }
            if k + 8 < at + N {
                hi[k] += v[k + 8 - at];
            }
        }
    }
    #[inline(always)]
    fn cost(lo: &Half, hi: &Half, last: usize, w: [i32; 8]) -> i32 {
        let mut sum = 0;
        for k in 0..8 {
            let b = if last - k >= 8 { hi[last - k - 8] } else { 0 };
            let a = i32::from(lo[k]);
            sum += (a * a + i32::from(b) * i32::from(b)) * w[k];
        }
        sum
    }
    let straight = |sums: &Half| {
        sums.iter()
            .map(|&s| i32::from(s) * i32::from(s))
            .sum::<i32>()
            * 105
    };
    const DIAGONAL: [i32; 8] = [840, 420, 280, 210, 168, 140, 120, 105];
    const SLANTED: [i32; 8] = [420, 210, 140, 105, 105, 105, 105, 105];
    let mut px = [[0i16; 8]; 8];
    if size_of::<S>() == 1 {
        for (dst, row) in px.iter_mut().zip(data.chunks(stride)) {
            let from: &[S; 8] = row.first_chunk().expect("8 samples");
            for j in 0..8 {
                dst[j] = from[j].to_i16() - 128;
            }
        }
    } else {
        for (dst, row) in px.iter_mut().zip(data.chunks(stride)) {
            let from: &[S; 8] = row.first_chunk().expect("8 samples");
            for j in 0..8 {
                dst[j] = (from[j].to_i16() >> coeff_shift) - 128;
            }
        }
    }
    let sum2 = |a: &Half, b: &Half| -> Half { std::array::from_fn(|j| a[j] + b[j]) };
    let rows2 = [
        sum2(&px[0], &px[1]),
        sum2(&px[2], &px[3]),
        sum2(&px[4], &px[5]),
        sum2(&px[6], &px[7]),
    ];
    let pairs: [[i16; 4]; 8] =
        std::array::from_fn(|i| std::array::from_fn(|j| px[i][2 * j] + px[i][2 * j + 1]));
    let mut cost_of = [0i32; 8];
    let (mut lo, mut hi) = ([0; 8], [0; 8]);
    for (i, row) in px.iter().enumerate() {
        add(&mut lo, &mut hi, i, *row);
    }
    cost_of[0] = cost(&lo, &hi, 14, DIAGONAL);
    let (mut lo, mut hi) = ([0; 8], [0; 8]);
    for (i, p) in pairs.iter().enumerate() {
        add(&mut lo, &mut hi, i, *p);
    }
    cost_of[1] = cost(&lo, &hi, 10, SLANTED);
    let row_sums: Half = std::array::from_fn(|i| pairs[i].iter().sum());
    cost_of[2] = straight(&row_sums);
    let (mut lo, mut hi) = ([0; 8], [0; 8]);
    for (i, p) in pairs.iter().enumerate() {
        add(&mut lo, &mut hi, i, [p[3], p[2], p[1], p[0]]);
    }
    cost_of[3] = cost(&lo, &hi, 10, SLANTED);
    let (mut lo, mut hi) = ([0; 8], [0; 8]);
    for (i, row) in px.iter().enumerate() {
        add(
            &mut lo,
            &mut hi,
            i,
            std::array::from_fn::<i16, 8, _>(|j| row[7 - j]),
        );
    }
    cost_of[4] = cost(&lo, &hi, 14, DIAGONAL);
    let (mut lo, mut hi) = ([0; 8], [0; 8]);
    for (i, r) in rows2.iter().enumerate() {
        add(&mut lo, &mut hi, 3 - i, *r);
    }
    cost_of[5] = cost(&lo, &hi, 10, SLANTED);
    let columns = sum2(&sum2(&rows2[0], &rows2[1]), &sum2(&rows2[2], &rows2[3]));
    cost_of[6] = straight(&columns);
    let (mut lo, mut hi) = ([0; 8], [0; 8]);
    for (i, r) in rows2.iter().enumerate() {
        add(&mut lo, &mut hi, i, *r);
    }
    cost_of[7] = cost(&lo, &hi, 10, SLANTED);
    let (mut best_cost, mut y_dir) = (0, 0);
    for (i, &c) in cost_of.iter().enumerate() {
        if c > best_cost {
            best_cost = c;
            y_dir = i;
        }
    }
    (y_dir, (best_cost - cost_of[(y_dir + 4) & 7]) >> 10)
}

/// The most rows in a stripe.
const STRIPE: usize = 64;
/// Rows and columns of source samples around a region that the restoration filters read.
const LR_PAD: usize = 3;

/// One stripe: what the get source sample process (§7.17.6) reads from, filtered in place.
struct Source<'a, S: Sample = u16> {
    /// The 2 deblocked rows on each side of the stripe, from the top; None outside the plane.
    above: Option<[&'a [S]; 2]>,
    below: Option<[&'a [S]; 2]>,
    /// The rows of the stripe after CDEF.
    rows: &'a mut [S],
    /// In every row, the samples before the region from before that one was filtered.
    left: [[S; LR_PAD]; STRIPE],
    stride: usize,
    /// Samples in a row of the plane.
    width: usize,
}

impl<S: Sample> Source<'_, S> {
    /// The samples of the `h` rows before column `x`, if they have as many.
    fn columns_before(&self, x: usize, h: usize) -> [[S; LR_PAD]; STRIPE] {
        let mut columns = [[S::ZERO; LR_PAD]; STRIPE];
        if let Some(first) = x.checked_sub(LR_PAD) {
            for (out, row) in columns
                .iter_mut()
                .zip(self.rows.chunks(self.stride))
                .take(h)
            {
                out.copy_from_slice(&row[first..][..LR_PAD]);
            }
        }
        columns
    }

    /// Samples `x - LR_PAD .. x + w + LR_PAD` of row `y - LR_PAD`, the columns clamped to the plane.
    fn padded(&self, y: usize, b: &Region, out: &mut [i16]) {
        let (y, last) = (y as isize - LR_PAD as isize, b.h as isize - 1);
        let (row, left) = match (self.above, self.below) {
            (Some(above), _) if y < 0 => (above[usize::from(y == -1)], None),
            (_, Some(below)) if y > last => (below[usize::from(y > last + 1)], None),
            _ => {
                let y = y.clamp(0, last) as usize;
                (&self.rows[y * self.stride..], Some(&self.left[y]))
            }
        };
        let row = &row[..self.width];
        let (before, out) = out.split_at_mut(LR_PAD);
        let (middle, after) = out.split_at_mut(b.w);
        for (i, out) in before.iter_mut().enumerate() {
            let v = match left {
                Some(left) if b.x >= LR_PAD => left[i],
                _ => row[(b.x + i).saturating_sub(LR_PAD)],
            };
            *out = v.to_i16();
        }
        for (out, v) in middle.iter_mut().zip(&row[b.x..][..b.w]) {
            *out = v.to_i16();
        }
        for (i, out) in after[..LR_PAD].iter_mut().enumerate() {
            *out = row[(b.x + b.w + i).min(row.len() - 1)].to_i16();
        }
    }
}

/// The columns that one restoration unit filters, and the height of the stripe.
struct Region {
    x: usize,
    w: usize,
    h: usize,
}

impl Region {
    /// The width of the rows between two steps of a filter: at least that of the region, and
    /// whole vectors.
    fn lanes(&self) -> usize {
        self.w.next_multiple_of(16)
    }
}

/// Buffers of the restoration filters, kept from one region to the next.
#[derive(Default)]
struct LrScratch {
    /// Source samples of a row.
    row: Vec<i16>,
    /// Horizontally filtered rows of the Wiener filter.
    inter: Vec<i16>,
    /// The passes of the self guided filter, with boxes of 5 and of 3 rows.
    passes: [BoxPass; 2],
}

/// Filters a region of `src` as `unit` says.
fn filter_unit<S: Sample>(
    src: &mut Source<'_, S>,
    unit: &LrUnit,
    b: &Region,
    bit_depth: u32,
    scratch: &mut LrScratch,
) {
    match unit.kind {
        1 => wiener(src, unit, b, bit_depth, scratch),
        2 => self_guided(src, unit, b, bit_depth, scratch),
        _ => {}
    }
}

/// Between the two passes of the Wiener filter, the samples are less this: the sum of two of them
/// then has 16 bits.
const WIENER_MIDDLE: i32 = 1 << 13;

/// The Wiener filter process (§7.17.4), on a region of `src`.
fn wiener<S: Sample>(
    src: &mut Source<'_, S>,
    unit: &LrUnit,
    b: &Region,
    bit_depth: u32,
    scratch: &mut LrScratch,
) {
    // The rounding variables with isCompound equal to 0.
    let (round0, round1) = if bit_depth == 12 { (5, 9) } else { (3, 11) };
    let coefficients = |c: [i32; 3]| [c[0], c[1], c[2], 128 - 2 * (c[0] + c[1] + c[2])];
    let (vfilter, hfilter) = (coefficients(unit.wiener[0]), coefficients(unit.wiener[1]));
    let offset = 1 << (bit_depth + FILTER_BITS - round0 - 1);
    let limit = (1 << (bit_depth + 1 + FILTER_BITS - round0)) - 1;
    let low = (-offset - WIENER_MIDDLE) as i16;
    let high = (limit - offset - WIENER_MIDDLE) as i16;
    let round = (1 << (round0 - 1)) - (WIENER_MIDDLE << round0);
    let split = (bit_depth == 8).then(|| wiener_split(&hfilter)).flatten();
    let w = b.lanes();
    let LrScratch { row, inter, .. } = scratch;
    row.resize(w + 2 * LR_PAD, 0);
    inter.resize((b.h + 2 * LR_PAD) * w, 0);
    for (r, out) in inter.chunks_exact_mut(w).enumerate() {
        src.padded(r, b, row);
        let taps = std::array::from_fn(|t| &row[t..]);
        if let Some(split) = split {
            wiener_row_8bit(taps, &hfilter, split, out);
            continue;
        }
        convolve(taps, &hfilter, out, |s| {
            // At most 28 000 before `WIENER_MIDDLE`, at least -12 000.
            (((s + round) >> round0) as i16).max(low).min(high)
        });
    }
    let max = ((1 << bit_depth) - 1) as i16;
    let round = (1 << (round1 - 1)) + (WIENER_MIDDLE << FILTER_BITS);
    for (r, out) in src.rows.chunks_mut(src.stride).take(b.h).enumerate() {
        convolve(
            std::array::from_fn(|t| &inter[(r + t) * w..]),
            &vfilter,
            &mut out[b.x..][..b.w],
            |s| S::from_i16((((s + round) >> round1) as i16).max(0).min(max)),
        );
    }
}

/// What to add to the sum of the outer taps of `f` in [`wiener_row_8bit()`], if it fits.
fn wiener_split(f: &[i32; 4]) -> Option<i16> {
    let outer = f[..3].iter().map(|f| 2 * f);
    let positive: i32 = outer.clone().filter(|f| *f > 0).sum();
    let negative: i32 = -outer.filter(|f| *f < 0).sum::<i32>();
    // The taps of a stream are below 64 and 45. With the largest sum of the outer ones, the
    // other term cannot pass 16 bits.
    (positive <= 128 && negative <= 128)
        .then(|| (i16::MAX as i32 - 255 * positive).min(1 << 14) as i16)
}

/// The horizontal pass of [`wiener()`] on 8-bit samples, in 16 bits: with the 2 terms of the sum
/// shifted by `split`, which cancels out, only their addition overflows, exactly where the
/// specification clamps the sum.
#[inline(never)]
fn wiener_row_8bit(taps: [&[i16]; 7], f: &[i32; 4], split: i16, out: &mut [i16]) {
    let n = out.len();
    let [a, b, c, d, e, g, h] = taps.map(|t| &t[..n]);
    let f = f.map(|f| f as i16);
    // The rounding, and what brings the lowest sum that is not clamped, -(1 << 14), to the
    // lowest value of 16 bits.
    let base = (4 + (1 << 14) + i32::from(i16::MIN) - i32::from(split)) as i16;
    let pass = |outer: [i16; 7]| {
        let [a, b, c, d, e, g, h] = outer;
        let pair = |v: i16, w: i16, f: i16| (v + w).wrapping_mul(f);
        let sides = pair(a, h, f[0])
            .wrapping_add(pair(b, g, f[1]))
            .wrapping_add(pair(c, e, f[2]));
        let sum = d.wrapping_mul(f[3]).wrapping_add(base);
        (sum.saturating_add(sides.wrapping_add(split)) >> 3) + (4096 - 2048 - WIENER_MIDDLE as i16)
    };
    for i in 0..n {
        out[i] = pass([a[i], b[i], c[i], d[i], e[i], g[i], h[i]]);
    }
}

/// Applies the symmetric filter whose first 4 taps are `f`, each reading from one slice.
#[inline(always)]
fn convolve<T>(taps: [&[i16]; 7], f: &[i32; 4], out: &mut [T], round: impl Fn(i32) -> T) {
    let [a, b, c, d, e, g, h] = taps.map(|t| &t[..out.len()]);
    let f = f.map(|f| f as i16);
    let mul = |v: i16, f: i16| i32::from(v) * i32::from(f);
    let inner = |i: usize| {
        mul(b[i].wrapping_add(g[i]), f[1]) + mul(c[i].wrapping_add(e[i]), f[2]) + mul(d[i], f[3])
    };
    // Chroma never has the outer taps.
    if f[0] == 0 {
        for (i, out) in out.iter_mut().enumerate() {
            *out = round(inner(i));
        }
    } else {
        for (i, out) in out.iter_mut().enumerate() {
            *out = round(mul(a[i].wrapping_add(h[i]), f[0]) + inner(i));
        }
    }
}

/// One pass of the box filter process (§7.17.3), a row at a time: only the rows that the next
/// row of the output reads are kept.
#[derive(Default)]
struct BoxPass {
    /// The sums of the samples and of their squares in 3 or 5 columns, of the last 5 rows.
    sums: Vec<u16>,
    squares: Vec<u32>,
    /// 256 - A, and B, of a row of boxes.
    a: Vec<i16>,
    b: Vec<i32>,
    /// `a` and `b` weighted with their neighbours, of the last rows.
    weighted_a: Vec<i16>,
    weighted_b: Vec<i32>,
    /// A row of the output, less the source samples.
    out: Vec<i16>,
}

/// Row `y` of rows `w` wide, of which `N` are kept.
fn ring<const N: usize, T>(rows: &[T], w: usize, y: usize) -> &[T] {
    &rows[y % N * w..][..w]
}

fn ring_mut<const N: usize, T>(rows: &mut [T], w: usize, y: usize) -> &mut [T] {
    &mut rows[y % N * w..][..w]
}

impl BoxPass {
    /// For an output of `w` samples, in whole vectors.
    fn resize(&mut self, w: usize) {
        // One more column on each side.
        let boxes = w + 16;
        self.sums.resize(5 * boxes, 0);
        self.squares.resize(5 * boxes, 0);
        self.a.resize(boxes, 0);
        self.b.resize(boxes, 0);
        // Two weightings of 3 rows.
        self.weighted_a.resize(6 * w, 0);
        self.weighted_b.resize(6 * w, 0);
        self.out.clear();
        self.out.resize(w, 0);
    }

    /// Adds up row `y` of the source, for boxes `D` samples wide.
    fn add_row<const D: usize>(&mut self, y: usize, row: &[i16]) {
        let w = self.a.len();
        let sums = ring_mut::<5, _>(&mut self.sums, w, y);
        let squares = ring_mut::<5, _>(&mut self.squares, w, y);
        // One more column on each side is for A and B, the other two for the largest box.
        box_sums::<D>(&row[(5 - D) / 2..], sums, squares);
    }

    /// A and B of the boxes of `D` rows from row `y` of the source.
    fn boxes<const D: usize>(&mut self, y: usize, eps: u8, bit_depth: u32) {
        let w = self.a.len();
        box_row::<D>(
            std::array::from_fn(|i| ring::<5, _>(&self.sums, w, y + i)),
            std::array::from_fn(|i| ring::<5, _>(&self.squares, w, y + i)),
            (u32::from(eps), bit_depth - 8),
            &mut self.a,
            &mut self.b,
        );
    }

    /// Weights A and B of row `y` of the boxes: 3 4 3 above and below a sample, 4 4 4 beside it.
    fn weigh_3(&mut self, y: usize) {
        let w = self.out.len();
        let (sides_a, middle_a) = self.weighted_a.split_at_mut(3 * w);
        let (sides_b, middle_b) = self.weighted_b.split_at_mut(3 * w);
        let (sides, middle) = (
            ring_mut::<3, _>(sides_a, w, y),
            ring_mut::<3, _>(middle_a, w, y),
        );
        weigh_3(&self.a, sides, middle);
        let (sides, middle) = (
            ring_mut::<3, _>(sides_b, w, y),
            ring_mut::<3, _>(middle_b, w, y),
        );
        weigh_3(&self.b, sides, middle);
    }

    /// Weights A and B of row `2 * y` of the boxes: 5 6 5.
    fn weigh_5(&mut self, y: usize) {
        let w = self.out.len();
        weigh_5(&self.a, ring_mut::<2, _>(&mut self.weighted_a, w, y));
        weigh_5(&self.b, ring_mut::<2, _>(&mut self.weighted_b, w, y));
    }

    /// Row `y` of the output of the pass with boxes of 3 rows.
    fn blend_3<S: Sample>(&mut self, y: usize, src: &[S]) {
        let w = self.out.len();
        let (sides_a, middle_a) = self.weighted_a.split_at(3 * w);
        let (sides_b, middle_b) = self.weighted_b.split_at(3 * w);
        let a = [
            ring::<3, _>(sides_a, w, y),
            ring::<3, _>(middle_a, w, y + 1),
            ring::<3, _>(sides_a, w, y + 2),
        ];
        let b = [
            ring::<3, _>(sides_b, w, y),
            ring::<3, _>(middle_b, w, y + 1),
            ring::<3, _>(sides_b, w, y + 2),
        ];
        blend(src, a, b, &mut self.out);
    }

    /// Row `y` of the output of the pass with boxes of 5 rows, which only has every other row
    /// of them.
    fn blend_5<S: Sample>(&mut self, y: usize, src: &[S]) {
        let w = self.out.len();
        let a = |y: usize| ring::<2, _>(&self.weighted_a, w, y);
        let b = |y: usize| ring::<2, _>(&self.weighted_b, w, y);
        let above = y / 2;
        if y % 2 == 0 {
            let (a, b) = ([a(above), a(above + 1)], [b(above), b(above + 1)]);
            blend(src, a, b, &mut self.out);
        } else {
            blend(src, [a(above + 1)], [b(above + 1)], &mut self.out);
        }
    }
}

/// The self guided filter process (§7.17.2), on a region of `src`.
fn self_guided<S: Sample>(
    src: &mut Source<'_, S>,
    unit: &LrUnit,
    b: &Region,
    bit_depth: u32,
    scratch: &mut LrScratch,
) {
    let [r5, eps5, r3, eps3] = SGR_PARAMS[usize::from(unit.sgr_set)];
    let [w0, w1] = unit.sgr_xqd;
    let weights = [w0, (1 << SGRPROJ_PRJ_BITS) - w0 - w1].map(|w| w as i16);
    let max = ((1 << bit_depth) - 1) as i16;
    let LrScratch {
        row,
        passes: [five, three],
        ..
    } = scratch;
    let w = b.lanes();
    row.resize(w + 16 + 4, 0);
    five.resize(w);
    three.resize(w);
    // Row `i` of the boxes is centred on row `i - 1` of the region, `i + 2` of the padded source.
    for i in 0..b.h + 2 {
        for y in if i == 0 { 0..5 } else { i + 4..i + 5 } {
            src.padded(y, b, row);
            if r5 != 0 {
                five.add_row::<5>(y, row);
            }
            if r3 != 0 {
                three.add_row::<3>(y, row);
            }
        }
        if r5 != 0 && i % 2 == 0 {
            five.boxes::<5>(i, eps5, bit_depth);
            five.weigh_5(i / 2);
        }
        if r3 != 0 {
            three.boxes::<3>(i + 1, eps3, bit_depth);
            three.weigh_3(i);
        }
        let Some(y) = i.checked_sub(2) else { continue };
        // The rows below `y` that the next steps read are not filtered yet.
        let samples = &mut src.rows[y * src.stride + b.x..][..b.w];
        if r5 != 0 {
            five.blend_5(y, samples);
        }
        if r3 != 0 {
            three.blend_3(y, samples);
        }
        add_guided([&five.out, &three.out], weights, max, samples);
    }
}

/// The sums of `D` samples in a row from each, and of their squares.
#[inline(never)]
fn box_sums<const D: usize>(row: &[i16], sums: &mut [u16], squares: &mut [u32]) {
    let n = sums.len();
    let columns: [&[i16]; D] = std::array::from_fn(|i| &row[i..][..n]);
    let squares = &mut squares[..n];
    for x in 0..n {
        let (mut sum, mut square) = (0u16, 0u32);
        for column in &columns {
            let v = column[x] as u16;
            sum = sum.wrapping_add(v);
            square = square.wrapping_add(u32::from(v) * u32::from(v));
        }
        sums[x] = sum;
        squares[x] = square;
    }
}

/// 256 - A and B of a row of boxes, from the sums of their `D` rows.
#[inline(never)]
fn box_row<const D: usize>(
    sums: [&[u16]; D],
    squares: [&[u32]; D],
    (eps, bd_shift): (u32, u32),
    a: &mut [i16],
    b: &mut [i32],
) {
    let w = a.len();
    let (sums, squares) = (sums.map(|s| &s[..w]), squares.map(|s| &s[..w]));
    let b = &mut b[..w];
    let n = (D * D) as u32;
    let n2e = n * n * eps;
    let s = ((1 << SGRPROJ_MTABLE_BITS) + n2e / 2) / n2e;
    let one_over_n = ((1 << SGRPROJ_RECIP_BITS) + n / 2) / n;
    for x in 0..w {
        let (mut total, mut square) = (0u32, 0u32);
        for i in 0..D {
            total += u32::from(sums[i][x]);
            square = square.wrapping_add(squares[i][x]);
        }
        let d = round2_u32(total, bd_shift);
        let p = (round2_u32(square, 2 * bd_shift) * n).saturating_sub(d * d);
        let z = round2_u32(p.wrapping_mul(s), SGRPROJ_MTABLE_BITS) as i32;
        let inverse = one_over_z_plus_1(z);
        a[x] = inverse as i16;
        b[x] = round2_u32(inverse as u32 * total * one_over_n, SGRPROJ_RECIP_BITS) as i32;
    }
}

/// 256 less the value that the specification finds in the table for `z`, 0 from 255 on. Unlike a
/// table, a division has vector instructions; a test compares all the values.
#[inline(always)]
fn one_over_z_plus_1(z: i32) -> i32 {
    let v = (256.0 / (z as f32 + 257.0 / 256.0) + 255.0 / 512.0) as i32;
    if z < 255 { v } else { 0 }
}

/// A row of A or B weighted with its neighbours: 3 4 3 for `sides`, 4 4 4 for `middle`.
#[inline(always)]
fn weigh_3<T: Weigh>(v: &[T], sides: &mut [T], middle: &mut [T]) {
    let n = sides.len();
    let (left, centre, right) = (&v[..n], &v[1..][..n], &v[2..][..n]);
    let middle = &mut middle[..n];
    for x in 0..n {
        let (outer, all) = (left[x] + right[x], left[x] + right[x] + centre[x]);
        let all = all + all + all + all;
        middle[x] = all;
        sides[x] = all - outer;
    }
}

/// A row of A or B weighted with its neighbours: 5 6 5.
#[inline(always)]
fn weigh_5<T: Weigh>(v: &[T], out: &mut [T]) {
    let n = out.len();
    let (left, centre, right) = (&v[..n], &v[1..][..n], &v[2..][..n]);
    for x in 0..n {
        let all = left[x] + right[x] + centre[x];
        let four = all + all + all + all;
        out[x] = four + all + centre[x];
    }
}

/// A or B.
trait Weigh: Copy + std::ops::Add<Output = Self> + std::ops::Sub<Output = Self> {}
impl Weigh for i16 {}
impl Weigh for i32 {}

/// The output of a pass less the source samples, from the `N` weighted rows of 256 - A and B
/// around them. A single row has half the weight of several.
#[inline(never)]
fn blend<const N: usize, S: Sample>(src: &[S], a: [&[i16]; N], b: [&[i32]; N], out: &mut [i16]) {
    let n = src.len();
    let (out, a, b) = (&mut out[..n], a.map(|a| &a[..n]), b.map(|b| &b[..n]));
    let shift = SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS - u32::from(N == 1);
    for x in 0..n {
        let (mut weight, mut total) = (0i16, 0i32);
        for i in 0..N {
            weight += a[i][x];
            total += b[i][x];
        }
        let v = total - i32::from(weight) * i32::from(src[x].to_i16());
        // Far below 16 bits: A is near 256 where a sample is far from the mean of its box.
        out[x] = ((v + (1 << (shift - 1))) >> shift) as i16;
    }
}

/// Adds the outputs of the two passes to the source samples.
#[inline(never)]
fn add_guided<S: Sample>(passes: [&[i16]; 2], weights: [i16; 2], max: i16, samples: &mut [S]) {
    const BITS: u32 = SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS;
    let [five, three] = passes.map(|p| &p[..samples.len()]);
    let [w5, w3] = weights.map(i32::from);
    for (x, sample) in samples.iter_mut().enumerate() {
        let v = i32::from(five[x]) * w5 + i32::from(three[x]) * w3;
        let v = ((v + (1 << (BITS - 1))) >> BITS) as i16;
        *sample = S::from_i16((sample.to_i16() + v).max(0).min(max));
    }
}

fn round2_u32(x: u32, n: u32) -> u32 {
    (x + ((1 << n) >> 1)) >> n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_chroma_edges_require_two_active_uniform_levels() {
        let levels = Some([8, 8, 4, 12]);
        let active = [8, 8, 4, 12];
        assert!(filter_planes(3, active, levels).eq([0..1, 1..3]));
        assert!(filter_planes(3, active, None).eq([0..1, 1..2, 2..3]));
        assert!(filter_planes(3, active, Some([8, 8, 0, 12])).eq([0..1, 1..2, 2..3]));
        assert!(filter_planes(3, [8, 8, 0, 12], levels).eq([0..1, 2..3]));
        assert!(filter_planes(3, [8, 8, 4, 0], levels).eq([0..1, 1..2]));
        assert!(filter_planes(1, active, levels).eq(std::iter::once(0..1)));
    }

    #[test]
    fn paired_vertical_chroma_matches_separate_planes() {
        let table = Limits::<u8>::table(0, 8);
        let limits = [&table[3], &table[27]];
        let mut edges = [[0; UNITS]; 4];
        for (i, row) in edges.iter_mut().enumerate() {
            row[2] = [2, 1, 0, 2][i];
            row[4] = [1, 2, 2, 0][i];
        }
        let bits = (1 << 2) | (1 << 4);
        let mut planes: [[u8; 24 * LINES]; 2] = std::array::from_fn(|p| {
            std::array::from_fn(|i| (40 + 10 * p + i / 24 + (i % 24 / 8) * (2 + 5 * p)) as u8)
        });
        let mut expected = planes;
        for (data, limit) in expected.iter_mut().zip(limits) {
            vertical_groups::<3, 6, 8, u8>(
                data,
                (0, 0, 24),
                (bits, &edges, GroupLimits::Uniform(limit), 8),
            );
        }
        assert_ne!(expected[0], planes[0]);
        assert_ne!(expected[1], planes[1]);
        let [mut u, mut v] = planes.each_mut().map(|data| Band {
            data,
            first: 0,
            stride: 24,
        });
        assert!(!vertical_chroma(
            &mut u,
            &mut v,
            (0, 4),
            bits,
            &edges,
            limits
        ));
        assert!(vertical_chroma(
            &mut u,
            &mut v,
            (0, 0),
            bits,
            &edges,
            limits
        ));
        assert_eq!(planes, expected);
    }

    #[test]
    fn square_transpose_swaps_rows_and_columns() {
        let rows = std::array::from_fn(|i| std::array::from_fn(|j| (16 * i + j) as u8));
        let columns = transpose_square(&rows);
        for (j, column) in columns.iter().enumerate() {
            for (i, sample) in column.iter().enumerate() {
                assert_eq!(*sample, rows[i][j]);
            }
        }
        assert_eq!(transpose_square(&columns), rows);
    }

    /// `cdef_direction()` against the loops of §7.15.2, on random, flat and checkerboard blocks
    /// of 8, 10 and 12 bits.
    #[test]
    fn cdef_direction_matches_the_spec() {
        const DIV_TABLE: [i32; 9] = [0, 840, 420, 280, 210, 168, 140, 120, 105];
        let spec = |data: &[u16], stride: usize, shift: u32| {
            let mut partial = [[0i32; 15]; 8];
            for i in 0..8 {
                for j in 0..8 {
                    let x = i32::from(data[i * stride + j] >> shift) - 128;
                    partial[0][i + j] += x;
                    partial[1][i + j / 2] += x;
                    partial[2][i] += x;
                    partial[3][3 + i - j / 2] += x;
                    partial[4][7 + i - j] += x;
                    partial[5][3 - i / 2 + j] += x;
                    partial[6][j] += x;
                    partial[7][i / 2 + j] += x;
                }
            }
            let mut cost = [0i32; 8];
            for d in [2, 6] {
                cost[d] = partial[d][..8].iter().map(|v| v * v).sum::<i32>() * DIV_TABLE[8];
            }
            for d in [0, 4] {
                for i in 0..7 {
                    let (a, b) = (partial[d][i], partial[d][14 - i]);
                    cost[d] += (a * a + b * b) * DIV_TABLE[i + 1];
                }
                cost[d] += partial[d][7] * partial[d][7] * DIV_TABLE[8];
            }
            for d in [1, 3, 5, 7] {
                cost[d] = partial[d][3..8].iter().map(|v| v * v).sum::<i32>() * DIV_TABLE[8];
                for j in 0..3 {
                    let (a, b) = (partial[d][j], partial[d][10 - j]);
                    cost[d] += (a * a + b * b) * DIV_TABLE[2 * j + 2];
                }
            }
            let (mut best, mut dir) = (0, 0);
            for (d, &c) in cost.iter().enumerate() {
                if c > best {
                    (best, dir) = (c, d);
                }
            }
            (dir, (best - cost[(dir + 4) & 7]) >> 10)
        };
        let mut seed = 1u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed >> 8
        };
        for case in 0..30_000 {
            let shift = [0, 2, 4][case % 3];
            let max = (256 << shift) - 1;
            let data: Vec<u16> = (0..8 * 11)
                .map(|i| match case % 5 {
                    0 => max * ((i % 11 + i / 11) % 2) as u16,
                    1 => max * (next() % 2) as u16,
                    2 => [0, max][case / 5 % 2],
                    _ => (next() % (u32::from(max) + 1)) as u16,
                })
                .collect();
            assert_eq!(
                cdef_direction(&data, 11, shift),
                spec(&data, 11, shift),
                "case {case}"
            );
            if shift == 0 {
                let bytes: Vec<u8> = data.iter().map(|&v| v as u8).collect();
                assert_eq!(
                    cdef_direction(&bytes, 11, 0),
                    spec(&data, 11, 0),
                    "case {case}"
                );
            }
        }
    }

    /// Two rows of transforms: the filter has the size of the smallest side.
    #[test]
    fn edges_have_the_smallest_size_of_their_sides() {
        let above = [0x33, 0x33, 0x33, 0x33, 0, 0, 0x11, 0x11];
        let below = [0x33, 0x33, 0x33, 0x33, 0x31, 0x31, 0x30, 0x30];
        let find = |pass, plane, row| {
            let edges = TransformEdges {
                sizes: &[above, below].concat(),
                stride: 8,
                first: (3, 0),
                sub: (0, 0),
                pass,
                plane,
            };
            let found = edges.find(row, 0, 8, 5);
            assert!(found.iter().all(|&edge| edge == 0 || edge >> 2 == 5));
            found[..8].iter().map(|edge| edge & 3).collect::<Vec<_>>()
        };
        assert_eq!(find(0, 0, 3), [0, 0, 0, 0, 1, 1, 1, 0]);
        assert_eq!(find(0, 0, 4), [0, 0, 0, 0, 2, 0, 1, 1]);
        assert_eq!(find(1, 0, 4), [3, 3, 3, 3, 1, 1, 2, 2]);
        assert_eq!(find(1, 1, 4), [2, 2, 2, 2, 1, 1, 2, 2]);
    }

    /// Full runs borrow the size map. They must match the padded path, including
    /// the transform just before the run and the last row of the map.
    #[test]
    fn full_edge_runs_match_short_runs() {
        let stride = 2 * UNITS;
        let mut random = lcg(42);
        let sizes: Vec<_> = (0..2 * stride)
            .map(|_| EDGE_SIZES[random() as usize % EDGE_SIZES.len()])
            .collect();
        for pass in 0..=1 {
            let edges = TransformEdges {
                sizes: &sizes,
                stride,
                first: (0, 0),
                sub: (0, 0),
                pass,
                plane: 0,
            };
            for col in [0, UNITS] {
                let whole = edges.find(1, col, UNITS, 17);
                for i in [0, UNITS / 2] {
                    let part = edges.find(1, col + i, UNITS / 2, 17);
                    assert_eq!(&whole[i..i + UNITS / 2], &part[..UNITS / 2]);
                    assert_eq!(&part[UNITS / 2..], &[0; UNITS / 2]);
                }
            }
        }
    }

    /// Random numbers for the tests.
    fn lcg(mut seed: u32) -> impl FnMut() -> u32 {
        move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed >> 16
        }
    }

    /// Every edge is in exactly one group, of the largest size of its lines, and groups have
    /// no other edges.
    #[test]
    fn groups_cover_every_edge_once() {
        let mut random = lcg(7);
        for (pass, (sx, sy)) in [
            (0, (0, 0)),
            (1, (0, 0)),
            (0, (1, 1)),
            (1, (1, 1)),
            (0, (1, 0)),
            (1, (1, 0)),
        ] {
            // More than `UNITS` columns, and rows that do not fill a group.
            let (rows, cols) = (4..35, 8..181);
            let (dx, dy) = (1 << sx, 1 << sy);
            let mut want = std::collections::HashMap::new();
            for row in rows.clone().step_by(dy) {
                for col in cols.clone().step_by(dx) {
                    let edge = (random() % 64) as u8;
                    // Mostly no edge, as in pictures.
                    let edge = if random() % 3 == 0 { edge } else { 0 };
                    want.insert((row, col), edge);
                }
            }
            let find = |row, col, units| {
                std::array::from_fn(|i| {
                    if i < units {
                        want[&(row, col + i * dx)]
                    } else {
                        0
                    }
                })
            };
            let mut seen = std::collections::HashMap::new();
            for_each_group(
                pass,
                rows.clone(),
                cols.clone(),
                (sx, sy),
                find,
                |row, col, (size, bits), edges| {
                    assert_ne!(bits, 0);
                    for bit in (0..64).filter(|b| bits >> b & 1 != 0) {
                        let units: Vec<(usize, usize, u8)> = if pass == 0 {
                            (0..4)
                                .map(|k| (row + k * dy, col + bit * dx, edges[k][bit]))
                                .collect()
                        } else {
                            (0..4)
                                .map(|k| (row, col + (4 * bit + k) * dx, edges[0][4 * bit + k]))
                                .collect()
                        };
                        assert_eq!(units.iter().map(|u| u.2 & 3).max(), Some(size));
                        for (row, col, edge) in units {
                            if edge & 3 != 0 {
                                assert_eq!(want.get(&(row, col)), Some(&edge));
                                assert!(seen.insert((row, col), edge).is_none());
                            }
                        }
                    }
                },
            );
            want.retain(|_, edge| *edge & 3 != 0);
            assert_eq!(seen, want, "pass {pass}");
        }
    }

    /// The sample filtering process (§7.14.6) on one line across an edge: `p[i]` and `q[i]`
    /// are the samples at distance `i` of it, `taps` is the filter size: 4, 6, 8 or 14. Returns
    /// which filter changed the line: none, narrow without or with high edge variance, or
    /// the wide one of 6, 8 or 14 taps.
    fn spec_line(
        p: &mut [i32; 7],
        q: &mut [i32; 7],
        taps: usize,
        lvl: i32,
        sharpness: i32,
        bit_depth: u32,
    ) -> usize {
        let shift = match sharpness {
            0 => 0,
            1..=4 => 1,
            _ => 2,
        };
        let limit = if sharpness > 0 {
            (lvl >> shift).clamp(1, 9 - sharpness)
        } else {
            (lvl >> shift).max(1)
        };
        let s = bit_depth - 8;
        let blimit = (2 * (lvl + 2) + limit) << s;
        let (limit, thresh, one) = (limit << s, (lvl >> 4) << s, 1 << s);
        let d = |a: i32, b: i32| (a - b).abs();
        let hev = d(p[1], p[0]) > thresh || d(q[1], q[0]) > thresh;
        let far = match taps {
            4 => 1,
            6 => 2,
            _ => 3,
        };
        let filter = d(p[0], q[0]) * 2 + d(p[1], q[1]) / 2 <= blimit
            && (0..far).all(|i| d(p[i + 1], p[i]) <= limit && d(q[i + 1], q[i]) <= limit);
        let flat = taps > 4 && (1..=far).all(|i| d(p[i], p[0]) <= one && d(q[i], q[0]) <= one);
        let flat2 = taps == 14 && (4..7).all(|i| d(p[i], p[0]) <= one && d(q[i], q[0]) <= one);
        if !filter {
            return 0;
        }
        if !flat {
            let half = 0x80 << s;
            let c = |x: i32| x.clamp(-(1 << (bit_depth - 1)), (1 << (bit_depth - 1)) - 1);
            let (ps1, ps0, qs0, qs1) = (p[1] - half, p[0] - half, q[0] - half, q[1] - half);
            let f = if hev { c(ps1 - qs1) } else { 0 };
            let f = c(f + 3 * (qs0 - ps0));
            let (f1, f2) = (c(f + 4) >> 3, c(f + 3) >> 3);
            q[0] = c(qs0 - f1) + half;
            p[0] = c(ps0 + f2) + half;
            if !hev {
                let f = (f1 + 1) >> 1;
                q[1] = c(qs1 - f) + half;
                p[1] = c(ps1 + f) + half;
            }
            return 1 + usize::from(hev);
        }
        let (n, n2, log2) = match taps {
            6 => (2, 1, 3),
            14 if flat2 => (6, 1, 4),
            _ => (3, 0, 3),
        };
        let f = |i: i32| {
            if i < 0 {
                p[(-i - 1) as usize]
            } else {
                q[i as usize]
            }
        };
        let out: Vec<i32> = (-n..n)
            .map(|i| {
                let t: i32 = (-n..=n)
                    .map(|j| f((i + j).clamp(-(n + 1), n)) * if j.abs() <= n2 { 2 } else { 1 })
                    .sum();
                (t + (1 << (log2 - 1))) >> log2
            })
            .collect();
        for (i, v) in (-n..n).zip(out) {
            if i < 0 {
                p[(-i - 1) as usize] = v;
            } else {
                q[i as usize] = v;
            }
        }
        match n {
            2 => 3,
            3 => 4,
            _ => 5,
        }
    }

    /// The taps of the filters of size `size`.
    fn taps(size: u8, plane: usize) -> usize {
        match (size, plane) {
            (1, _) => 4,
            (_, 1..) => 6,
            (2, _) => 8,
            _ => 14,
        }
    }

    /// [`filter_group`] through [`group_lanes`] against [`spec_line`], on 4 units of random
    /// sizes up to `max` and levels: returns the filters seen.
    fn check_group<const H: usize, const L: usize, S: Sample>(
        random: &mut impl FnMut() -> u32,
        max: u8,
        plane: usize,
        bit_depth: u32,
    ) -> [bool; 6] {
        let sharpness = (random() % 8) as u8;
        let table = Limits::<S>::table(sharpness, bit_depth);
        let same = random() % 2 == 0;
        let lvl = 1 + random() % 63;
        let edges: [u8; 4] = std::array::from_fn(|_| {
            let lvl = if same { lvl } else { 1 + random() % 63 };
            (lvl << 2) as u8 | (random() % (u32::from(max) + 1)) as u8
        });
        // From flat sides to noise, and near the extremes, where sums saturate.
        let top = (1 << bit_depth) - 1;
        let noise = [1, 2, 4, 16, 256][(random() % 5) as usize] << (bit_depth - 8);
        let base = random() % (top + 1);
        let step = (random() % 24) << (bit_depth - 8);
        let mut v: [Lines<S>; L] = std::array::from_fn(|i| {
            std::array::from_fn(|_| {
                let base = if i < H { base } else { base + step };
                S::from_u16((base + random() % noise).min(top) as u16)
            })
        });
        let before = v;
        let mut mixed = None;
        let limits = if same {
            GroupLimits::Uniform(&table[lvl as usize])
        } else {
            GroupLimits::PerEdge(&table)
        };
        let (sizes, limits) = group_lanes(edges, limits, &mut mixed);
        let changed = filter_group::<H, L, S>(&mut v, limits, sizes, bit_depth);
        let mut seen = [false; 6];
        let mut want = before;
        for k in 0..LINES {
            let edge = edges[k / 4];
            let sample = |i: usize| want.get(i).map_or(0, |v| i32::from(v[k].to_u16()));
            let mut p = std::array::from_fn(|i| if i < H { sample(H - 1 - i) } else { 0 });
            let mut q = std::array::from_fn(|i| sample(H + i));
            if edge & 3 == 0 {
                continue;
            }
            let lvl = i32::from(edge >> 2);
            let tap = taps(edge & 3, plane);
            seen[spec_line(&mut p, &mut q, tap, lvl, sharpness.into(), bit_depth)] = true;
            for i in 0..H {
                want[H - 1 - i][k] = S::from_u16(p[i] as u16);
                want[H + i][k] = S::from_u16(q[i] as u16);
            }
        }
        assert!(v == want, "edges {edges:?} sharpness {sharpness}");
        assert!(changed || v == before);
        seen
    }

    /// The filters of each size, with the sizes and levels of their lines, give the samples
    /// of the specification.
    #[test]
    fn filters_match_the_specification() {
        let mut random = lcg(1);
        let mut seen = [false; 6];
        for _ in 0..3000 {
            let mut found = [
                check_group::<2, 4, u8>(&mut random, 1, 0, 8),
                check_group::<3, 6, u8>(&mut random, 2, 1, 8),
                check_group::<4, 8, u8>(&mut random, 2, 0, 8),
                check_group::<7, 14, u8>(&mut random, 3, 0, 8),
            ]
            .to_vec();
            for bit_depth in [8, 10, 12] {
                found.extend([
                    check_group::<2, 4, u16>(&mut random, 1, 0, bit_depth),
                    check_group::<3, 6, u16>(&mut random, 2, 2, bit_depth),
                    check_group::<4, 8, u16>(&mut random, 2, 0, bit_depth),
                    check_group::<7, 14, u16>(&mut random, 3, 0, bit_depth),
                ]);
            }
            for found in found {
                seen = std::array::from_fn(|i| seen[i] | found[i]);
            }
        }
        assert_eq!(seen, [true; 6]);
    }

    #[test]
    fn constant_lines_need_no_filtering() {
        fn check<const H: usize, const L: usize>(size: u8) {
            let limits = Limits::<u8>::table(0, 8);
            let line = std::array::from_fn(|k| (17 * k) as u8);
            let mut v = [line; L];
            let sizes = [size; LINES];
            assert!(!filter_group::<H, L, u8>(&mut v, &limits[63], &sizes, 8));
            assert_eq!(v, [line; L]);

            // Equal endpoints alone do not suffice. One nonconstant line must
            // still be filtered, even if the other 15 lines stay unchanged.
            v[H][0] = 4;
            let before = v;
            assert!(filter_group::<H, L, u8>(&mut v, &limits[63], &sizes, 8));
            assert_ne!(v, before);
        }
        check::<3, 6>(2);
        check::<7, 14>(3);
        let limits = Limits::<u16>::table(0, 10);
        let line = std::array::from_fn(|k| (61 * k) as u16);
        let mut v = [line; 14];
        assert!(!filter_group::<7, 14, u16>(
            &mut v,
            &limits[63],
            &[3; LINES],
            10
        ));
        assert_eq!(v, [line; 14]);
    }

    #[test]
    fn one_step_chroma_edges_round_back_to_the_input() {
        let limits = Limits::<u8>::table(0, 8);
        let sizes = group_sizes([1, 2, 1, 2]);
        for low in 0..u8::MAX {
            let p = std::array::from_fn(|k| low + (k % 2) as u8);
            let q = std::array::from_fn(|k| low + ((k + 1) % 2) as u8);
            let mut v = [p, p, p, q, q, q];
            // Four-tap lines ignore the two outer samples.
            for (k, &size) in sizes.iter().enumerate() {
                if size == 1 {
                    v[0][k] = 0;
                    v[5][k] = 255;
                }
                let mut left = [i32::from(p[k]); 7];
                let mut right = [i32::from(q[k]); 7];
                let before = (left, right);
                spec_line(&mut left, &mut right, taps(size, 1), 63, 0, 8);
                assert_eq!((left, right), before);
            }
            let before = v;
            assert!(!filter_group::<3, 6, u8>(&mut v, &limits[63], sizes, 8));
            assert_eq!(v, before);
        }
        // A step of two must still be filtered.
        let mut v = [[0; LINES]; 6];
        v[3..].fill([2; LINES]);
        let before = v;
        assert!(filter_group::<3, 6, u8>(&mut v, &limits[63], sizes, 8));
        assert_ne!(v, before);
    }

    /// The largest samples do not overflow the 16 bits of the filters, up to 12 bits.
    #[test]
    fn flat_samples_do_not_change() {
        for bit_depth in [8, 10, 12] {
            let max = (1 << bit_depth) - 1;
            let table = Limits::<u16>::table(0, bit_depth);
            for sample in [0, max] {
                // One step of 1 at the far end, so that constant lines do not skip the filters.
                let mut v = [[sample; LINES]; 14];
                v[0][0] = sample.abs_diff(1);
                let before = v;
                assert!(filter_group::<7, 14, u16>(
                    &mut v,
                    &table[63],
                    &[3; LINES],
                    bit_depth
                ));
                for (v, before) in v.iter().flatten().zip(before.iter().flatten()) {
                    assert!(v.abs_diff(sample) <= 1 && v.abs_diff(*before) <= 1);
                }
            }
        }
    }

    /// [`deblock_planes`] against the edge loop of §7.14.2 with [`spec_line`] on each line,
    /// on pictures of random sizes, transforms, levels and samples.
    fn check_planes<S: Sample>(round: u32, bit_depth: u32, (sub_x, sub_y): (usize, usize)) {
        let mut random = lcg(round);
        let (width, height) = (1 + random() as usize % 300, 1 + random() as usize % 200);
        let (mi_cols, mi_rows) = (2 * width.div_ceil(8), 2 * height.div_ceil(8));
        // Planes of a frame, or as narrow as those of a tile.
        let (mi_stride, rows) = if round % 2 == 0 {
            (mi_cols.next_multiple_of(32), mi_rows.next_multiple_of(32))
        } else {
            (mi_cols, mi_rows)
        };
        let s = bit_depth - 8;
        let mut planes: Vec<Plane<S>> = (0..3)
            .map(|p| {
                let (sx, sy) = if p > 0 { (sub_x, sub_y) } else { (0, 0) };
                let stride = (mi_stride * 4) >> sx;
                let len = stride * ((rows * 4) >> sy);
                // Blocks of 8 samples a little apart, with some noise.
                let bases: Vec<u32> = (0..len / 8 + 1).map(|_| random() % 24).collect();
                let data = (0..len)
                    .map(|i| {
                        let block = (i % stride) / 8 + (i / stride / 8) * stride;
                        let v = (100 + bases[block % bases.len()] + random() % 3) << s;
                        S::from_u16(v as u16)
                    })
                    .collect();
                Plane {
                    data,
                    stride,
                    x0: 0,
                    y0: 0,
                }
            })
            .collect();
        // One transform for each area of 16 units, the largest transform.
        let lf_tx_sizes = [0, 1, 2].map(|p: u32| {
            (0..mi_stride * rows)
                .map(|i| {
                    let area = (i % mi_stride / 16, i / mi_stride / 16);
                    let hash = (area.0 as u32 * 7 + area.1 as u32 * 13 + p * 5 + round)
                        .wrapping_mul(2_654_435_761);
                    ((hash >> 16) % TX_WIDTH.len() as u32) as u8
                })
                .collect::<Vec<_>>()
        });
        let level: [u8; 4] = std::array::from_fn(|_| (random() % 64) as u8);
        let sharpness = (random() % 8) as u8;
        let mut want = planes.iter().map(|p| p.data.clone()).collect::<Vec<_>>();
        let lens: Vec<usize> = want.iter().map(Vec::len).collect();
        let threads = 1 + round as usize % 3;
        deblock_planes(
            &mut planes,
            &lf_tx_sizes,
            mi_rows,
            mi_cols,
            mi_stride,
            sub_x,
            sub_y,
            bit_depth,
            width,
            height,
            level,
            sharpness,
            threads,
            None,
        );
        for (plane, want) in want.iter_mut().enumerate() {
            let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
            let (stride, len) = (planes[plane].stride, lens[plane]);
            let sizes: Vec<u8> = lf_tx_sizes[plane]
                .iter()
                .map(|&tx| EDGE_SIZES[usize::from(tx)])
                .collect();
            for pass in 0..2 {
                let lvl = level[if plane == 0 { pass } else { plane + 1 }];
                if lvl == 0 {
                    continue;
                }
                let edges = TransformEdges {
                    sizes: &sizes,
                    stride: mi_stride,
                    first: (0, 0),
                    sub: (sx, sy),
                    pass,
                    plane,
                };
                for row in (0..mi_rows.min(height.div_ceil(4))).step_by(1 << sy) {
                    for col in (0..mi_cols.min(width.div_ceil(4))).step_by(1 << sx) {
                        let edge = edges.find(row, col, 1, lvl & 63)[0];
                        if edge & 3 == 0 {
                            continue;
                        }
                        let (x, y) = ((col * 4) >> sx, (row * 4) >> sy);
                        for k in 0..4 {
                            // The sample at distance `i` of the edge, before it from -1.
                            let at = |i: isize| -> Option<usize> {
                                let (x, y) = if pass == 0 {
                                    (x as isize + i, (y + k) as isize)
                                } else {
                                    ((x + k) as isize, y as isize + i)
                                };
                                (x >= 0 && (x as usize) < stride && y >= 0)
                                    .then(|| y as usize * stride + x as usize)
                                    .filter(|&i| i < len)
                            };
                            if at(0).is_none() {
                                continue;
                            }
                            let get = |i: isize| at(i).map_or(0, |i| i32::from(want[i].to_u16()));
                            let mut p = std::array::from_fn(|i| get(-1 - i as isize));
                            let mut q = std::array::from_fn(|i| get(i as isize));
                            spec_line(
                                &mut p,
                                &mut q,
                                taps(edge & 3, plane),
                                i32::from(lvl),
                                sharpness.into(),
                                bit_depth,
                            );
                            for i in 0..7 {
                                if let Some(at) = at(-1 - i as isize) {
                                    want[at] = S::from_u16(p[i] as u16);
                                }
                                if let Some(at) = at(i as isize) {
                                    want[at] = S::from_u16(q[i] as u16);
                                }
                            }
                        }
                    }
                }
            }
            assert!(
                planes[plane].data == *want,
                "round {round}, plane {plane}, {width}x{height}"
            );
        }
    }

    /// Whole pictures are deblocked as the specification says, in each bit depth and
    /// subsampling.
    #[test]
    fn planes_are_deblocked_as_the_specification_says() {
        for round in 0..24 {
            let sub = [(0, 0), (1, 1), (1, 0)][round as usize % 3];
            check_planes::<u8>(round, 8, sub);
            check_planes::<u16>(round, [10, 12][round as usize % 2], sub);
        }
    }

    /// The CDEF filter process (§7.15.3) on one sample.
    fn cdef_sample(from: &[u16], at: usize, dir: usize, taps: [&CdefTaps; 2]) -> i32 {
        let offset = |d: usize, k: usize| {
            let [oy, ox] = CDEF_DIRECTIONS[d & 7][k];
            oy * CDEF_BUF as isize + ox
        };
        let offsets = [0, 1].map(|k| [offset(dir, k), offset(dir + 6, k), offset(dir + 2, k)]);
        let x = i32::from(from[at]);
        let (mut sum, mut max, mut min) = (0, x, x);
        for (k, offsets) in offsets.iter().enumerate() {
            for (t, off) in offsets.iter().enumerate() {
                let taps = taps[usize::from(t > 0)];
                for off in [*off, -off] {
                    let p = from[at.wrapping_add_signed(off)];
                    if p == UNAVAILABLE as u16 {
                        continue;
                    }
                    let (p, strength) = (i32::from(p), i32::from(taps.strength));
                    let d = p - x;
                    let limit = (strength - (d.abs() >> taps.adj)).max(0);
                    sum += i32::from(taps.weights[k]) * d.signum() * d.abs().min(limit);
                    (max, min) = (max.max(p), min.min(p));
                }
            }
        }
        (x + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(min, max)
    }

    #[test]
    fn cdef_matches_the_specification() {
        let mut seed = 1u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % n
        };
        for round in 0..20_000 {
            let shift = [0, 2, 4][round % 3];
            // Samples near one another, or anything.
            let spread = [4 << shift, 40 << shift, 256 << shift][random(3) as usize];
            let base = random((256 << shift) - spread + 1);
            let mut samples = [0u16; CDEF_BUF * CDEF_BUF];
            samples.fill_with(|| (base + random(spread)) as u16);
            let damping = 2 + random(5) + shift;
            let taps = |strength: u32, weights: [i16; 2]| CdefTaps {
                strength: (strength << shift) as u16,
                adj: match strength << shift {
                    0 => 0,
                    s => damping.saturating_sub(s.ilog2()),
                },
                weights,
            };
            let pri = random(16);
            let pri = taps(pri, CDEF_PRI_TAPS[(pri & 1) as usize]);
            let sec = taps([0, 1, 2, 4][random(4) as usize], CDEF_SEC_TAPS);
            if pri.strength == 0 && sec.strength == 0 {
                continue;
            }
            let dir = random(8) as usize;
            let narrow = samples.map(|v| v as u8);
            let mut edges = samples;
            edges[..2 * CDEF_BUF].fill(UNAVAILABLE as u16);
            let start = 2 * CDEF_BUF + 2;
            // The same samples in the last rows and columns of the patch of a 64×64 block.
            let mut patch = Box::new([0u16; CDEF_PATCH_LEN]);
            let corner = (68 - CDEF_BUF) * CDEF_PATCH + CDEF_PATCH - CDEF_BUF;
            for (to, row) in patch[corner..]
                .chunks_mut(CDEF_PATCH)
                .zip(samples.chunks(CDEF_BUF))
            {
                to[..CDEF_BUF].copy_from_slice(row);
            }
            for (w, h) in [(8, 8), (4, 8), (4, 4), (8, 4)] {
                let taps = [&pri, &sec];
                let (mut wide_out, mut edge_out) = ([0u16; 64], [0u16; 64]);
                let (f, n) = (dir, CDEF_BUF);
                dispatch_cdef_rows(w, &samples, start, n, f, taps, &mut wide_out, 8, h);
                let mut patch_out = [0u16; 64];
                let rows = match (w, pri.strength != 0, sec.strength != 0) {
                    (8, true, true) => cdef_patch_rows::<8, true, true, u16>,
                    (8, true, _) => cdef_patch_rows::<8, true, false, u16>,
                    (8, ..) => cdef_patch_rows::<8, false, true, u16>,
                    (_, true, true) => cdef_patch_rows::<4, true, true, u16>,
                    (_, true, _) => cdef_patch_rows::<4, true, false, u16>,
                    _ => cdef_patch_rows::<4, false, true, u16>,
                };
                let at = corner + 2 * CDEF_PATCH + 2;
                rows(&patch, at, f, taps, &mut patch_out, 0, 8, h);
                assert_eq!(patch_out, wide_out);
                dispatch_cdef_rows(w, &edges, start, n, f, taps, &mut edge_out, 8, h);
                let mut narrow_out = [0u8; 64];
                if shift == 0 {
                    dispatch_cdef_rows(w, &narrow, start, n, f, taps, &mut narrow_out, 8, h);
                }
                for (i, j) in (0..h).flat_map(|i| (0..w).map(move |j| (i, j))) {
                    let at = start + i * CDEF_BUF + j;
                    let expected = cdef_sample(&samples, at, f, taps);
                    assert_eq!(i32::from(wide_out[i * 8 + j]), expected);
                    if shift == 0 {
                        assert_eq!(i32::from(narrow_out[i * 8 + j]), expected);
                    }
                    let expected = cdef_sample(&edges, at, f, taps);
                    assert_eq!(i32::from(edge_out[i * 8 + j]), expected);
                }
            }
        }
    }

    #[test]
    fn division_matches_the_table_of_the_specification() {
        for z in 0..5000 {
            let a = match z {
                0 => 1,
                255.. => 256,
                _ => ((z << SGRPROJ_SGR_BITS) + z / 2) / (z + 1),
            };
            assert_eq!(256 - a, one_over_z_plus_1(z), "{z}");
        }
    }

    /// The restoration filters as the specification writes them, on a plane that is one stripe.
    fn restored(plane: &Plane<u16>, unit: &LrUnit, w: i32, h: i32, bit_depth: u32) -> Vec<u16> {
        let at = |x: i32, y: i32| {
            let (x, y) = (x.clamp(0, w - 1), y.clamp(0, h - 1));
            i32::from(plane.data[y as usize * plane.stride + x as usize])
        };
        let max = (1 << bit_depth) - 1;
        let round2 = |v: i64, n: u32| (v + ((1 << n) >> 1)) >> n;
        let wiener = |x: i32, y: i32| {
            let taps = |c: [i32; 3]| {
                let middle = 128 - 2 * (c[0] + c[1] + c[2]);
                [c[0], c[1], c[2], middle, c[2], c[1], c[0]]
            };
            let (round0, round1) = if bit_depth == 12 { (5, 9) } else { (3, 11) };
            let offset = 1i64 << (bit_depth + FILTER_BITS - round0 - 1);
            let limit = (1i64 << (bit_depth + 1 + FILTER_BITS - round0)) - 1;
            let mut out = 0;
            for (r, v) in (-3..).zip(taps(unit.wiener[0])) {
                let row = (-3..).zip(taps(unit.wiener[1]));
                let sum: i32 = row.map(|(c, f)| f * at(x + c, y + r)).sum();
                out += i64::from(v) * round2(sum.into(), round0).clamp(-offset, limit - offset);
            }
            round2(out, round1).clamp(0, max) as u16
        };
        let set = SGR_PARAMS[usize::from(unit.sgr_set)].map(i64::from);
        let boxes = |x: i32, y: i32, pass: usize| {
            let (r, eps) = (set[2 * pass] as i32, set[2 * pass + 1]);
            let (mut a, mut b) = (0i64, 0i64);
            for dy in -r..=r {
                for dx in -r..=r {
                    let c = i64::from(at(x + dx, y + dy));
                    (a, b) = (a + c * c, b + c);
                }
            }
            let n = i64::from((2 * r + 1) * (2 * r + 1));
            let s = ((1 << SGRPROJ_MTABLE_BITS) + n * n * eps / 2) / (n * n * eps);
            let d = round2(b, bit_depth - 8);
            let p = (round2(a, 2 * (bit_depth - 8)) * n - d * d).max(0);
            let a2 = match round2(p * s, SGRPROJ_MTABLE_BITS) {
                0 => 1,
                255.. => 256,
                z => ((z << SGRPROJ_SGR_BITS) + z / 2) / (z + 1),
            };
            let one_over_n = ((1 << SGRPROJ_RECIP_BITS) + n / 2) / n;
            (a2, round2((256 - a2) * b * one_over_n, SGRPROJ_RECIP_BITS))
        };
        let guided = |x: i32, y: i32| {
            let [w0, w2] = unit.sgr_xqd.map(i64::from);
            let u = i64::from(at(x, y)) << SGRPROJ_RST_BITS;
            let mut v = u << SGRPROJ_PRJ_BITS;
            for (pass, weight) in [w0, (1 << SGRPROJ_PRJ_BITS) - w0 - w2]
                .into_iter()
                .enumerate()
            {
                if set[2 * pass] == 0 {
                    continue;
                }
                let shift = if pass == 0 && y & 1 != 0 { 4 } else { 5 };
                let (mut a, mut b) = (0, 0);
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        let weight = match (pass, (y + dy) & 1 != 0) {
                            (0, false) => continue,
                            (0, true) => 6 - i64::from(dx != 0),
                            _ => 4 - i64::from(dx != 0 && dy != 0),
                        };
                        let (a2, b2) = boxes(x + dx, y + dy, pass);
                        (a, b) = (a + weight * a2, b + weight * b2);
                    }
                }
                let f = round2(
                    a * i64::from(at(x, y)) + b,
                    SGRPROJ_SGR_BITS + shift - SGRPROJ_RST_BITS,
                );
                v += weight * (f - u);
            }
            round2(v, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS).clamp(0, max) as u16
        };
        let positions = (0..h).flat_map(|y| (0..w).map(move |x| (x, y)));
        positions
            .map(|(x, y)| {
                if unit.kind == 1 {
                    wiener(x, y)
                } else {
                    guided(x, y)
                }
            })
            .collect()
    }

    #[test]
    fn restoration_matches_the_specification() {
        let mut state = 1u32;
        let mut random = move |n: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) % n
        };
        for case in 0..150u32 {
            let bit_depth = [8, 10, 12][case as usize % 3];
            let (w, h) = (1 + random(40) as usize, 1 + random(20) as usize);
            let max = (1u32 << bit_depth) - 1;
            // Noise of every strength, and blocks of the two extreme values.
            let noise = 1 + random(max);
            let data = (0..w * h).map(|_| match case % 4 {
                0 => (random(2) * max) as u16,
                _ => (random(noise) + (max - noise) / 2) as u16,
            });
            let plane = Plane {
                data: data.collect(),
                stride: w,
                x0: 0,
                y0: 0,
            };
            let mut taps = || {
                [(-5, 16), (-23, 32), (-17, 64)].map(|(low, n)| match case % 8 {
                    0 => low,
                    4 => low + n - 1,
                    _ => low + random(n as u32) as i32,
                })
            };
            let unit = LrUnit {
                kind: 1 + (case / 3 % 2) as u8,
                wiener: [taps(), taps()],
                sgr_set: random(16) as u8,
                sgr_xqd: [random(128) as i32 - 96, random(128) as i32 - 32],
            };
            let expected = restored(&plane, &unit, w as i32, h as i32, bit_depth);
            let end = (w as isize - 1, h as isize - 1);
            let whole = [0, h as isize - 1];
            let size = (w, h);
            let out = restored_region(&plane, &plane, end, whole, (0, 0), size, &unit, bit_depth);
            assert_eq!(out, expected, "case {case}");
            if bit_depth == 8 {
                let plane = Plane {
                    data: plane.data.iter().map(|&v| v as u8).collect(),
                    stride: w,
                    x0: 0,
                    y0: 0,
                };
                let out = restored_region(&plane, &plane, end, whole, (0, 0), size, &unit, 8);
                assert!(
                    out.iter().map(|&v| u16::from(v)).eq(expected),
                    "case {case}"
                );
            }
        }
    }
}
