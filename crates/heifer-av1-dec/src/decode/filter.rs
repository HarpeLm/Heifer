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
    /// The filtering steps of `decode_frame_wrapup()`.
    pub(super) fn apply_filters(&mut self, threads: usize) {
        let lf = &self.fh.loop_filter;
        if lf.level[0] != 0 || lf.level[1] != 0 {
            self.deblock(threads);
        }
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
    fn bands<'a>(&self, planes: &'a mut [Plane<S>], starts: &[usize]) -> Vec<Vec<Band<'a, S>>> {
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
        let sharpness = i32::from(fh.loop_filter.sharpness);
        let strengths: [Strength; 64] = std::array::from_fn(|l| Strength::new(l as i32, sharpness));
        let run_edges =
            |plane: usize, pass: usize, band: &mut Band<'_, S>, rows: std::ops::Range<usize>| {
                // Rows of the same 64 samples are in the same tiles.
                let step = if pass == 0 {
                    16
                } else {
                    1 << self.sub(plane).1
                };
                for row in rows.clone().step_by(step) {
                    for cols in self.columns_left(pass, row) {
                        let rows = row..(row + step).min(rows.end);
                        self.deblock_area(plane, pass, rows, cols, band, &levels, &strengths);
                    }
                }
            };
        let filtered = |plane: usize| plane == 0 || self.fh.loop_filter.level[1 + plane] != 0;
        run(self.bands(&mut planes, &starts), threads, |mut bands| {
            for (plane, band) in bands.iter_mut().enumerate().filter(|(p, _)| filtered(*p)) {
                let sy = self.sub(plane).1;
                let first = (band.first << sy) / 4;
                let end = (((band.first + band.rows()) << sy) / 4).min(self.mi_rows);
                run_edges(plane, 0, band, first..end);
                let skip = if first > 0 { 1 << sy } else { 0 };
                run_edges(plane, 1, band, first + skip..end);
            }
        });
        let around: Vec<usize> = starts.iter().map(|y| y.saturating_sub(32)).collect();
        run(self.bands(&mut planes, &around), 1, |mut bands| {
            for (plane, band) in bands.iter_mut().enumerate().filter(|(p, _)| filtered(*p)) {
                let row = ((band.first << self.sub(plane).1) + 32) / 4;
                if band.first > 0 && row < self.mi_rows {
                    run_edges(plane, 1, band, row..row + 1);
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
        let sharpness = i32::from(fh.loop_filter.sharpness);
        let strengths: [Strength; 64] = std::array::from_fn(|l| Strength::new(l as i32, sharpness));
        let first_col = cols.start + TILE_MARGIN;
        let mut planes = std::mem::take(&mut self.planes);
        for (plane, p) in planes.iter_mut().enumerate() {
            if plane > 0 && lf.level[1 + plane] == 0 {
                continue;
            }
            let sy = self.sub(plane).1;
            let mut band = Band {
                data: &mut p.data,
                first: p.y0,
                stride: p.stride,
            };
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
                    self.deblock_area(plane, pass, rows, cols, &mut band, &levels, &strengths);
                }
            }
        }
        self.planes = planes;
        self.deblocked_inside = true;
    }

    /// The columns of `row` whose edges `deblock_inside()` did not filter.
    #[allow(clippy::single_range_in_vec_init)]
    fn columns_left(&self, pass: usize, row: usize) -> Vec<std::ops::Range<usize>> {
        if self.tile_areas.is_empty() {
            return vec![0..self.mi_cols];
        }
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
        band: &mut Band<'_, S>,
        levels: &Option<[i32; 4]>,
        strengths: &[Strength; 64],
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
        let is_intra = self.fh.is_intra();
        let find = |row, col, units| {
            let mut found = edges.find(row, col, units, uniform.unwrap_or(0) as u8);
            if uniform.is_some() && is_intra {
                return found;
            }
            for (i, edge) in found.iter_mut().enumerate().filter(|(_, e)| **e != 0) {
                let col = col + (i << sx);
                if !is_intra && self.inside_skipped_block(row, col, plane, pass) {
                    *edge = 0;
                } else if uniform.is_none() {
                    let lvl = self.edge_level(row, col, plane, pass) as u8;
                    *edge = if lvl == 0 { 0 } else { lvl << 2 | *edge };
                }
            }
            found
        };
        for_each_run(pass, rows, cols, (sx, sy), find, |row, col, units, edge| {
            let x = ((col - self.mi_col0) * 4) >> sx;
            let y = (row * 4) >> sy;
            let (bit_depth, strength) = (self.bit_depth, &strengths[usize::from(edge >> 2)]);
            deblock_run(
                band,
                x,
                y,
                pass,
                edge & 3,
                plane,
                units,
                strength,
                bit_depth,
            );
        });
    }

    /// Whether the transform edge is inside a skipped inter block, where only the edges of
    /// prediction blocks are filtered.
    fn inside_skipped_block(&self, row: usize, col: usize, plane: usize, pass: usize) -> bool {
        let (sx, sy) = self.sub(plane);
        let mi = self.mi(row | sy, col | sx);
        self.skips[mi]
            && self.ref_frames[mi][0] > INTRA_FRAME
            && inside_block(self.mi_sizes[mi], row, col, (sx, sy), pass)
    }

    /// The level of an edge: the one of the block after it, or else of the block before.
    fn edge_level(&self, row: usize, col: usize, plane: usize, pass: usize) -> i32 {
        let (sx, sy) = self.sub(plane);
        let (row, col) = (row | sy, col | sx);
        match self.filter_level(row, col, plane, pass) {
            0 if pass == 0 => self.filter_level(row, col - (1 << sx), plane, pass),
            0 => self.filter_level(row - (1 << sy), col, plane, pass),
            lvl => lvl,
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
                self.ref_frames[mi][0].max(INTRA_FRAME) as usize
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
            let mut left_saved = false;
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
                let strengths = |i: usize| {
                    [cdef.y_pri_strength[i], cdef.y_sec_strength[i]]
                        .into_iter()
                        .chain([cdef.uv_pri_strength[i], cdef.uv_sec_strength[i]])
                };
                if n == 0 || strengths(idx as usize).all(|s| s == 0) {
                    // Nothing changes: the band keeps the samples left of the next block.
                    left_saved = false;
                    continue;
                }
                let blocks = &blocks[..n];
                let mut dirs = [(0, 0); 64];
                for (plane, band) in bands.iter_mut().enumerate() {
                    self.cdef_patch(
                        &mut patch,
                        &edges[plane],
                        band,
                        plane,
                        c0,
                        &mut left[plane],
                        left_saved,
                    );
                    self.cdef_blocks(&patch, band, plane, c0, idx as usize, blocks, &mut dirs);
                }
                left_saved = true;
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
        let above = edges[k * stride..].chunks(stride).take(2);
        let own = band.data.chunks(stride).take(h);
        let below = edges[(k + 6) * stride..].chunks(stride).take(2);
        let rows = patch.chunks_exact_mut(CDEF_PATCH);
        for (to, row) in rows.zip(above.chain(own).chain(below)) {
            to[x_lo + 2 - x_sb..][..x_hi - x_lo].copy_from_slice(&row[x_lo..x_hi]);
        }
        let rows = patch[2 * CDEF_PATCH..].chunks_exact_mut(CDEF_PATCH).take(h);
        if left_saved {
            for (row, left) in rows.zip(&*left) {
                row[..2].copy_from_slice(left);
            }
        }
        let rows = patch[2 * CDEF_PATCH..].chunks_exact(CDEF_PATCH).take(h);
        for (row, left) in rows.zip(left.iter_mut()) {
            left.copy_from_slice(&row[w..w + 2]);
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
        let first = (band.first << self.sub(plane).1) / 4;
        for (&(r, c), dir) in blocks.iter().zip(dirs.iter_mut()) {
            if plane == 0 {
                // Only the primary taps follow the direction.
                *dir = if cdef.y_pri_strength[idx] == 0 && cdef.uv_pri_strength[idx] == 0 {
                    (0, 0)
                } else {
                    let at = ((r - first) * 4 + 2) * CDEF_PATCH + (c - c0) * 4 + 2;
                    cdef_direction(&patch[at..], CDEF_PATCH, coeff_shift)
                };
                let (y_dir, var) = *dir;
                let pri = i32::from(cdef.y_pri_strength[idx]) << coeff_shift;
                let sec = i32::from(cdef.y_sec_strength[idx]) << coeff_shift;
                let dir = if pri == 0 { 0 } else { y_dir };
                let var_str = if var >> 6 != 0 {
                    (var >> 6).ilog2().min(12) as i32
                } else {
                    0
                };
                let pri = if var != 0 {
                    (pri * (4 + var_str) + 8) >> 4
                } else {
                    0
                };
                self.cdef_filter(patch, band, plane, c0, r, c, [pri, sec], damping, dir);
            } else {
                let pri = i32::from(cdef.uv_pri_strength[idx]) << coeff_shift;
                let sec = i32::from(cdef.uv_sec_strength[idx]) << coeff_shift;
                let dir = if pri == 0 {
                    0
                } else {
                    CDEF_UV_DIR[self.sub_x][self.sub_y][dir.0]
                };
                self.cdef_filter(patch, band, plane, c0, r, c, [pri, sec], damping - 1, dir);
            }
        }
    }

    /// The CDEF filter process (§7.15.3), from the `patch` of the 64×64 block at column `c0`.
    #[allow(clippy::too_many_arguments)] // A block of a patch, its taps and its band.
    fn cdef_filter(
        &self,
        patch: &[S; CDEF_PATCH_LEN],
        band: &mut Band<'_, S>,
        plane: usize,
        c0: usize,
        r: usize,
        c: usize,
        [pri, sec]: [i32; 2],
        damping: u32,
        dir: usize,
    ) {
        if pri == 0 && sec == 0 {
            // Every tap is 0, so the samples stay as they are.
            return;
        }
        let coeff_shift = self.bit_depth - 8;
        let (sx, sy) = self.sub(plane);
        let (x0, y0) = ((c * 4) >> sx, (r * 4) >> sy);
        let (w, h) = (8 >> sx, 8 >> sy);
        let (mi_rows, mi_cols) = (self.mi_rows, self.mi_cols);
        let stride = band.stride;
        // Where sample (x, y) is in the patch.
        let x_sb = (c0 * 4) >> sx;
        let at = |x: usize, y: usize| (y + 2 - band.first) * CDEF_PATCH + x + 2 - x_sb;
        // The taps reach 2 samples around the block. cdef_get_at() finds those of the frame's 4×4
        // units: where some are outside, the block is copied with UNAVAILABLE in their place.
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
        let start = at(x0, y0);
        let out = &mut band.data[(y0 - band.first) * stride + x0..];
        if x0 >= 2 && y0 >= 2 && x0 + w + 2 <= max_x && y0 + h + 2 <= max_y {
            let rows = match (w, pri.strength != 0, sec.strength != 0) {
                (8, true, true) => cdef_patch_rows::<8, true, true, S>,
                (8, true, _) => cdef_patch_rows::<8, true, false, S>,
                (8, ..) => cdef_patch_rows::<8, false, true, S>,
                (_, true, true) => cdef_patch_rows::<4, true, true, S>,
                (_, true, _) => cdef_patch_rows::<4, true, false, S>,
                _ => cdef_patch_rows::<4, false, true, S>,
            };
            rows(patch, start, dir, [&pri, &sec], out, stride, h);
        } else {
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
                [&pri, &sec],
                out,
                stride,
                h,
            );
        }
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
            // The filters read samples that the previous unit has replaced.
            let cdef = band.data[..h * band.stride].to_vec();
            let row = |k: usize| &edges[m.plane][(stripe_num * 4 + k) * band.stride..];
            let src = Source {
                above: (y > 0).then(|| [row(0), row(1)]),
                below: (y + h <= m.end_y).then(|| [row(6), row(7)]),
                cdef: &cdef,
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
                let out = (&mut band.data[x..], band.stride);
                match unit.kind {
                    1 => wiener(&src, unit, &region, self.bit_depth, &mut scratch, out),
                    2 => self_guided(&src, unit, &region, self.bit_depth, &mut scratch, out),
                    _ => {}
                }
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
struct Band<'a, S: Sample = u16> {
    data: &'a mut [S],
    first: usize,
    stride: usize,
}

impl<S: Sample> Band<'_, S> {
    fn rows(&self) -> usize {
        self.data.len() / self.stride
    }
}

/// The bands of `data` that start at rows `cuts` (increasing, the first 0).
fn bands<'a, S: Sample>(mut data: &'a mut [S], stride: usize, cuts: &[usize]) -> Vec<Band<'a, S>> {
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
        let (mut after, mut before) = ([0; UNITS], [0; UNITS]);
        after[..units].copy_from_slice(&self.sizes[at..][..units]);
        let max = if self.plane == 0 { 2 } else { 1 };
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
/// follow it, and gives `f` the runs of edges that follow each other with the same filter: their
/// first row and column, and how many units of 4 samples they have. Vertical edges (pass 0) run
/// down, horizontal ones to the right.
fn for_each_run(
    pass: usize,
    rows: std::ops::Range<usize>,
    cols: std::ops::Range<usize>,
    (sx, sy): (usize, usize),
    find: impl Fn(usize, usize, usize) -> Edges,
    mut f: impl FnMut(usize, usize, usize, u8),
) {
    // As many rows as are filtered together: processors do not prefetch many more at once.
    let step = if pass == 0 { LINES / 4 } else { 1 } << sy;
    for start in rows.clone().step_by(step) {
        let rows = (start..(start + step).min(rows.end)).step_by(1 << sy);
        for col in cols.clone().step_by(UNITS << sx) {
            let units = (cols.end - col).div_ceil(1 << sx).min(UNITS);
            if pass == 1 {
                let edges = find(start, col, units);
                if edges == [0; UNITS] {
                    continue;
                }
                let mut i = 0;
                while i < units {
                    let edge = edges[i];
                    let mut end = i + 1;
                    while end < units && edges[end] == edge {
                        end += 1;
                    }
                    if edge != 0 {
                        f(start, col + (i << sx), end - i, edge);
                    }
                    i = end;
                }
                continue;
            }
            let mut edges = [[0; UNITS]; LINES / 4];
            let mut any = [0; UNITS];
            for (edges, row) in edges.iter_mut().zip(rows.clone()) {
                *edges = find(row, col, units);
                for (any, edge) in any.iter_mut().zip(edges) {
                    *any |= *edge;
                }
            }
            for i in (0..units).filter(|&i| any[i] != 0) {
                let mut k = 0;
                while k < LINES / 4 {
                    let edge = edges[k][i];
                    let mut end = k + 1;
                    while end < LINES / 4 && edges[end][i] == edge {
                        end += 1;
                    }
                    if edge != 0 {
                        f(start + (k << sy), col + (i << sx), end - k, edge);
                    }
                    k = end;
                }
            }
        }
    }
}

/// Filters `units` edges of 4 samples in a row, the first one at (`x`, `y`), with a size of
/// [`Edges`].
#[allow(clippy::too_many_arguments)]
fn deblock_run<S: Sample>(
    band: &mut Band<'_, S>,
    x: usize,
    y: usize,
    pass: usize,
    size: u8,
    plane: usize,
    units: usize,
    strength: &Strength,
    bit_depth: u32,
) {
    let stride = band.stride;
    let pos = (y - band.first) * stride + x;
    let d = &mut *band.data;
    match (pass, size, plane) {
        (0, 1, _) => filter_vertical::<2, 4, 8, S>(d, pos, stride, units, strength, bit_depth),
        (0, _, 1..) => filter_vertical::<3, 6, 8, S>(d, pos, stride, units, strength, bit_depth),
        (0, 2, _) => filter_vertical::<4, 8, 8, S>(d, pos, stride, units, strength, bit_depth),
        (0, ..) => filter_vertical::<7, 14, 16, S>(d, pos, stride, units, strength, bit_depth),
        (_, 1, _) => filter_horizontal::<2, 4, S>(d, pos, stride, units, strength, bit_depth),
        (_, _, 1..) => filter_horizontal::<3, 6, S>(d, pos, stride, units, strength, bit_depth),
        (_, 2, _) => filter_horizontal::<4, 8, S>(d, pos, stride, units, strength, bit_depth),
        _ => filter_horizontal::<7, 14, S>(d, pos, stride, units, strength, bit_depth),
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
    let strengths: [Strength; 64] =
        std::array::from_fn(|l| Strength::new(l as i32, i32::from(sharpness)));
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
            for_each_run(pass, rows, cols, (sx, sy), find, |row, col, units, edge| {
                let (x, y) = ((col * 4) >> sx, (row * 4) >> sy);
                let strength = &strengths[usize::from(edge >> 2)];
                deblock_run(
                    band,
                    x,
                    y,
                    pass,
                    edge & 3,
                    plane,
                    units,
                    strength,
                    bit_depth,
                );
            });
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
    let region = Region { x, w, h };
    let (end, stripe) = ((end_x, end_y), [stripe_start, stripe_end]);
    let src = Source::from_planes(cur, cdef, end, stripe, &region, y);
    let unit = LrUnit {
        kind: 1,
        wiener: wiener_taps,
        sgr_set: 0,
        sgr_xqd: [0; 2],
    };
    let mut out = vec![S::ZERO; w * h];
    let scratch = &mut LrScratch::default();
    wiener(&src, &unit, &region, bit_depth, scratch, (&mut out, w));
    out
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
    let region = Region { x, w, h };
    let (end, stripe) = ((end_x, end_y), [stripe_start, stripe_end]);
    let src = Source::from_planes(cur, cdef, end, stripe, &region, y);
    let unit = LrUnit {
        kind: 2,
        wiener: [[0; 3]; 2],
        sgr_set,
        sgr_xqd,
    };
    let mut out = vec![S::ZERO; w * h];
    let scratch = &mut LrScratch::default();
    self_guided(&src, &unit, &region, bit_depth, scratch, (&mut out, w));
    out
}

#[derive(Clone, Copy)]
struct Strength {
    limit: i16,
    blimit: i16,
    thresh: i16,
}

impl Strength {
    fn new(lvl: i32, sharpness: i32) -> Self {
        let shift = if sharpness > 4 {
            2
        } else if sharpness > 0 {
            1
        } else {
            0
        };
        let limit = if sharpness > 0 {
            (lvl >> shift).clamp(1, 9 - sharpness)
        } else {
            (lvl >> shift).max(1)
        };
        Self {
            limit: limit as i16,
            blimit: (2 * (lvl + 2) + limit) as i16,
            thresh: (lvl >> 4) as i16,
        }
    }
}

/// How many lines that cross an edge are filtered together.
const LINES: usize = 16;

/// 16 lines that are filtered, then 16 that are not. From memory: comparing the number of each
/// line would take 64 bits per lane.
static ACTIVE: [bool; 2 * LINES] = {
    let mut active = [true; 2 * LINES];
    let mut k = LINES;
    while k < active.len() {
        active[k] = false;
        k += 1;
    }
    active
};

/// One sample of each line.
type Lines<S> = [S; LINES];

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

/// Filters `units` edges of 4 lines that follow each other, the first one before `pos`: rows
/// are lines. `H` samples are read on each side, `L` in all. The transforms have `C / 2` columns
/// or more on each side.
fn filter_vertical<const H: usize, const L: usize, const C: usize, S: Sample>(
    d: &mut [S],
    pos: usize,
    stride: usize,
    units: usize,
    strength: &Strength,
    bit_depth: u32,
) {
    for first in (0..units * 4).step_by(LINES) {
        let lines = (units * 4 - first).min(LINES);
        let d = &mut d[pos + first * stride - C / 2..];
        let mut v = [[S::default(); LINES]; C];
        for (half, v) in v.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let mut rows = [[S::default(); 8]; LINES];
            for (row, from) in rows[..lines].iter_mut().zip(d[8 * half..].chunks(stride)) {
                *row = *from.first_chunk().expect("8 samples");
            }
            transpose(&rows, v);
        }
        let filtered = v[C / 2 - H..].first_chunk_mut::<L>().expect("C >= L");
        if !filter_lines::<H, L, S>(filtered, lines, *strength, bit_depth) {
            continue;
        }
        if H < 4 {
            // Only 2 samples change on each side.
            let mut rows = [[S::default(); 4]; LINES];
            let changed = v[C / 2 - 2..].first_chunk::<4>().expect("C >= 4");
            interleave::<4, 64, S>(changed.as_flattened(), rows.as_flattened_mut());
            for (row, to) in rows[..lines].iter().zip(d[C / 2 - 2..].chunks_mut(stride)) {
                *to.first_chunk_mut().expect("4 samples") = *row;
            }
            continue;
        }
        for (half, v) in v.as_chunks::<8>().0.iter().enumerate() {
            let mut rows = [[S::default(); 8]; LINES];
            transpose_back(v, &mut rows);
            for (row, to) in rows[..lines].iter().zip(d[8 * half..].chunks_mut(stride)) {
                *to.first_chunk_mut().expect("8 samples") = *row;
            }
        }
    }
}

/// [`filter_vertical`] for horizontal edges: columns are lines.
fn filter_horizontal<const H: usize, const L: usize, S: Sample>(
    d: &mut [S],
    pos: usize,
    stride: usize,
    units: usize,
    strength: &Strength,
    bit_depth: u32,
) {
    for first in (0..units * 4).step_by(LINES) {
        let lines = (units * 4 - first).min(LINES);
        let d = &mut d[pos + first - H * stride..];
        let mut v = [[S::default(); LINES]; L];
        // Where the rows are long enough, the samples past `lines` are written back as they were.
        // The planes of a frame with several tiles can be as narrow as the picture: 4 samples.
        let whole = stride >= LINES && d.len() >= (L - 1) * stride + LINES;
        for (v, row) in v.iter_mut().zip(d.chunks(stride)) {
            if whole {
                *v = *row.first_chunk().expect("16 samples");
            } else {
                v[..lines].copy_from_slice(&row[..lines]);
            }
        }
        if !filter_lines::<H, L, S>(&mut v, lines, *strength, bit_depth) {
            continue;
        }
        for (v, row) in v.iter().zip(d.chunks_mut(stride)) {
            if whole {
                *row.first_chunk_mut().expect("16 samples") = *v;
            } else {
                row[..lines].copy_from_slice(&v[..lines]);
            }
        }
    }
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

/// Transposes by interleaving twice, which is vectorized. Like the functions below, it is not
/// inlined: in a larger function, its loop is not.
#[inline(never)]
fn transpose<S: Sample>(rows: &[[S; 8]; LINES], columns: &mut [Lines<S>; 8]) {
    let mut half = [S::default(); 8 * LINES];
    interleave::<4, 128, S>(rows.as_flattened(), &mut half);
    interleave::<4, 128, S>(&half, columns.as_flattened_mut());
}

/// The reverse of [`transpose`].
#[inline(never)]
fn transpose_back<S: Sample>(columns: &[Lines<S>; 8], rows: &mut [[S; 8]; LINES]) {
    let mut half = [S::default(); 8 * LINES];
    interleave::<4, 128, S>(columns.as_flattened(), &mut half);
    interleave::<2, 128, S>(&half, rows.as_flattened_mut());
}

/// The sample filtering process (§7.14.6): `v` has the `H` samples before the edge, then the `H`
/// after, and only its first `lines` lines change. Returns whether any does.
#[inline(never)]
fn filter_lines<const H: usize, const L: usize, S: Sample>(
    v: &mut [Lines<S>; L],
    lines: usize,
    strength: Strength,
    bit_depth: u32,
) -> bool {
    let (q0, p0) = (H, H - 1);
    let shift = bit_depth - 8;
    let one = S::from_i16(1 << shift);
    let [limit, blimit, thresh] =
        [strength.limit, strength.blimit, strength.thresh].map(|v| S::from_i16(v << shift));
    let before = *v;
    let at = |i: usize, k: usize| before[i][k];
    let active: &[bool; LINES] = ACTIVE[LINES - lines..].first_chunk().expect("16 lines");
    let [mut filtered, mut hev, mut flat] = [[S::ZERO; LINES]; 3];
    for k in 0..LINES {
        let (vp1, vp0, vq0, vq1) = (at(p0 - 1, k), at(p0, k), at(q0, k), at(q0 + 1, k));
        let inner = vp1.abs_diff(vp0).max(vq1.abs_diff(vq0));
        // The largest distance between neighbours, then to the samples next to the edge.
        let (mut outer, mut far) = (inner, inner);
        if H >= 3 {
            let (vp2, vq2) = (at(p0 - 2, k), at(q0 + 2, k));
            outer = outer.max(vp2.abs_diff(vp1)).max(vq2.abs_diff(vq1));
            far = far.max(vp2.abs_diff(vp0)).max(vq2.abs_diff(vq0));
            if H >= 4 {
                let (vp3, vq3) = (at(p0 - 3, k), at(q0 + 3, k));
                outer = outer.max(vp3.abs_diff(vp2)).max(vq3.abs_diff(vq2));
                far = far.max(vp3.abs_diff(vp0)).max(vq3.abs_diff(vq0));
            }
        }
        // `blimit` is 193 at most for 8 bits: a saturated sum is over it.
        let across = vp0.abs_diff(vq0);
        let across = across
            .saturating_add(across)
            .saturating_add(vp1.abs_diff(vq1) >> 1);
        filtered[k] = mask::<S>(outer <= limit) & mask(across <= blimit) & mask(active[k]);
        hev[k] = mask(inner > thresh);
        if H >= 3 {
            flat[k] = filtered[k] & mask(far <= one);
        }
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
            flatter[k] = flat[k] & mask(far[k] <= one);
        }
    }
    if H == 3 {
        wide::<2, 1, 3, S>(&before, v, &flat);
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
    cdef_block_rows::<W, 16, 255, { 256 + CDEF_LANES }, PRI, SEC, F, S>(
        &block,
        2 * 16 + 2,
        dir,
        taps,
        out,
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
    stride: usize,
    h: usize,
) {
    cdef_block_rows::<W, CDEF_PATCH, CDEF_PATCH_MASK, CDEF_PATCH_LEN, PRI, SEC, S, S>(
        patch, start, dir, taps, out, stride, h,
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
    F: Sample,
    S: Sample,
>(
    block: &[F; LEN],
    start: usize,
    dir: usize,
    taps: [&CdefTaps; 2],
    out: &mut [S],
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
    for i in (0..h).step_by(rows) {
        let load = |off: isize| {
            let mut lanes = [F::ZERO; CDEF_LANES];
            for (k, lanes) in lanes.as_chunks_mut::<W>().0.iter_mut().enumerate() {
                let at = (start + (i + k) * STRIDE).wrapping_add_signed(off);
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
        for (k, row) in filtered.as_chunks::<W>().0.iter().enumerate() {
            out[(i + k) * stride..][..W].copy_from_slice(row);
        }
    }
}

/// The CDEF direction process (§7.15.2): `yDir` and `var`. One direction at a time, its partial
/// sums split in two halves of 8 lanes, so that they stay in registers.
fn cdef_direction<S: Sample>(data: &[S], stride: usize, coeff_shift: u32) -> (usize, i32) {
    type Half = [i16; 8];
    // Adds `v` to the sums from `at` on, the first 8 in `lo` and the others in `hi`.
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
    // The cost of sums whose weights are symmetric: sum `k` and the one `last - k` share `w[k]`.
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
    // The straight directions: 8 sums of 8 samples.
    let straight = |sums: &Half| {
        sums.iter()
            .map(|&s| i32::from(s) * i32::from(s))
            .sum::<i32>()
            * 105
    };
    // DIV_TABLE, by how many samples each sum holds; the middle sums have no mirror.
    const DIAGONAL: [i32; 8] = [840, 420, 280, 210, 168, 140, 120, 105];
    const SLANTED: [i32; 8] = [420, 210, 140, 105, 105, 105, 105, 105];
    let mut px = [[0i16; 8]; 8];
    for (i, row) in px.iter_mut().enumerate() {
        let from: &[S; 8] = data[i * stride..].first_chunk().expect("8 samples");
        for j in 0..8 {
            row[j] = (from[j].to_i16() >> coeff_shift) - 128;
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

/// What the get source sample process (§7.17.6) reads from, for one stripe.
struct Source<'a, S: Sample = u16> {
    /// The 2 deblocked rows on each side of the stripe, from the top; None outside the plane.
    above: Option<[&'a [S]; 2]>,
    below: Option<[&'a [S]; 2]>,
    /// The rows of the stripe after CDEF.
    cdef: &'a [S],
    stride: usize,
    /// Samples in a row of the plane.
    width: usize,
}

impl<'a, S: Sample> Source<'a, S> {
    /// The source samples from deblocked and CDEF planes, for the functions that take those.
    fn from_planes(
        cur: &'a Plane<S>,
        cdef: &'a Plane<S>,
        (end_x, end_y): (isize, isize),
        stripe: [isize; 2],
        b: &Region,
        y: usize,
    ) -> Self {
        let row = |y: isize| &cur.data[y.clamp(0, end_y) as usize * cur.stride..];
        Self {
            above: (stripe[0] > 0).then(|| [row(stripe[0] - 2), row(stripe[0] - 1)]),
            below: (stripe[1] < end_y).then(|| [row(stripe[1] + 1), row(stripe[1] + 2)]),
            cdef: &cdef.data[y * cdef.stride..][..b.h * cdef.stride],
            stride: cdef.stride,
            width: end_x as usize + 1,
        }
    }

    /// The row of samples that get_source_sample() reads for row `y` of the stripe.
    fn row(&self, y: isize, h: usize) -> &[S] {
        let last = h as isize - 1;
        let row = match (self.above, self.below) {
            (Some(above), _) if y < 0 => above[usize::from(y == -1)],
            (_, Some(below)) if y > last => below[usize::from(y > last + 1)],
            _ => &self.cdef[y.clamp(0, last) as usize * self.stride..],
        };
        &row[..self.width]
    }

    /// Samples `x - pad .. x + w + pad` of row `y`, the columns clamped to the plane.
    fn padded(&self, y: usize, b: &Region, pad: usize, out: &mut Vec<i32>) {
        let row = self.row(y as isize - pad as isize, b.h);
        out.clear();
        if b.x >= pad && b.x + b.w + pad <= row.len() {
            out.extend(row[b.x - pad..b.x + b.w + pad].iter().map(|&v| v.to_i32()));
        } else {
            let x = |i: usize| (b.x + i).saturating_sub(pad).min(row.len() - 1);
            out.extend((0..b.w + 2 * pad).map(|i| row[x(i)].to_i32()));
        }
    }
}

/// The columns that one restoration unit filters, and the height of the stripe.
struct Region {
    x: usize,
    w: usize,
    h: usize,
}

/// Buffers of the restoration filters, kept from one region to the next.
#[derive(Default)]
struct LrScratch {
    row: Vec<i32>,
    /// Horizontally filtered rows (Wiener), or the output of each box filter pass.
    filtered: [Vec<i32>; 2],
    /// Integral images of the samples and of their squares.
    images: [Vec<u32>; 2],
    /// A and B of the box filter.
    ab: [Vec<u32>; 2],
}

/// The Wiener filter process (§7.17.4), on a region, into the rows of `out` (and its stride).
fn wiener<S: Sample>(
    src: &Source<'_, S>,
    unit: &LrUnit,
    b: &Region,
    bit_depth: u32,
    scratch: &mut LrScratch,
    (out, stride): (&mut [S], usize),
) {
    // The rounding variables with isCompound equal to 0.
    let (round0, round1) = if bit_depth == 12 { (5, 9) } else { (3, 11) };
    let coefficients = |c: [i32; 3]| {
        let mut f = [0; 7];
        f[3] = 128;
        for i in 0..3 {
            f[i] = c[i];
            f[6 - i] = c[i];
            f[3] -= 2 * c[i];
        }
        f
    };
    let (vfilter, hfilter) = (coefficients(unit.wiener[0]), coefficients(unit.wiener[1]));
    let offset = 1 << (bit_depth + FILTER_BITS - round0 - 1);
    let limit = (1 << (bit_depth + 1 + FILTER_BITS - round0)) - 1;
    let LrScratch { row, filtered, .. } = scratch;
    let inter = &mut filtered[0];
    inter.resize((b.h + 6) * b.w, 0);
    for (r, out) in inter.chunks_exact_mut(b.w).enumerate() {
        src.padded(r, b, 3, row);
        convolve(std::array::from_fn(|t| &row[t..]), &hfilter, out, |s| {
            round2(s, round0).clamp(-offset, limit - offset)
        });
    }
    let max = (1 << bit_depth) - 1;
    for (r, out) in out.chunks_mut(stride).take(b.h).enumerate() {
        convolve(
            std::array::from_fn(|t| &inter[(r + t) * b.w..]),
            &vfilter,
            &mut out[..b.w],
            |s| S::from_i32(round2(s, round1).clamp(0, max)),
        );
    }
}

/// Applies the symmetric filter `f`, its taps reading from one slice each.
#[inline(always)]
fn convolve<T>(taps: [&[i32]; 7], f: &[i32; 7], out: &mut [T], round: impl Fn(i32) -> T) {
    let [a, b, c, d, e, g, h] = taps.map(|t| &t[..out.len()]);
    for (i, out) in out.iter_mut().enumerate() {
        *out =
            round(f[0] * (a[i] + h[i]) + f[1] * (b[i] + g[i]) + f[2] * (c[i] + e[i]) + f[3] * d[i]);
    }
}

/// Rows and columns of source samples around a region that the box filters read: one for A
/// and B, and up to two for the box.
const SGR_PAD: usize = 3;

/// The self guided filter process (§7.17.2), on a region, into the rows of `out` (and its stride).
fn self_guided<S: Sample>(
    src: &Source<'_, S>,
    unit: &LrUnit,
    b: &Region,
    bit_depth: u32,
    scratch: &mut LrScratch,
    (out, stride): (&mut [S], usize),
) {
    // Integral images of the source samples and of their squares, SGR_PAD around the region.
    let (gw, gh) = (b.w + 2 * SGR_PAD, b.h + 2 * SGR_PAD);
    // They wrap: only the sums of a box are used, and those fit.
    let LrScratch {
        row,
        filtered,
        images,
        ab,
    } = scratch;
    for image in &mut *images {
        image.clear();
        image.resize((gw + 1) * (gh + 1), 0);
    }
    let [sum, sq] = images;
    for gy in 0..gh {
        src.padded(gy, b, SGR_PAD, row);
        for (image, power) in [(&mut *sum, 1), (&mut *sq, 2)] {
            let (above, out) = image[gy * (gw + 1)..][..2 * (gw + 1)].split_at_mut(gw + 1);
            let mut total = 0u32;
            for ((out, above), &c) in out[1..].iter_mut().zip(&above[1..]).zip(&*row) {
                total = total.wrapping_add((c as u32).pow(power));
                *out = above.wrapping_add(total);
            }
        }
    }
    let set = usize::from(unit.sgr_set);
    let [w0, w1] = unit.sgr_xqd;
    let w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
    let [f0, f1] = filtered;
    let used = [
        box_filter(src, b, set, 0, bit_depth, images, ab, f0),
        box_filter(src, b, set, 1, bit_depth, images, ab, f1),
    ];
    let passes = [
        (w0, used[0].then_some(&f0[..])),
        (w2, used[1].then_some(&f1[..])),
    ];
    let max = (1 << bit_depth) - 1;
    row.resize(b.w, 0);
    for (i, out) in out.chunks_mut(stride).take(b.h).enumerate() {
        let src_row = &src.cdef[i * src.stride + b.x..][..b.w];
        for (v, &sample) in row.iter_mut().zip(src_row) {
            *v = sample.to_i32() << (SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
        }
        for (weight, filtered) in &passes {
            let Some(filtered) = filtered else { continue };
            for ((v, &sample), f) in row.iter_mut().zip(src_row).zip(&filtered[i * b.w..][..b.w]) {
                *v += weight * (f - (sample.to_i32() << SGRPROJ_RST_BITS));
            }
        }
        for (out, &v) in out[..b.w].iter_mut().zip(&*row) {
            *out = S::from_i32(round2(v, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS).clamp(0, max));
        }
    }
}

fn round2_u32(x: u32, n: u32) -> u32 {
    (x + ((1 << n) >> 1)) >> n
}

const SGR_X_BY_X: [u32; 256] = {
    let mut table = [0u32; 256];
    table[0] = 1;
    let mut z = 1usize;
    while z < 255 {
        table[z] = ((z as u32) << SGRPROJ_SGR_BITS) + (z as u32) / 2;
        table[z] /= (z as u32) + 1;
        z += 1;
    }
    table[255] = 256;
    table
};

/// The box filter process (§7.17.3), into `f`; false when the pass is unused. `sum` and `sq` are
/// the integral images of `self_guided()`.
#[allow(clippy::too_many_arguments)] // Buffers of the caller.
fn box_filter<S: Sample>(
    src: &Source<'_, S>,
    b: &Region,
    set: usize,
    pass: usize,
    bit_depth: u32,
    [sum, sq]: &[Vec<u32>; 2],
    [aa, bb]: &mut [Vec<u32>; 2],
    f: &mut Vec<i32>,
) -> bool {
    let r = usize::from(SGR_PARAMS[set][pass * 2]);
    if r == 0 {
        return false;
    }
    let eps = u32::from(SGR_PARAMS[set][pass * 2 + 1]);
    let n = ((2 * r + 1) * (2 * r + 1)) as u32;
    let n2e = n * n * eps;
    let s = ((1 << SGRPROJ_MTABLE_BITS) + n2e / 2) / n2e;
    let one_over_n = ((1 << SGRPROJ_RECIP_BITS) + n / 2) / n;
    let gw = b.w + 2 * SGR_PAD + 1;
    let d = 2 * r + 1;
    let bd_shift = bit_depth - 8;
    // A and B, with one extra sample on each side.
    let (aw, ah) = (b.w + 2, b.h + 2);
    aa.resize(aw * ah, 0);
    bb.resize(aw * ah, 0);
    // Pass 0 only samples even rows (`(i + dy) & 1 == 0`) in the blend below.
    let row_step = if pass == 0 { 2 } else { 1 };
    for i in (0..ah).step_by(row_step) {
        let first = (i + SGR_PAD - 1 - r) * gw + SGR_PAD - 1 - r;
        // The sums of the boxes, from an integral image.
        let boxes = |image: &[u32], out: &mut [u32]| {
            let (top, bottom) = (
                &image[first..][..aw + d],
                &image[first + d * gw..][..aw + d],
            );
            let top = top[..aw].iter().zip(&top[d..]);
            let bottom = bottom[..aw].iter().zip(&bottom[d..]);
            for ((out, (tl, tr)), (bl, br)) in out.iter_mut().zip(top).zip(bottom) {
                *out = br.wrapping_sub(*tr).wrapping_sub(*bl).wrapping_add(*tl);
            }
        };
        let (aa, bb) = (&mut aa[i * aw..][..aw], &mut bb[i * aw..][..aw]);
        boxes(sq, aa);
        boxes(sum, bb);
        for (a, &mut total) in aa.iter_mut().zip(&mut *bb) {
            let d = round2_u32(total, bd_shift);
            let p = (round2_u32(*a, 2 * bd_shift) * n).saturating_sub(d * d);
            *a = round2_u32(p.wrapping_mul(s), SGRPROJ_MTABLE_BITS).min(255);
        }
        for a in &mut *aa {
            *a = SGR_X_BY_X[*a as usize & 255];
        }
        for (a, total) in aa.iter().zip(bb) {
            let b = ((1 << SGRPROJ_SGR_BITS) - a) * *total * one_over_n;
            *total = round2_u32(b, SGRPROJ_RECIP_BITS);
        }
    }
    f.resize(b.w * b.h, 0);
    if pass == 0 {
        for i in 0..b.h {
            let row = &src.cdef[i * src.stride + b.x..][..b.w];
            let out_row = &mut f[i * b.w..(i + 1) * b.w];
            if i & 1 == 0 {
                let aa0 = &aa[i * aw..][..aw];
                let aa2 = &aa[(i + 2) * aw..][..aw];
                let bb0 = &bb[i * aw..][..aw];
                let bb2 = &bb[(i + 2) * aw..][..aw];
                let rshift = SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS;
                for j in 0..b.w {
                    let a = 5 * (aa0[j] + aa0[j + 2] + aa2[j] + aa2[j + 2])
                        + 6 * (aa0[j + 1] + aa2[j + 1]);
                    let total = 5 * (bb0[j] + bb0[j + 2] + bb2[j] + bb2[j + 2])
                        + 6 * (bb0[j + 1] + bb2[j + 1]);
                    out_row[j] = round2_u32(a * u32::from(row[j].to_u16()) + total, rshift) as i32;
                }
            } else {
                let aa1 = &aa[(i + 1) * aw..][..aw];
                let bb1 = &bb[(i + 1) * aw..][..aw];
                let rshift = SGRPROJ_SGR_BITS + 4 - SGRPROJ_RST_BITS;
                for j in 0..b.w {
                    let a = 5 * (aa1[j] + aa1[j + 2]) + 6 * aa1[j + 1];
                    let total = 5 * (bb1[j] + bb1[j + 2]) + 6 * bb1[j + 1];
                    out_row[j] = round2_u32(a * u32::from(row[j].to_u16()) + total, rshift) as i32;
                }
            }
        }
    } else {
        let rshift = SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS;
        for i in 0..b.h {
            let row = &src.cdef[i * src.stride + b.x..][..b.w];
            let out_row = &mut f[i * b.w..(i + 1) * b.w];
            let aa0 = &aa[i * aw..][..aw];
            let aa1 = &aa[(i + 1) * aw..][..aw];
            let aa2 = &aa[(i + 2) * aw..][..aw];
            let bb0 = &bb[i * aw..][..aw];
            let bb1 = &bb[(i + 1) * aw..][..aw];
            let bb2 = &bb[(i + 2) * aw..][..aw];
            for j in 0..b.w {
                let a = 3 * (aa0[j] + aa0[j + 2] + aa2[j] + aa2[j + 2])
                    + 4 * (aa0[j + 1] + aa1[j] + aa1[j + 1] + aa1[j + 2] + aa2[j + 1]);
                let total = 3 * (bb0[j] + bb0[j + 2] + bb2[j] + bb2[j + 2])
                    + 4 * (bb0[j + 1] + bb1[j] + bb1[j + 1] + bb1[j + 2] + bb2[j + 1]);
                out_row[j] = round2_u32(a * u32::from(row[j].to_u16()) + total, rshift) as i32;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Every edge is in exactly one run, whose edges all have its filter, and the edges of a row
    /// of vertical ones come from left to right.
    #[test]
    fn runs_cover_every_edge_once() {
        for (pass, (sx, sy)) in [
            (0, (0, 0)),
            (1, (0, 0)),
            (0, (1, 1)),
            (1, (1, 1)),
            (0, (1, 0)),
        ] {
            // More than `UNITS` columns.
            let (rows, cols) = (4..35, 8..181);
            let (dx, dy) = (1 << sx, 1 << sy);
            let edge = |row: usize, col: usize| ((row * 7 / 16 + col / 8) % 4) as u8;
            let mut want = std::collections::HashMap::new();
            for row in rows.clone().step_by(dy) {
                for col in cols.clone().step_by(dx).filter(|&col| edge(row, col) != 0) {
                    want.insert((row, col), edge(row, col));
                }
            }
            let find = |row, col, units| {
                std::array::from_fn(|i| {
                    if i < units {
                        edge(row, col + i * dx)
                    } else {
                        0
                    }
                })
            };
            let mut last = [0; 64];
            for_each_run(pass, rows, cols, (sx, sy), find, |row, col, units, edge| {
                for i in 0..units {
                    let (row, col) = if pass == 0 {
                        (row + i * dy, col)
                    } else {
                        (row, col + i * dx)
                    };
                    assert_eq!(want.remove(&(row, col)), Some(edge), "{row}, {col}");
                    assert!(last[row] < col);
                    last[row] = col;
                }
            });
            assert!(want.is_empty(), "pass {pass}: {want:?}");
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

    /// The largest samples do not overflow the 16 bits of the filters, up to 12 bits.
    #[test]
    fn flat_samples_do_not_change() {
        for bit_depth in [8, 10, 12] {
            let max = (1 << bit_depth) - 1;
            for sample in [0, max] {
                let mut v = [[sample; LINES]; 14];
                assert!(filter_lines::<7, 14, u16>(
                    &mut v,
                    LINES,
                    Strength::new(63, 0),
                    bit_depth
                ));
                assert_eq!(v, [[sample; LINES]; 14]);
            }
        }
    }

    /// The filters for 8 bits give the same samples in 16 bits.
    #[test]
    fn filters_of_8_bits_match_the_others() {
        fn check<const H: usize, const L: usize>(
            sample: &mut impl FnMut(usize) -> u8,
        ) -> [bool; 2] {
            let mut narrow: [[u8; LINES]; L] =
                std::array::from_fn(|i| std::array::from_fn(|_| sample(i / H)));
            let mut wide = narrow.map(|v| v.map(u16::from));
            let before = narrow;
            let (lvl, lines) = (
                i32::from(sample(0)) & 63,
                4 * (1 + usize::from(sample(0)) % 4),
            );
            let strength = Strength::new(lvl, 0);
            let changed = filter_lines::<H, L, u8>(&mut narrow, lines, strength, 8);
            let strength = Strength::new(lvl, 0);
            assert_eq!(
                changed,
                filter_lines::<H, L, u16>(&mut wide, lines, strength, 8)
            );
            assert_eq!(narrow.map(|v| v.map(u16::from)), wide);
            assert!((0..L).all(|i| narrow[i][lines..] == before[i][lines..]));
            [changed, !changed]
        }
        let mut seed = 1u32;
        let mut random = move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed >> 16
        };
        let mut seen = [false; 2];
        for round in 0..4000 {
            // From flat sides to noise, and near the extremes, where sums saturate.
            let noise = [1, 2, 4, 16, 256][round % 5];
            let sides = [random(), random() % 24].map(|v| v as u8);
            let mut sample = |side: usize| {
                let base = if side == 0 {
                    sides[0]
                } else {
                    sides[0].wrapping_add(sides[1])
                };
                base.saturating_add((random() % noise) as u8)
            };
            for found in [
                check::<2, 4>(&mut sample),
                check::<3, 6>(&mut sample),
                check::<4, 8>(&mut sample),
                check::<7, 14>(&mut sample),
            ] {
                seen = [seen[0] | found[0], seen[1] | found[1]];
            }
        }
        assert_eq!(seen, [true; 2]);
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
                rows(&patch, at, f, taps, &mut patch_out, 8, h);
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
}
