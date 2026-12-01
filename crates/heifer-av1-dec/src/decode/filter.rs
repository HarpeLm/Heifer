//! The loop filters run once all tiles are decoded (AV1 §7.14, §7.15, §7.17): deblocking, CDEF,
//! then loop restoration. Superres is rejected earlier, so the upscaling step is the identity.

use super::inter::{GLOBAL_GLOBALMV, GLOBALMV, NEARESTMV};
use super::{FrameState, INTRA_FRAME, LrUnit, round2};
use crate::frame::RestorationType;
use crate::predict::Plane;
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
const CDEF_PRI_TAPS: [[i32; 2]; 2] = [[4, 2], [3, 3]];
const CDEF_SEC_TAPS: [[i32; 2]; 2] = [[2, 1], [2, 1]];
/// What the CDEF filter finds where cdef_get_at() has no sample.
const UNAVAILABLE: i16 = i16::MAX;
/// Side of the padded block CDEF filters: 8 samples and 2 on each side.
const CDEF_BUF: usize = 12;
const DIV_TABLE: [i64; 9] = [0, 840, 420, 280, 210, 168, 140, 120, 105];

const SGRPROJ_RST_BITS: u32 = 4;
const SGRPROJ_PRJ_BITS: u32 = 7;
const SGRPROJ_MTABLE_BITS: u32 = 20;
const SGRPROJ_RECIP_BITS: u32 = 12;
const SGRPROJ_SGR_BITS: u32 = 8;
const FILTER_BITS: u32 = 7;

fn round2_64(x: i64, n: u32) -> i64 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

impl FrameState<'_> {
    /// The filtering steps of `decode_frame_wrapup()`.
    pub(super) fn apply_filters(&mut self, threads: usize) {
        let lf = &self.fh.loop_filter;
        if lf.level[0] != 0 || lf.level[1] != 0 {
            self.deblock(threads);
        }
        let uses_cdef = self.cdef_idx.iter().any(|&i| i != -1);
        let uses_lr = self.lr_units.iter().any(|u| !u.is_empty());
        if !uses_cdef && !uses_lr {
            return;
        }
        let deblocked = self.planes.clone();
        if uses_cdef {
            self.cdef(&deblocked, threads);
        }
        if uses_lr {
            let cdef = self.planes.clone();
            self.restore(&deblocked, &cdef, threads);
        }
    }

    /// The first luma row of each band of 64-row superblock rows that the filters split the
    /// frame into, at most `threads` of them.
    fn band_starts(&self, threads: usize) -> Vec<usize> {
        let units = (self.planes[0].data.len() / self.planes[0].stride).div_ceil(64);
        let per_band = units.div_ceil(threads.max(1));
        (0..units).step_by(per_band).map(|unit| unit * 64).collect()
    }

    // §7.14: deblocking, in place.

    /// Each band of rows is filtered on its own thread. Vertical edges (pass 0) only change their
    /// own rows. Two horizontal edges of a column never reach the same sample, because a filter is
    /// no longer than the transforms on both sides, and transforms do not cross a 64-row band:
    /// only the edges on the first row of a band reach into the band above, and they are filtered
    /// once the bands are.
    fn deblock(&mut self, threads: usize) {
        let starts = self.band_starts(threads);
        let mut planes = std::mem::take(&mut self.planes);
        for (plane, p) in planes.iter_mut().enumerate() {
            if plane > 0 && self.fh.loop_filter.level[1 + plane] == 0 {
                continue;
            }
            let (sx, sy) = self.sub(plane);
            let cuts: Vec<usize> = starts.iter().map(|&y| y >> sy).collect();
            let edges = |pass: usize, band: &mut Band<'_>, rows: std::ops::Range<usize>| {
                for row in rows.step_by(1 << sy) {
                    for col in (0..self.mi_cols).step_by(1 << sx) {
                        self.deblock_edge(plane, pass, row, col, band);
                    }
                }
            };
            for pass in 0..2 {
                let bands = bands(&mut p.data, p.stride, &cuts);
                run(bands, |mut band| {
                    let first = (band.first << sy) / 4;
                    let end = (((band.first + band.rows()) << sy) / 4).min(self.mi_rows);
                    // Past the band's first row in pass 1.
                    let skip = if pass == 1 && first > 0 { 1 << sy } else { 0 };
                    edges(pass, &mut band, first + skip..end);
                });
                if pass == 1 {
                    let mut whole = Band::whole(&mut p.data, p.stride);
                    for &y in &cuts[1..] {
                        let row = (y << sy) / 4;
                        edges(pass, &mut whole, row..(row + 1).min(self.mi_rows));
                    }
                }
            }
        }
        self.planes = planes;
    }

    /// The edge loop filter process (§7.14.2), on the samples of `band`.
    fn deblock_edge(&self, plane: usize, pass: usize, row: usize, col: usize, band: &mut Band<'_>) {
        let (sx, sy) = self.sub(plane);
        let (dx, dy) = if pass == 0 { (1, 0) } else { (0, 1) };
        let (x, y) = (col * 4, row * 4);
        let (row, col) = (row | sy, col | sx);
        if x >= self.fh.frame_width as usize
            || y >= self.fh.frame_height as usize
            || (pass == 0 && x == 0)
            || (pass == 1 && y == 0)
        {
            return;
        }
        let (xp, yp) = (x >> sx, y >> sy);
        let (prev_row, prev_col) = (row - (dy << sy), col - (dx << sx));
        let lf_tx = |r: usize, c: usize| {
            usize::from(self.lf_tx_sizes[plane][(r >> sy) * self.mi_stride + (c >> sx)])
        };
        let (tx, prev_tx) = (lf_tx(row, col), lf_tx(prev_row, prev_col));
        // isBlockEdge and skip only matter for inter blocks.
        let (pos, tx_len, prev_tx_len) = if pass == 0 {
            (xp, TX_WIDTH[tx], TX_WIDTH[prev_tx])
        } else {
            (yp, TX_HEIGHT[tx], TX_HEIGHT[prev_tx])
        };
        if pos % usize::from(tx_len) != 0 {
            return;
        }
        // Inside a skipped inter block, only prediction block edges are filtered.
        let mi = self.mi(row, col);
        if self.skips[mi] && self.ref_frames[mi][0] > INTRA_FRAME {
            let size = usize::from(SUBSAMPLED_SIZE[usize::from(self.mi_sizes[mi])][sx][sy]);
            let block_len = if pass == 0 {
                4 * usize::from(NUM_4X4_BLOCKS_WIDE[size])
            } else {
                4 * usize::from(NUM_4X4_BLOCKS_HIGH[size])
            };
            if pos % block_len != 0 {
                return;
            }
        }
        let base = usize::from(tx_len.min(prev_tx_len));
        let filter_size = base.min(if plane == 0 { 16 } else { 8 });
        let mut lvl = self.filter_level(row, col, plane, pass);
        if lvl == 0 {
            lvl = self.filter_level(prev_row, prev_col, plane, pass);
        }
        if lvl == 0 {
            return;
        }
        let sharpness = i32::from(self.fh.loop_filter.sharpness);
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
        let strength = Strength {
            limit,
            blimit: 2 * (lvl + 2) + limit,
            thresh: lvl >> 4,
        };
        let bit_depth = self.bit_depth;
        let stride = band.stride;
        let step = if pass == 0 { 1 } else { stride as isize };
        for i in 0..4 {
            let pos = (yp + dx * i - band.first) * stride + xp + dy * i;
            filter_samples(
                band.data,
                pos,
                step,
                filter_size,
                plane == 0,
                &strength,
                bit_depth,
            );
        }
    }

    /// The adaptive filter strength selection process (§7.14.4, §7.14.5): `lvl`.
    fn filter_level(&self, row: usize, col: usize, plane: usize, pass: usize) -> i32 {
        let lf = &self.fh.loop_filter;
        let mi = self.mi(row, col);
        let i = if plane == 0 { pass } else { plane + 1 };
        let delta = self.delta_lfs[mi][if self.fh.delta_lf_multi { i } else { 0 }];
        let mut lvl = (i32::from(delta) + i32::from(lf.level[i])).clamp(0, MAX_LOOP_FILTER);
        let seg = &self.fh.segmentation;
        let segment = usize::from(self.segment_ids[mi]);
        if seg.enabled && seg.feature_enabled[segment][SEG_LVL_ALT_LF_Y_V + i] {
            let data = i32::from(seg.feature_data[segment][SEG_LVL_ALT_LF_Y_V + i]);
            lvl = (lvl + data).clamp(0, MAX_LOOP_FILTER);
        }
        if lf.delta_enabled {
            let n_shift = lvl >> 5;
            let r = self.ref_frames[mi][0].max(INTRA_FRAME) as usize;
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

    // §7.15: CDEF, from the deblocked frame into `planes`.

    /// Each band of 64-row superblock rows, in every plane, is filtered on its own thread: CDEF
    /// reads the deblocked frame and writes its own 8×8 blocks.
    fn cdef(&mut self, src: &[Plane], threads: usize) {
        let starts = self.band_starts(threads);
        let mut planes = std::mem::take(&mut self.planes);
        let mut per_plane: Vec<_> = planes
            .iter_mut()
            .enumerate()
            .map(|(plane, p)| {
                let sy = self.sub(plane).1;
                let cuts: Vec<usize> = starts.iter().map(|&y| y >> sy).collect();
                bands(&mut p.data, p.stride, &cuts).into_iter()
            })
            .collect();
        let jobs: Vec<(usize, Vec<Band<'_>>)> = starts
            .iter()
            .map(|&y| (y, per_plane.iter_mut().filter_map(Iterator::next).collect()))
            .collect();
        let stride = self.mi_stride / 16;
        run(jobs, |(y, mut bands)| {
            let first = y / 4;
            let end = (first + (bands[0].rows() / 4)).min(self.mi_rows);
            for r in (first..end).step_by(2) {
                for c in (0..self.mi_cols).step_by(2) {
                    let idx = self.cdef_idx[(r >> 4) * stride + (c >> 4)];
                    if idx == -1 {
                        continue;
                    }
                    let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
                        .iter()
                        .all(|&(r, c)| self.skips[self.mi(r, c)]);
                    if !skip {
                        self.cdef_block(src, r, c, idx as usize, &mut bands);
                    }
                }
            }
        });
        self.planes = planes;
    }

    /// The CDEF block process (§7.15.1), after the copy, into `bands`.
    fn cdef_block(&self, src: &[Plane], r: usize, c: usize, idx: usize, bands: &mut [Band<'_>]) {
        let cdef = self.fh.cdef;
        let coeff_shift = self.bit_depth - 8;
        let (y_dir, var) = cdef_direction(&src[0], r, c, coeff_shift);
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
        self.cdef_filter(src, &mut bands[0], 0, r, c, [pri, sec], damping, dir);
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
            self.cdef_filter(src, band, plane, r, c, [pri, sec], damping - 1, dir);
        }
    }

    /// The CDEF filter process (§7.15.3).
    #[allow(clippy::too_many_arguments)]
    fn cdef_filter(
        &self,
        src: &[Plane],
        band: &mut Band<'_>,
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
        let s = &src[plane];
        // The block and the 2 samples around it that the taps reach, UNAVAILABLE where
        // cdef_get_at() finds no sample (outside the frame's 4×4 units).
        let mut buf = [UNAVAILABLE; CDEF_BUF * CDEF_BUF];
        // The available samples form a rectangle: plane coordinates inside the frame's 4×4 units.
        let (max_y, max_x) = ((mi_rows * 4) >> sy, (mi_cols * 4) >> sx);
        let (x_lo, x_hi) = (x0.max(2) - 2, (x0 + w + 2).min(max_x));
        for i in 0..h + 4 {
            let y = y0 + i;
            if y < 2 || y - 2 >= max_y {
                continue;
            }
            let row = &s.data[(y - 2) * s.stride..];
            let dst = &mut buf[i * CDEF_BUF + x_lo + 2 - x0..][..x_hi - x_lo];
            for (d, &v) in dst.iter_mut().zip(&row[x_lo..x_hi]) {
                // Samples have at most 12 bits.
                *d = v as i16;
            }
        }
        let taps = ((pri >> coeff_shift) & 1) as usize;
        let adj = |strength: i32| {
            if strength == 0 {
                0
            } else {
                damping.saturating_sub(strength.ilog2())
            }
        };
        let (pri_adj, sec_adj) = (adj(pri), adj(sec));
        let offset = |d: usize, k: usize| {
            let [oy, ox] = CDEF_DIRECTIONS[d][k];
            oy * CDEF_BUF as isize + ox
        };
        // The 12 taps: offset, strength, dampingAdj and weight.
        let mut taps_list = [(0isize, 0i32, 0u32, 0i32); 12];
        let mut n = 0;
        for k in 0..2 {
            for sign in [-1, 1] {
                for (d, strength, adj, weight) in [
                    (dir, pri, pri_adj, CDEF_PRI_TAPS[taps][k]),
                    ((dir + 6) & 7, sec, sec_adj, CDEF_SEC_TAPS[taps][k]),
                    ((dir + 2) & 7, sec, sec_adj, CDEF_SEC_TAPS[taps][k]),
                ] {
                    taps_list[n] = (sign * offset(d, k), strength, adj, weight);
                    n += 1;
                }
            }
        }
        let mut out = [[0u16; 8]; 8];
        match w {
            8 => cdef_rows::<8>(&buf, h, &taps_list, &mut out),
            _ => cdef_rows::<4>(&buf, h, &taps_list, &mut out),
        }
        for (i, row) in out.iter().enumerate().take(h) {
            band.data[(y0 + i - band.first) * band.stride + x0..][..w].copy_from_slice(&row[..w]);
        }
    }

    // §7.17: loop restoration, from the CDEF output into `planes`.

    /// The loop restoration process, run on regions that share a stripe and a restoration unit
    /// rather than on 4×4 blocks, which gives the same output.
    /// Stripes only write their own rows, so each band of stripes is filtered on its own thread.
    fn restore(&mut self, deblocked: &[Plane], cdef: &[Plane], threads: usize) {
        let mut planes = std::mem::take(&mut self.planes);
        for (plane, p) in planes.iter_mut().enumerate() {
            if self.fh.restoration.types[plane] == RestorationType::None {
                continue;
            }
            let (sx, sy) = self.sub(plane);
            let unit_size = usize::from(self.fh.restoration.unit_size[plane]);
            let (unit_rows, unit_cols) = self.lr_unit_counts(plane);
            let end_x = round2(self.fh.upscaled_width as i32, sx as u32) as usize - 1;
            let end_y = round2(self.fh.frame_height as i32, sy as u32) as usize - 1;
            let stripe_start = |num: usize| (-8 + num as isize * 64) >> sy;
            let stripes = (0..)
                .take_while(|&n| stripe_start(n) <= end_y as isize)
                .count();
            let per_band = stripes.div_ceil(threads.max(1)).max(1);
            let first_stripes: Vec<usize> = (0..stripes).step_by(per_band).collect();
            let cuts: Vec<usize> = first_stripes
                .iter()
                .map(|&n| stripe_start(n).max(0) as usize)
                .collect();
            let jobs: Vec<_> = bands(&mut p.data, p.stride, &cuts)
                .into_iter()
                .zip(first_stripes)
                .collect();
            run(jobs, |(band, first_stripe)| {
                for stripe_num in first_stripe..(first_stripe + per_band).min(stripes) {
                    let stripe_start = stripe_start(stripe_num);
                    let src = Source {
                        cur: &deblocked[plane],
                        cdef: &cdef[plane],
                        end_x: end_x as isize,
                        end_y: end_y as isize,
                        stripe_start,
                        stripe_end: stripe_start + (64 >> sy) - 1,
                    };
                    let y = stripe_start.max(0) as usize;
                    let h = (src.stripe_end as usize).min(end_y) + 1 - y;
                    // unitRow of every 4×4 block of the stripe.
                    let unit_row = (unit_rows - 1).min(((stripe_num * 64) >> sy) / unit_size);
                    for unit_col in 0..unit_cols {
                        let x = unit_col * unit_size;
                        let last = if unit_col + 1 == unit_cols {
                            end_x
                        } else {
                            x + unit_size - 1
                        };
                        let region = Region {
                            x,
                            y,
                            w: last + 1 - x,
                            h,
                        };
                        let unit = self.lr_units[plane][unit_row * unit_cols + unit_col];
                        let out = match unit.kind {
                            1 => wiener(&src, &unit, &region, self.bit_depth),
                            2 => self_guided(&src, &unit, &region, self.bit_depth),
                            _ => continue,
                        };
                        for (i, row) in out.chunks(region.w).enumerate() {
                            band.data[(y + i - band.first) * band.stride + x..][..region.w]
                                .copy_from_slice(row);
                        }
                    }
                }
            });
        }
        self.planes = planes;
    }
}

/// Rows `first..` of a plane, as far as the band goes.
struct Band<'a> {
    data: &'a mut [u16],
    first: usize,
    stride: usize,
}

impl<'a> Band<'a> {
    fn whole(data: &'a mut [u16], stride: usize) -> Self {
        Band {
            data,
            first: 0,
            stride,
        }
    }

    fn rows(&self) -> usize {
        self.data.len() / self.stride
    }
}

/// The bands of `data` that start at rows `cuts` (increasing, the first 0).
fn bands<'a>(mut data: &'a mut [u16], stride: usize, cuts: &[usize]) -> Vec<Band<'a>> {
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

/// Runs `f` on every job, each on its own thread but the last, which runs on this one.
pub(super) fn run<T: Send>(jobs: Vec<T>, f: impl Fn(T) + Sync) {
    std::thread::scope(|scope| {
        let mut jobs = jobs.into_iter();
        let last = jobs.next_back();
        for job in jobs {
            let f = &f;
            scope.spawn(move || f(job));
        }
        if let Some(job) = last {
            f(job);
        }
    });
}

struct Strength {
    limit: i32,
    blimit: i32,
    thresh: i32,
}

/// The sample filtering process (§7.14.6) across the edge before `pos`; `step` goes from one
/// sample to the next across the edge.
fn filter_samples(
    d: &mut [u16],
    pos: usize,
    step: isize,
    filter_size: usize,
    luma: bool,
    st: &Strength,
    bit_depth: u32,
) {
    let idx = |k: isize| (pos as isize + k * step) as usize;
    let s = |k: isize| i32::from(d[idx(k)]);
    let (q0, q1, p0, p1) = (s(0), s(1), s(-1), s(-2));
    let shift = bit_depth - 8;
    let hev = (p1 - p0).abs() > st.thresh << shift || (q1 - q0).abs() > st.thresh << shift;
    let filter_len = match (filter_size, luma) {
        (4, _) => 4,
        (_, false) => 6,
        (8, _) => 8,
        _ => 16,
    };
    let (limit, blimit) = (st.limit << shift, st.blimit << shift);
    let mut mask = (p1 - p0).abs() > limit
        || (q1 - q0).abs() > limit
        || (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > blimit;
    if filter_len >= 6 {
        mask |= (s(-3) - p1).abs() > limit || (s(2) - q1).abs() > limit;
    }
    if filter_len >= 8 {
        mask |= (s(-4) - s(-3)).abs() > limit || (s(3) - s(2)).abs() > limit;
    }
    if mask {
        return;
    }
    let one = 1 << shift;
    // Whether samples 1..n on both sides are within `one` of the ones next to the edge.
    let flat = |range: std::ops::Range<isize>| {
        range
            .clone()
            .all(|k| (s(-1 - k) - p0).abs() <= one && (s(k) - q0).abs() <= one)
    };
    let flat_mask = filter_size >= 8 && flat(1..if filter_len >= 8 { 4 } else { 3 });
    if filter_size == 4 || !flat_mask {
        // The narrow filter process.
        let lo = -(1 << (bit_depth - 1));
        let hi = (1 << (bit_depth - 1)) - 1;
        let c = |v: i32| v.clamp(lo, hi);
        let off = 0x80 << shift;
        let (ps1, ps0, qs0, qs1) = (p1 - off, p0 - off, q0 - off, q1 - off);
        let filter = if hev { c(ps1 - qs1) } else { 0 };
        let filter = c(filter + 3 * (qs0 - ps0));
        let filter1 = c(filter + 4) >> 3;
        let filter2 = c(filter + 3) >> 3;
        d[idx(0)] = (c(qs0 - filter1) + off) as u16;
        d[idx(-1)] = (c(ps0 + filter2) + off) as u16;
        if !hev {
            let filter = round2(filter1, 1);
            d[idx(1)] = (c(qs1 - filter) + off) as u16;
            d[idx(-2)] = (c(ps1 + filter) + off) as u16;
        }
        return;
    }
    let log2 = if filter_size == 8 || !flat(4..7) {
        3
    } else {
        4
    };
    // The wide filter process.
    let n: isize = if log2 == 4 {
        6
    } else if luma {
        3
    } else {
        2
    };
    let n2 = if log2 == 3 && luma { 0 } else { 1 };
    let mut f = [0u16; 12];
    for i in -n..n {
        let t: i32 = (-n..=n)
            .map(|j| s((i + j).clamp(-(n + 1), n)) * if j.abs() <= n2 { 2 } else { 1 })
            .sum();
        f[(i + n) as usize] = round2(t, log2) as u16;
    }
    for i in -n..n {
        d[idx(i)] = f[(i + n) as usize];
    }
}

/// Filters the `h` rows of `W` samples of a padded CDEF block, whole rows at a time so that
/// the loops vectorize. `taps` holds each tap's offset, strength, dampingAdj and weight.
fn cdef_rows<const W: usize>(
    buf: &[i16; CDEF_BUF * CDEF_BUF],
    h: usize,
    taps: &[(isize, i32, u32, i32); 12],
    out: &mut [[u16; 8]; 8],
) {
    // In i16, twice the lanes of i32: samples have at most 12 bits, a tap adds at most
    // 4 × 240 (weight × 12-bit strength), and 12 taps stay below 2^14.
    let taps = taps.map(|(off, strength, adj, weight)| (off, strength as i16, adj, weight as i16));
    for (i, out_row) in out.iter_mut().enumerate().take(h) {
        let base = (i + 2) * CDEF_BUF + 2;
        let v: [i16; W] = buf[base..base + W].try_into().unwrap();
        let (mut sum, mut max, mut min) = ([0i16; W], v, v);
        for &(off, strength, adj, weight) in &taps {
            let start = (base as isize + off) as usize;
            let p: &[i16; W] = buf[start..start + W].try_into().unwrap();
            for j in 0..W {
                // All ones where the sample is available.
                let mask = -i16::from(p[j] != UNAVAILABLE);
                // constrain(), branch-free so that the loop vectorizes; 0 when the strength
                // is 0. No overflow: samples are positive and UNAVAILABLE is the largest i16.
                let d = p[j] - v[j];
                let c = (strength - (d.abs() >> adj)).max(0).min(d.abs());
                let sign = d >> 15;
                sum[j] += (weight * ((c ^ sign) - sign)) & mask;
                max[j] = max[j].max(p[j] & mask);
                min[j] = min[j].min(p[j]);
            }
        }
        for j in 0..W {
            let s = sum[j];
            out_row[j] = (v[j] + ((8 + s - i16::from(s < 0)) >> 4)).clamp(min[j], max[j]) as u16;
        }
    }
}

/// The CDEF direction process (§7.15.2): `yDir` and `var`.
fn cdef_direction(p: &Plane, r: usize, c: usize, coeff_shift: u32) -> (usize, i64) {
    let mut cost = [0i64; 8];
    let mut partial = [[0i32; 15]; 8];
    let (x0, y0) = (c * 4, r * 4);
    for i in 0..8 {
        let row = &p.data[(y0 + i) * p.stride + x0..][..8];
        for (j, &sample) in row.iter().enumerate() {
            let x = i32::from(sample >> coeff_shift) - 128;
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
    let partial = partial.map(|r| r.map(i64::from));
    for i in 0..8 {
        cost[2] += partial[2][i] * partial[2][i];
        cost[6] += partial[6][i] * partial[6][i];
    }
    cost[2] *= DIV_TABLE[8];
    cost[6] *= DIV_TABLE[8];
    for i in 0..7 {
        for d in [0, 4] {
            cost[d] += (partial[d][i] * partial[d][i] + partial[d][14 - i] * partial[d][14 - i])
                * DIV_TABLE[i + 1];
        }
    }
    cost[0] += partial[0][7] * partial[0][7] * DIV_TABLE[8];
    cost[4] += partial[4][7] * partial[4][7] * DIV_TABLE[8];
    for i in (1..8).step_by(2) {
        for j in 0..5 {
            cost[i] += partial[i][3 + j] * partial[i][3 + j];
        }
        cost[i] *= DIV_TABLE[8];
        for j in 0..3 {
            cost[i] += (partial[i][j] * partial[i][j] + partial[i][10 - j] * partial[i][10 - j])
                * DIV_TABLE[2 * j + 2];
        }
    }
    let (mut best_cost, mut y_dir) = (0, 0);
    for (i, &c) in cost.iter().enumerate() {
        if c > best_cost {
            best_cost = c;
            y_dir = i;
        }
    }
    (y_dir, (best_cost - cost[(y_dir + 4) & 7]) >> 10)
}

/// What the get source sample process (§7.17.6) reads from.
struct Source<'a> {
    cur: &'a Plane,
    cdef: &'a Plane,
    end_x: isize,
    end_y: isize,
    stripe_start: isize,
    stripe_end: isize,
}

impl Source<'_> {
    /// The row of samples that get_source_sample() reads for `y`.
    fn row(&self, y: isize) -> &[u16] {
        let y = y.clamp(0, self.end_y);
        let (p, y) = if y < self.stripe_start {
            (self.cur, y.max(self.stripe_start - 2))
        } else if y > self.stripe_end {
            (self.cur, y.min(self.stripe_end + 2))
        } else {
            (self.cdef, y)
        };
        &p.data[y as usize * p.stride..][..=self.end_x as usize]
    }

    /// Samples `x - pad .. x + w + pad` of `row`, the columns clamped to the plane.
    fn padded(&self, row: &[u16], x: usize, w: usize, pad: usize) -> impl Iterator<Item = i32> {
        (0..w + 2 * pad).map(move |i| {
            let x = (x + i).saturating_sub(pad).min(self.end_x as usize);
            i32::from(row[x])
        })
    }
}

/// The samples of a plane that one restoration unit filters within one stripe.
struct Region {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

/// The Wiener filter process (§7.17.4), on a region; the output rows one after the other.
fn wiener(src: &Source<'_>, unit: &LrUnit, b: &Region, bit_depth: u32) -> Vec<u16> {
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
    let mut inter = vec![0i32; (b.h + 6) * b.w];
    let mut row = Vec::with_capacity(b.w + 6);
    for (r, out) in inter.chunks_mut(b.w).enumerate() {
        row.clear();
        row.extend(src.padded(src.row((b.y + r) as isize - 3), b.x, b.w, 3));
        for (c, v) in out.iter_mut().enumerate() {
            let s: i32 = hfilter.iter().zip(&row[c..c + 7]).map(|(f, x)| f * x).sum();
            *v = round2(s, round0).clamp(-offset, limit - offset);
        }
    }
    let max = (1 << bit_depth) - 1;
    let mut out = vec![0u16; b.h * b.w];
    for (r, out) in out.chunks_mut(b.w).enumerate() {
        for (c, v) in out.iter_mut().enumerate() {
            let s: i32 = (0..7).map(|t| vfilter[t] * inter[(r + t) * b.w + c]).sum();
            *v = round2(s, round1).clamp(0, max) as u16;
        }
    }
    out
}

/// Rows and columns of source samples around a region that the box filters read: one for A
/// and B, and up to two for the box.
const SGR_PAD: usize = 3;

/// The self guided filter process (§7.17.2), on a region.
fn self_guided(src: &Source<'_>, unit: &LrUnit, b: &Region, bit_depth: u32) -> Vec<u16> {
    // Integral images of the source samples and of their squares, SGR_PAD around the region.
    let (gw, gh) = (b.w + 2 * SGR_PAD, b.h + 2 * SGR_PAD);
    let mut sum = vec![0i64; (gw + 1) * (gh + 1)];
    let mut sq = vec![0i64; (gw + 1) * (gh + 1)];
    for gy in 0..gh {
        let row = src.row((b.y + gy) as isize - SGR_PAD as isize);
        let (mut s, mut q) = (0i64, 0i64);
        for (gx, c) in src.padded(row, b.x, b.w, SGR_PAD).enumerate() {
            let c = i64::from(c);
            s += c;
            q += c * c;
            let i = (gy + 1) * (gw + 1) + gx + 1;
            sum[i] = sum[i - gw - 1] + s;
            sq[i] = sq[i - gw - 1] + q;
        }
    }
    let set = usize::from(unit.sgr_set);
    let flt0 = box_filter(src, b, set, 0, bit_depth, &sum, &sq);
    let flt1 = box_filter(src, b, set, 1, bit_depth, &sum, &sq);
    let [w0, w1] = unit.sgr_xqd.map(i64::from);
    let w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
    let max = (1 << bit_depth) - 1;
    let mut out = vec![0u16; b.h * b.w];
    for i in 0..b.h {
        let row = &src.cdef.data[(b.y + i) * src.cdef.stride + b.x..][..b.w];
        for (j, &sample) in row.iter().enumerate() {
            let u = i64::from(sample) << SGRPROJ_RST_BITS;
            let k = i * b.w + j;
            let mut v = w1 * u;
            v += w0 * flt0.as_ref().map_or(u, |f| f[k]);
            v += w2 * flt1.as_ref().map_or(u, |f| f[k]);
            out[k] = round2_64(v, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS).clamp(0, max) as u16;
        }
    }
    out
}

const SGR_X_BY_X: [i64; 256] = {
    let mut table = [0i64; 256];
    table[0] = 1;
    let mut z = 1usize;
    while z < 255 {
        table[z] = ((z as i64) << SGRPROJ_SGR_BITS) + (z as i64) / 2;
        table[z] /= (z as i64) + 1;
        z += 1;
    }
    table[255] = 256;
    table
};

/// The box filter process (§7.17.3); None when the pass is unused. `sum` and `sq` are the
/// integral images of `self_guided()`.
fn box_filter(
    src: &Source<'_>,
    b: &Region,
    set: usize,
    pass: usize,
    bit_depth: u32,
    sum: &[i64],
    sq: &[i64],
) -> Option<Vec<i64>> {
    let r = usize::from(SGR_PARAMS[set][pass * 2]);
    if r == 0 {
        return None;
    }
    let eps = i64::from(SGR_PARAMS[set][pass * 2 + 1]);
    let n = ((2 * r + 1) * (2 * r + 1)) as i64;
    let n2e = n * n * eps;
    let s = ((1 << SGRPROJ_MTABLE_BITS) + n2e / 2) / n2e;
    let one_over_n = ((1 << SGRPROJ_RECIP_BITS) + n / 2) / n;
    let gw = b.w + 2 * SGR_PAD + 1;
    let d = 2 * r + 1;
    let bd_shift = bit_depth - 8;
    // A and B, with one extra sample on each side.
    let (aw, ah) = (b.w + 2, b.h + 2);
    let mut aa = vec![0i64; aw * ah];
    let mut bb = vec![0i64; aw * ah];
    // Pass 0 only samples even rows (`(i + dy) & 1 == 0`) in the blend below.
    let row_step = if pass == 0 { 2 } else { 1 };
    for i in (0..ah).step_by(row_step) {
        let gy = i + SGR_PAD - 1 - r;
        let top = &sq[gy * gw..];
        let bot = &sq[(gy + d) * gw..];
        let sum_top = &sum[gy * gw..];
        let sum_bot = &sum[(gy + d) * gw..];
        let aa_row = &mut aa[i * aw..(i + 1) * aw];
        let bb_row = &mut bb[i * aw..(i + 1) * aw];
        for j in 0..aw {
            let gx = j + SGR_PAD - 1 - r;
            let a = bot[gx + d] - top[gx + d] - bot[gx] + top[gx];
            let total = sum_bot[gx + d] - sum_top[gx + d] - sum_bot[gx] + sum_top[gx];
            let a = round2_64(a, 2 * bd_shift);
            let d_val = round2_64(total, bd_shift);
            let p = (a * n - d_val * d_val).max(0);
            let z = round2_64(p * s, SGRPROJ_MTABLE_BITS);
            let a2 = SGR_X_BY_X[z.clamp(0, 255) as usize];
            let b2 = ((1 << SGRPROJ_SGR_BITS) - a2) * total * one_over_n;
            aa_row[j] = a2;
            bb_row[j] = round2_64(b2, SGRPROJ_RECIP_BITS);
        }
    }
    let mut f = vec![0i64; b.w * b.h];
    if pass == 0 {
        for i in 0..b.h {
            let row = &src.cdef.data[(b.y + i) * src.cdef.stride + b.x..][..b.w];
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
                    out_row[j] = round2_64(a * i64::from(row[j]) + total, rshift);
                }
            } else {
                let aa1 = &aa[(i + 1) * aw..][..aw];
                let bb1 = &bb[(i + 1) * aw..][..aw];
                let rshift = SGRPROJ_SGR_BITS + 4 - SGRPROJ_RST_BITS;
                for j in 0..b.w {
                    let a = 5 * (aa1[j] + aa1[j + 2]) + 6 * aa1[j + 1];
                    let total = 5 * (bb1[j] + bb1[j + 2]) + 6 * bb1[j + 1];
                    out_row[j] = round2_64(a * i64::from(row[j]) + total, rshift);
                }
            }
        }
    } else {
        let rshift = SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS;
        for i in 0..b.h {
            let row = &src.cdef.data[(b.y + i) * src.cdef.stride + b.x..][..b.w];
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
                out_row[j] = round2_64(a * i64::from(row[j]) + total, rshift);
            }
        }
    }
    Some(f)
}
