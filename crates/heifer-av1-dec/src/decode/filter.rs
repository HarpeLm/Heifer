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
                let (sx, sy) = self.sub(plane);
                for row in rows.step_by(1 << sy) {
                    for cols in self.columns_left(pass, row) {
                        let mut col = cols.start;
                        while col < cols.end {
                            col += self
                                .deblock_edge(plane, pass, row, col, band, &levels, &strengths)
                                << sx;
                        }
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
            let (sx, sy) = self.sub(plane);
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
                    for row in (start..(start + 16).min(rows.end)).step_by(1 << sy) {
                        if pass == 1 && row == rows.start {
                            continue;
                        }
                        let mut col = first_col;
                        while col < end {
                            col += self.deblock_edge(
                                plane, pass, row, col, &mut band, &levels, &strengths,
                            ) << sx;
                        }
                    }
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

    /// The edge loop filter process (§7.14.2), on the samples of `band`. Returns how many units of
    /// the plane to move by: there is no other edge before.
    #[allow(clippy::too_many_arguments)]
    fn deblock_edge(
        &self,
        plane: usize,
        pass: usize,
        row: usize,
        col: usize,
        band: &mut Band<'_, S>,
        levels: &Option<[i32; 4]>,
        strengths: &[Strength; 64],
    ) -> usize {
        let (sx, sy) = self.sub(plane);
        let (dx, dy) = if pass == 0 { (1, 0) } else { (0, 1) };
        let (x, y) = (col * 4, row * 4);
        let (row, col) = (row | sy, col | sx);
        if x >= self.fh.frame_width as usize || y >= self.fh.frame_height as usize {
            return 1;
        }
        let (xp, yp) = (x >> sx, y >> sy);
        let lf_at = |row: usize, col: usize| {
            ((row - self.mi_row0) >> sy) * self.mi_stride + ((col - self.mi_col0) >> sx)
        };
        let tx = usize::from(self.lf_tx_sizes[plane][lf_at(row, col)]);
        let width = usize::from(TX_WIDTH[tx]) / 4;
        let (pos, tx_len) = if pass == 0 {
            (xp, TX_WIDTH[tx])
        } else {
            (yp, TX_HEIGHT[tx])
        };
        if pos == 0 || (pos & (usize::from(tx_len) - 1)) != 0 {
            return width;
        }
        // Along an edge (pass 1), the transforms above may be narrower.
        let next = if pass == 0 { width } else { 1 };
        let (prev_row, prev_col) = (row - (dy << sy), col - (dx << sx));
        let prev_tx = usize::from(self.lf_tx_sizes[plane][lf_at(prev_row, prev_col)]);
        let prev_tx_len = if pass == 0 {
            TX_WIDTH[prev_tx]
        } else {
            TX_HEIGHT[prev_tx]
        };
        // Inside a skipped inter block, only prediction block edges are filtered.
        if !self.fh.is_intra() {
            let mi = self.mi(row, col);
            if self.skips[mi] && self.ref_frames[mi][0] > INTRA_FRAME {
                let size = usize::from(SUBSAMPLED_SIZE[usize::from(self.mi_sizes[mi])][sx][sy]);
                let block_len = if pass == 0 {
                    4 * usize::from(NUM_4X4_BLOCKS_WIDE[size])
                } else {
                    4 * usize::from(NUM_4X4_BLOCKS_HIGH[size])
                };
                if (pos & (block_len - 1)) != 0 {
                    return next;
                }
            }
        }
        let base = usize::from(tx_len.min(prev_tx_len));
        let filter_size = base.min(if plane == 0 { 16 } else { 8 });
        let lvl = match levels {
            Some(levels) => levels[if plane == 0 { pass } else { plane + 1 }],
            None => match self.filter_level(row, col, plane, pass) {
                0 => self.filter_level(prev_row, prev_col, plane, pass),
                lvl => lvl,
            },
        };
        if lvl == 0 {
            return next;
        }
        apply_deblock_samples(
            band,
            xp - ((self.mi_col0 * 4) >> sx),
            yp,
            pass,
            filter_size,
            plane,
            &strengths[(lvl as usize) & 63],
            self.bit_depth,
        );
        next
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
            let mut windows: Vec<Vec<S>> = bands
                .iter()
                .enumerate()
                .map(|(plane, band)| {
                    let k = first / 16 * 4 * band.stride;
                    let mut window = vec![S::ZERO; ((8 >> self.sub(plane).1) + 4) * band.stride];
                    let len = window.len();
                    // Where the next row of blocks finds the rows above it.
                    window[len - 4 * band.stride..][..2 * band.stride]
                        .copy_from_slice(&edges[plane][k..][..2 * band.stride]);
                    window
                })
                .collect();
            for r in (first..end).step_by(2) {
                for (plane, (window, band)) in windows.iter_mut().zip(&bands).enumerate() {
                    let stride = band.stride;
                    let above = window.len() - 4 * stride;
                    window.copy_within(above..above + 2 * stride, 0);
                    let window = &mut window[2 * stride..];
                    let own = &band.data[(((r - first) * 4) >> self.sub(plane).1) * stride..];
                    let own = &own[..own.len().min(window.len())];
                    window[..own.len()].copy_from_slice(own);
                    let below = &edges[plane][(first / 16 * 4 + 6) * stride..][..2 * stride];
                    let missing = window.len() - own.len();
                    if missing == below.len() {
                        window[own.len()..].copy_from_slice(below);
                    }
                }
                for c in (0..self.mi_cols).step_by(2) {
                    let idx = self.cdef_idx[(r >> 4) * stride + (c >> 4)];
                    if idx == -1 {
                        continue;
                    }
                    let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
                        .iter()
                        .all(|&(r, c)| self.skips[self.mi(r, c)]);
                    if !skip {
                        self.cdef_block(&windows, r, c, idx as usize, &mut bands);
                    }
                }
            }
        });
        self.planes = planes;
    }

    /// The CDEF block process (§7.15.1), after the copy, into `bands`. The rows of `src` start 2
    /// above the block.
    fn cdef_block(
        &self,
        src: &[Vec<S>],
        r: usize,
        c: usize,
        idx: usize,
        bands: &mut [Band<'_, S>],
    ) {
        let cdef = self.fh.cdef;
        let coeff_shift = self.bit_depth - 8;
        // Only the primary taps follow the direction.
        let (y_dir, var) = if cdef.y_pri_strength[idx] == 0 && cdef.uv_pri_strength[idx] == 0 {
            (0, 0)
        } else {
            let stride = bands[0].stride;
            cdef_direction(&src[0][2 * stride + c * 4..], stride, coeff_shift)
        };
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
        let damping = u32::from(cdef.damping) + coeff_shift;
        self.cdef_filter(&src[0], &mut bands[0], 0, r, c, [pri, sec], damping, dir);
        if self.num_planes == 1 {
            return;
        }
        let pri = i32::from(cdef.uv_pri_strength[idx]) << coeff_shift;
        let sec = i32::from(cdef.uv_sec_strength[idx]) << coeff_shift;
        let dir = if pri == 0 {
            0
        } else {
            CDEF_UV_DIR[self.sub_x][self.sub_y][y_dir]
        };
        for (plane, band) in bands.iter_mut().enumerate().skip(1) {
            self.cdef_filter(&src[plane], band, plane, r, c, [pri, sec], damping - 1, dir);
        }
    }

    /// The CDEF filter process (§7.15.3).
    #[allow(clippy::too_many_arguments)]
    fn cdef_filter(
        &self,
        src: &[S],
        band: &mut Band<'_, S>,
        plane: usize,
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
        let out = &mut band.data[(y0 - band.first) * stride + x0..];
        if x0 >= 2 && y0 >= 2 && x0 + w + 2 <= max_x && y0 + h + 2 <= max_y {
            let offset = |d: usize, k: usize| {
                let [oy, ox] = CDEF_DIRECTIONS[d & 7][k];
                oy * stride as isize + ox
            };
            let offsets = [0, 1].map(|k| [offset(dir, k), offset(dir + 6, k), offset(dir + 2, k)]);
            dispatch_cdef_rows(
                w,
                src,
                2 * stride + x0,
                stride,
                &offsets,
                [&pri, &sec],
                out,
                stride,
                h,
            );
        } else {
            let mut buf = [UNAVAILABLE as u16; CDEF_BUF * CDEF_BUF];
            let (x_lo, x_hi) = (x0.max(2) - 2, (x0 + w + 2).min(max_x));
            for y in y0.max(2) - 2..(y0 + h + 2).min(max_y) {
                let to = (y + 2 - y0) * CDEF_BUF + x_lo + 2 - x0;
                let row = &src[(y + 2 - y0) * stride..];
                for (d, &s) in buf[to..][..x_hi - x_lo].iter_mut().zip(&row[x_lo..x_hi]) {
                    *d = s.to_u16();
                }
            }
            let offset = |d: usize, k: usize| {
                let [oy, ox] = CDEF_DIRECTIONS[d & 7][k];
                oy * CDEF_BUF as isize + ox
            };
            let offsets = [0, 1].map(|k| [offset(dir, k), offset(dir + 6, k), offset(dir + 2, k)]);
            dispatch_cdef_rows(
                w,
                &buf,
                2 * CDEF_BUF + 2,
                CDEF_BUF,
                &offsets,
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

#[allow(clippy::too_many_arguments)]
fn apply_deblock_samples<S: Sample>(
    band: &mut Band<'_, S>,
    xp: usize,
    yp: usize,
    pass: usize,
    filter_size: usize,
    plane: usize,
    strength: &Strength,
    bit_depth: u32,
) {
    let stride = band.stride;
    let pos = (yp - band.first) * stride + xp;
    let d = &mut *band.data;
    match (pass, filter_size, plane) {
        (0, 4, _) => filter_edge::<2, 4, true, S>(d, pos, stride, strength, bit_depth),
        (0, _, 1..) => filter_edge::<3, 6, true, S>(d, pos, stride, strength, bit_depth),
        (0, 8, _) => filter_edge::<4, 8, true, S>(d, pos, stride, strength, bit_depth),
        (0, ..) => filter_edge::<7, 14, true, S>(d, pos, stride, strength, bit_depth),
        (_, 4, _) => filter_edge::<2, 4, false, S>(d, pos, stride, strength, bit_depth),
        (_, _, 1..) => filter_edge::<3, 6, false, S>(d, pos, stride, strength, bit_depth),
        (_, 8, _) => filter_edge::<4, 8, false, S>(d, pos, stride, strength, bit_depth),
        _ => filter_edge::<7, 14, false, S>(d, pos, stride, strength, bit_depth),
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
    let starts: Vec<usize> = (0..planes[0].data.len() / planes[0].stride)
        .step_by(64)
        .collect();
    let edge =
        |plane: usize, pass: usize, row: usize, col: usize, band: &mut Band<'_, S>| -> usize {
            let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
            let (dx, dy) = if pass == 0 { (1, 0) } else { (0, 1) };
            let (x, y) = (col * 4, row * 4);
            let (row, col) = (row | sy, col | sx);
            if x >= width || y >= height {
                return 1;
            }
            let (xp, yp) = (x >> sx, y >> sy);
            let tx = usize::from(lf_tx_sizes[plane][(row >> sy) * mi_stride + (col >> sx)]);
            let w_units = usize::from(TX_WIDTH[tx]) / 4;
            let (pos, tx_len) = if pass == 0 {
                (xp, TX_WIDTH[tx])
            } else {
                (yp, TX_HEIGHT[tx])
            };
            if pos == 0 || (pos & (usize::from(tx_len) - 1)) != 0 {
                return w_units;
            }
            let next = if pass == 0 { w_units } else { 1 };
            let (prev_row, prev_col) = (row - (dy << sy), col - (dx << sx));
            let prev_tx =
                usize::from(lf_tx_sizes[plane][(prev_row >> sy) * mi_stride + (prev_col >> sx)]);
            let prev_tx_len = if pass == 0 {
                TX_WIDTH[prev_tx]
            } else {
                TX_HEIGHT[prev_tx]
            };
            if let Some((skips, is_inters, mi_sizes)) = inter_skip {
                let mi = row * mi_stride + col;
                if skips[mi] && is_inters[mi] {
                    let size = usize::from(SUBSAMPLED_SIZE[usize::from(mi_sizes[mi])][sx][sy]);
                    let block_len = if pass == 0 {
                        4 * usize::from(NUM_4X4_BLOCKS_WIDE[size])
                    } else {
                        4 * usize::from(NUM_4X4_BLOCKS_HIGH[size])
                    };
                    if (pos & (block_len - 1)) != 0 {
                        return next;
                    }
                }
            }
            let lvl = i32::from(level[if plane == 0 { pass } else { plane + 1 }]);
            if lvl == 0 {
                return next;
            }
            let filter_size =
                usize::from(tx_len.min(prev_tx_len)).min(if plane == 0 { 16 } else { 8 });
            let sharpness = i32::from(sharpness);
            let strengths: [Strength; 64] =
                std::array::from_fn(|l| Strength::new(l as i32, sharpness));
            apply_deblock_samples(
                band,
                xp,
                yp,
                pass,
                filter_size,
                plane,
                &strengths[(lvl as usize) & 63],
                bit_depth,
            );
            next
        };
    let filtered = |plane: usize| plane == 0 || level[1 + plane] != 0;
    let run_edges =
        |plane: usize, pass: usize, band: &mut Band<'_, S>, rows: std::ops::Range<usize>| {
            let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
            for row in rows.step_by(1 << sy) {
                let mut col = 0;
                while col < mi_cols {
                    col += edge(plane, pass, row, col, band) << sx;
                }
            }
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
        let offset = |d: usize, k: usize| {
            let [oy, ox] = CDEF_DIRECTIONS[d & 7][k];
            oy * src.stride as isize + ox
        };
        let offsets = [0, 1].map(|k| [offset(dir, k), offset(dir + 6, k), offset(dir + 2, k)]);
        dispatch_cdef_rows(
            w,
            &src.data[..],
            y0 * src.stride + x0,
            src.stride,
            &offsets,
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
        let offset = |d: usize, k: usize| {
            let [oy, ox] = CDEF_DIRECTIONS[d & 7][k];
            oy * CDEF_BUF as isize + ox
        };
        let offsets = [0, 1].map(|k| [offset(dir, k), offset(dir + 6, k), offset(dir + 2, k)]);
        dispatch_cdef_rows(
            w,
            &buf,
            2 * CDEF_BUF + 2,
            CDEF_BUF,
            &offsets,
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
    limit: i32,
    blimit: i32,
    thresh: i32,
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
            limit,
            blimit: 2 * (lvl + 2) + limit,
            thresh: lvl >> 4,
        }
    }
}

/// Integer lane width for loop-filter arithmetic (`i16` for 8-bit, `i32` for 10/12-bit).
trait DeblockInt:
    Copy
    + Ord
    + std::ops::Add<Output = Self>
    + std::ops::Sub<Output = Self>
    + std::ops::BitAnd<Output = Self>
    + std::ops::BitOr<Output = Self>
    + std::ops::Not<Output = Self>
    + std::ops::Shr<u32, Output = Self>
    + std::ops::Shl<u32, Output = Self>
{
    const ZERO: Self;
    fn from_i32(v: i32) -> Self;
    fn from_sample<S: Sample>(s: S) -> Self;
    fn to_sample<S: Sample>(self) -> S;
    fn abs_val(self) -> Self;
    fn mul3(self) -> Self;
    fn at_most_mask(self, b: Self) -> Self;
}

impl DeblockInt for i16 {
    const ZERO: Self = 0;
    #[inline(always)]
    fn from_i32(v: i32) -> Self {
        v as i16
    }
    #[inline(always)]
    fn from_sample<S: Sample>(s: S) -> Self {
        let v: i32 = s.into();
        v as i16
    }
    #[inline(always)]
    fn to_sample<S: Sample>(self) -> S {
        S::from_i32(i32::from(self))
    }
    #[inline(always)]
    fn abs_val(self) -> Self {
        self.abs()
    }
    #[inline(always)]
    fn mul3(self) -> Self {
        self * 3
    }
    #[inline(always)]
    fn at_most_mask(self, b: Self) -> Self {
        -i16::from(self <= b)
    }
}

impl DeblockInt for i32 {
    const ZERO: Self = 0;
    #[inline(always)]
    fn from_i32(v: i32) -> Self {
        v
    }
    #[inline(always)]
    fn from_sample<S: Sample>(s: S) -> Self {
        s.into()
    }
    #[inline(always)]
    fn to_sample<S: Sample>(self) -> S {
        S::from_i32(self)
    }
    #[inline(always)]
    fn abs_val(self) -> Self {
        self.abs()
    }
    #[inline(always)]
    fn mul3(self) -> Self {
        self * 3
    }
    #[inline(always)]
    fn at_most_mask(self, b: Self) -> Self {
        -i32::from(self <= b)
    }
}

/// One value for each of the 4 lines that cross an edge. The helpers are always inlined, since
/// the filters only vectorize as a whole.
type V4<T> = [T; 4];

#[inline(always)]
fn add<T: DeblockInt>(a: V4<T>, b: V4<T>) -> V4<T> {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]]
}

#[inline(always)]
fn sub<T: DeblockInt>(a: V4<T>, b: V4<T>) -> V4<T> {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]]
}

#[inline(always)]
fn and<T: DeblockInt>(a: V4<T>, b: V4<T>) -> V4<T> {
    [a[0] & b[0], a[1] & b[1], a[2] & b[2], a[3] & b[3]]
}

/// The largest of `max` and the distance between `a` and `b`.
#[inline(always)]
fn farthest<T: DeblockInt>(max: V4<T>, a: V4<T>, b: V4<T>) -> V4<T> {
    let d = sub(a, b);
    [
        d[0].abs_val().max(max[0]),
        d[1].abs_val().max(max[1]),
        d[2].abs_val().max(max[2]),
        d[3].abs_val().max(max[3]),
    ]
}

/// All ones where `a` is at most `b`.
#[inline(always)]
fn at_most<T: DeblockInt>(a: V4<T>, b: T) -> V4<T> {
    [
        a[0].at_most_mask(b),
        a[1].at_most_mask(b),
        a[2].at_most_mask(b),
        a[3].at_most_mask(b),
    ]
}

/// Where samples `from..to` on both sides are within `one` of the ones next to the edge.
#[inline(always)]
fn flat<const H: usize, const L: usize, T: DeblockInt>(
    v: &[V4<T>; L],
    from: usize,
    to: usize,
    one: T,
) -> V4<T> {
    let mut far = [T::ZERO; 4];
    let mut k = from;
    while k < to {
        far = farthest(farthest(far, v[H - 1 - k], v[H - 1]), v[H + k], v[H]);
        k += 1;
    }
    at_most(far, one)
}

/// The sample filtering process (§7.14.6) on the 4 lines that cross the edge before `pos`, with
/// the `H` samples on each side (`L` in all) that it reads. `VERTICAL` edges cross rows.
fn filter_edge<const H: usize, const L: usize, const VERTICAL: bool, S: Sample>(
    d: &mut [S],
    pos: usize,
    stride: usize,
    st: &Strength,
    bit_depth: u32,
) {
    if bit_depth == 8 {
        filter_edge_impl::<H, L, VERTICAL, S, i16>(d, pos, stride, st, bit_depth);
    } else {
        filter_edge_impl::<H, L, VERTICAL, S, i32>(d, pos, stride, st, bit_depth);
    }
}

fn filter_edge_impl<
    const H: usize,
    const L: usize,
    const VERTICAL: bool,
    S: Sample,
    T: DeblockInt,
>(
    d: &mut [S],
    pos: usize,
    stride: usize,
    st: &Strength,
    bit_depth: u32,
) {
    let mut v = [[T::ZERO; 4]; L];
    let (load_lo, load_hi) = if H == 7 { (3, 11) } else { (0, L) };
    let d = if VERTICAL {
        let d = &mut d[pos - H..][..3 * stride + L];
        let (r0, rest) = d.split_at_mut(stride);
        let (r1, rest) = rest.split_at_mut(stride);
        let (r2, r3) = rest.split_at_mut(stride);
        for k in load_lo..load_hi {
            v[k] = [
                T::from_sample(r0[k]),
                T::from_sample(r1[k]),
                T::from_sample(r2[k]),
                T::from_sample(r3[k]),
            ];
        }
        d
    } else {
        let d = &mut d[pos - H * stride..][..(L - 1) * stride + 4];
        for (k, v) in v[load_lo..load_hi].iter_mut().enumerate() {
            let line = &d[(load_lo + k) * stride..][..4];
            *v = [
                T::from_sample(line[0]),
                T::from_sample(line[1]),
                T::from_sample(line[2]),
                T::from_sample(line[3]),
            ];
        }
        d
    };
    let (q0, p0) = (H, H - 1);
    let shift = bit_depth - 8;
    let (limit, blimit) = (
        T::from_i32(st.limit << shift),
        T::from_i32(st.blimit << shift),
    );
    let inner = farthest(farthest([T::ZERO; 4], v[p0 - 1], v[p0]), v[q0 + 1], v[q0]);
    let mut outer = inner;
    for k in 2..H.min(4) {
        outer = farthest(outer, v[p0 - k], v[p0 - k + 1]);
        outer = farthest(outer, v[q0 + k], v[q0 + k - 1]);
    }
    let (near, next) = (sub(v[p0], v[q0]), sub(v[p0 - 1], v[q0 + 1]));
    let mut across = [T::ZERO; 4];
    for k in 0..4 {
        across[k] = (near[k].abs_val() << 1) + (next[k].abs_val() >> 1);
    }
    let mask = and(at_most(outer, limit), at_most(across, blimit));
    if mask == [T::ZERO; 4] {
        return;
    }
    let one = T::from_i32(1 << shift);
    let flat_mask = if H == 2 {
        [T::ZERO; 4]
    } else {
        and(mask, flat::<H, L, T>(&v, 1, H.min(4), one))
    };
    if H == 7 && flat_mask != [T::ZERO; 4] {
        if VERTICAL {
            let (r0, rest) = d.split_at_mut(stride);
            let (r1, rest) = rest.split_at_mut(stride);
            let (r2, r3) = rest.split_at_mut(stride);
            for k in 0..3 {
                v[k] = [
                    T::from_sample(r0[k]),
                    T::from_sample(r1[k]),
                    T::from_sample(r2[k]),
                    T::from_sample(r3[k]),
                ];
            }
            for k in 11..14 {
                v[k] = [
                    T::from_sample(r0[k]),
                    T::from_sample(r1[k]),
                    T::from_sample(r2[k]),
                    T::from_sample(r3[k]),
                ];
            }
        } else {
            for (k, v) in v[..3].iter_mut().enumerate() {
                let line = &d[k * stride..][..4];
                *v = [
                    T::from_sample(line[0]),
                    T::from_sample(line[1]),
                    T::from_sample(line[2]),
                    T::from_sample(line[3]),
                ];
            }
            for (k, v) in v[11..].iter_mut().enumerate() {
                let line = &d[(11 + k) * stride..][..4];
                *v = [
                    T::from_sample(line[0]),
                    T::from_sample(line[1]),
                    T::from_sample(line[2]),
                    T::from_sample(line[3]),
                ];
            }
        }
    }
    let mut out = v;
    if flat_mask != mask {
        // The narrow filter process.
        let (lo, hi) = (
            T::from_i32(-(1 << (bit_depth - 1))),
            T::from_i32((1 << (bit_depth - 1)) - 1),
        );
        let off = T::from_i32(0x80 << shift);
        let not_hev = at_most(inner, T::from_i32(st.thresh << shift));
        let three = T::from_i32(3);
        let four = T::from_i32(4);
        let one_t = T::from_i32(1);
        for k in 0..4 {
            let (ps1, ps0) = (v[p0 - 1][k] - off, v[p0][k] - off);
            let (qs0, qs1) = (v[q0][k] - off, v[q0 + 1][k] - off);
            let filter = (ps1 - qs1).clamp(lo, hi) & !not_hev[k];
            let filter = (filter + (qs0 - ps0).mul3()).clamp(lo, hi) & mask[k];
            let filter1 = (filter + four).clamp(lo, hi) >> 3;
            let filter2 = (filter + three).clamp(lo, hi) >> 3;
            out[q0][k] = (qs0 - filter1).clamp(lo, hi) + off;
            out[p0][k] = (ps0 + filter2).clamp(lo, hi) + off;
            let filter = ((filter1 + one_t) >> 1) & not_hev[k];
            out[q0 + 1][k] = (qs1 - filter).clamp(lo, hi) + off;
            out[p0 - 1][k] = (ps1 + filter).clamp(lo, hi) + off;
        }
    }
    let (mut write_lo, mut write_hi) = (p0 - 1, q0 + 2);
    if flat_mask != [T::ZERO; 4] {
        if H == 3 {
            wide::<2, 1, 3, T>(&v, &mut out, flat_mask);
            write_lo = 1;
            write_hi = 5;
        } else {
            wide::<3, 0, 3, T>(&v, &mut out, flat_mask);
            write_lo = H - 3;
            write_hi = H + 3;
        }
        if H == 7 {
            let flat_mask = and(flat_mask, flat::<H, L, T>(&v, 4, 7, one));
            if flat_mask != [T::ZERO; 4] {
                wide::<6, 1, 4, T>(&v, &mut out, flat_mask);
                write_lo = 1;
                write_hi = 13;
            }
        }
    }
    if VERTICAL {
        let (r0, rest) = d.split_at_mut(stride);
        let (r1, rest) = rest.split_at_mut(stride);
        let (r2, r3) = rest.split_at_mut(stride);
        for (k, v) in out[write_lo..write_hi].iter().enumerate() {
            let idx = write_lo + k;
            r0[idx] = v[0].to_sample();
            r1[idx] = v[1].to_sample();
            r2[idx] = v[2].to_sample();
            r3[idx] = v[3].to_sample();
        }
    } else {
        for (k, v) in out[write_lo..write_hi].iter().enumerate() {
            let line = [
                v[0].to_sample(),
                v[1].to_sample(),
                v[2].to_sample(),
                v[3].to_sample(),
            ];
            d[(write_lo + k) * stride..][..4].copy_from_slice(&line);
        }
    }
}

/// The wide filter process, where `mask` is set: each sample becomes the average of the `2N + 1`
/// around it, the nearest `2 * N2 + 1` counted twice.
#[inline(always)]
fn wide<const N: usize, const N2: usize, const LOG2: u32, T: DeblockInt>(
    v: &[V4<T>],
    out: &mut [V4<T>],
    mask: V4<T>,
) {
    let first = v.len() / 2 - N - 1;
    let v = &v[first..][..2 * N + 2];
    let out = &mut out[first..][..2 * N + 2];
    let last = 2 * N + 1;
    let mut sum = [T::ZERO; 4];
    for _ in 0..N {
        sum = add(sum, v[0]);
    }
    for &v in &v[1..N + 2] {
        sum = add(sum, v);
    }
    let round = T::from_i32(1 << (LOG2 - 1));
    for i in 1..last {
        let mut total = add(sum, v[i]);
        if N2 == 1 {
            total = add(add(total, v[i - 1]), v[i + 1]);
        }
        for k in 0..4 {
            let filtered = (total[k] + round) >> LOG2;
            out[i][k] = (filtered & mask[k]) | (out[i][k] & !mask[k]);
        }
        sum = sub(add(sum, v[(i + 1 + N).min(last)]), v[i.saturating_sub(N)]);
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
    offsets: &[[isize; 3]; 2],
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
    rows(from, start, from_stride, offsets, taps, out, stride, h);
}

/// Filters the `h` rows of `W` samples of a CDEF block that starts at `start`, whole rows at a
/// time so that the loops vectorize. `offsets` are those of the primary and the two secondary taps.
#[allow(clippy::too_many_arguments)] // A block in two images.
fn cdef_rows<const W: usize, const PRI: bool, const SEC: bool, F: Sample, S: Sample>(
    from: &[F],
    start: usize,
    from_stride: usize,
    offsets: &[[isize; 3]; 2],
    [pri, sec]: [&CdefTaps; 2],
    out: &mut [S],
    stride: usize,
    h: usize,
) {
    for (i, out) in out.chunks_mut(stride).take(h).enumerate() {
        let base = start + i * from_stride;
        let row: &[F; W] = from[base..][..W].try_into().unwrap();
        let mut v = [0i16; W];
        for (v, &sample) in v.iter_mut().zip(row) {
            *v = sample.to_i16();
        }
        let (mut sum, mut max, mut min) = ([0i16; W], v, v);
        for (k, offsets) in offsets.iter().enumerate() {
            for (t, off) in offsets.iter().enumerate() {
                if if t == 0 { !PRI } else { !SEC } {
                    continue;
                }
                let taps = if t == 0 { pri } else { sec };
                // Copied out, or the loop below does not vectorize.
                let (strength, adj, weight) = (taps.strength, taps.adj, taps.weights[k]);
                for off in [*off, -off] {
                    let p: &[F; W] = from[(base as isize + off) as usize..][..W]
                        .try_into()
                        .unwrap();
                    // In i16, twice the lanes of i32: samples have at most 12 bits, a tap adds at
                    // most 4 × 240 (weight × 12-bit strength), and 12 taps stay below 2^14.
                    for j in 0..W {
                        // constrain(), branch-free so that the loop vectorizes; unsigned, since
                        // LLVM splits the shift of a signed abs() into both of its signs.
                        let p = p[j].to_i16();
                        let d = p - v[j];
                        let limit = strength.saturating_sub(d.unsigned_abs() >> adj) as i16;
                        sum[j] += weight * d.max(-limit).min(limit);
                        // With one kind of taps, the result stays in the range of the samples.
                        if PRI && SEC {
                            max[j] = max[j].max(p);
                            min[j] = (min[j] as u16).min(p as u16) as i16;
                        }
                    }
                }
            }
        }
        for (j, out) in out[..W].iter_mut().enumerate() {
            let s = v[j] + ((8 + sum[j] - i16::from(sum[j] < 0)) >> 4);
            *out = S::from_i16(if PRI && SEC {
                s.max(min[j]).min(max[j])
            } else {
                s
            });
        }
    }
}

/// The CDEF direction process (§7.15.2): `yDir` and `var`.
fn cdef_direction<S: Sample>(data: &[S], stride: usize, coeff_shift: u32) -> (usize, i32) {
    #[inline(always)]
    fn add<const N: usize>(sums: &mut [i16; 16], at: usize, v: [i16; N]) {
        for (s, v) in sums[at..][..N].iter_mut().zip(v) {
            *s += v;
        }
    }
    let px: [[i16; 8]; 8] = std::array::from_fn(|i| {
        let row: &[S; 8] = data[i * stride..][..8].try_into().unwrap();
        row.map(|v| (v.to_i16() >> coeff_shift) - 128)
    });
    let mut partial = [[0i16; 16]; 8];
    for (i, row) in px.iter().enumerate() {
        let reversed: [i16; 8] = std::array::from_fn(|j| row[7 - j]);
        let pairs: [i16; 4] = std::array::from_fn(|j| row[2 * j] + row[2 * j + 1]);
        add(&mut partial[0], i, *row);
        add(&mut partial[1], i, pairs);
        partial[2][i] = pairs.iter().sum();
        add(&mut partial[3], i, [pairs[3], pairs[2], pairs[1], pairs[0]]);
        add(&mut partial[4], i, reversed);
        add(&mut partial[5], 3 - i / 2, *row);
        add(&mut partial[6], 0, *row);
        add(&mut partial[7], i / 2, *row);
    }
    // DIV_TABLE, by how many samples each sum holds.
    const DIAGONAL: [i32; 16] = [
        840, 420, 280, 210, 168, 140, 120, 105, 120, 140, 168, 210, 280, 420, 840, 0,
    ];
    const SLANTED: [i32; 16] = [
        420, 210, 140, 105, 105, 105, 105, 105, 140, 210, 420, 0, 0, 0, 0, 0,
    ];
    const STRAIGHT: [i32; 16] = [
        105, 105, 105, 105, 105, 105, 105, 105, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let cost: [i32; 8] = std::array::from_fn(|d| {
        let weights = [&DIAGONAL, &SLANTED, &STRAIGHT, &SLANTED][d % 4];
        let sums = partial[d].iter().zip(weights);
        sums.map(|(&s, w)| i32::from(s) * i32::from(s) * w).sum()
    });
    let (mut best_cost, mut y_dir) = (0, 0);
    for (i, &c) in cost.iter().enumerate() {
        if c > best_cost {
            best_cost = c;
            y_dir = i;
        }
    }
    (y_dir, (best_cost - cost[(y_dir + 4) & 7]) >> 10)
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
