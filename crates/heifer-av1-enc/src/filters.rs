//! In-loop filter optimization (Stage 2): deblocking level selection, per-64×64 CDEF preset
//! search, and switchable Wiener / SGR loop restoration.
//!
//! Uses `heifer_av1_dec::decode::filter` directly so the encoder's filtered reconstruction matches
//! conforming AV1 decoders bit for bit.

use heifer_av1_dec::decode::filter::{
    cdef_filter_block, cdef_find_dir, cdef_uv_dir, deblock_planes, lr_sgr_region, lr_wiener_region,
};
use heifer_av1_dec::predict::{Plane, Sample};
use heifer_av1_dec::spec_tables::SGR_PARAMS;

use crate::encoder::SpeedPreset;
use crate::headers::{CdefParams, LrParams};

const WIENER_MIN: [i32; 3] = [-5, -23, -17];
const WIENER_MAX: [i32; 3] = [10, 8, 46];
const SGR_MIN: [i32; 2] = [-96, -32];
const SGR_MAX: [i32; 2] = [31, 95];

/// One loop-restoration unit's chosen parameters.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LrUnit {
    /// `0` = None, `1` = Wiener, `2` = Sgrproj.
    pub(crate) kind: u8,
    pub(crate) wiener: [[i32; 3]; 2],
    pub(crate) sgr_set: u8,
    pub(crate) sgr_xqd: [i32; 2],
}

/// Frame-level loop-filter choices produced by Stage 2 for headers & tile entropy emission.
pub(crate) struct FilterResult {
    pub(crate) loop_filter: [u8; 4],
    pub(crate) loop_filter_sharpness: u8,
    pub(crate) cdef: Option<CdefParams>,
    pub(crate) cdef_idx: Vec<i8>,
    pub(crate) cdef_stride: usize,
    pub(crate) restoration: Option<LrParams>,
    pub(crate) lr_units: [Vec<LrUnit>; 3],
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn optimize_and_apply<S: Sample>(
    source: &[Plane<S>],
    planes: &mut [Plane<S>],
    lf_tx_sizes: &[Vec<u8>; 3],
    skips: &[bool],
    inter_skip: Option<(&[bool], &[bool], &[u8])>,
    mi_rows: usize,
    mi_cols: usize,
    mi_stride: usize,
    sub_x: usize,
    sub_y: usize,
    bit_depth: u32,
    width: usize,
    height: usize,
    base_q_idx: u8,
    speed: SpeedPreset,
    enable_cdef: bool,
    enable_restoration: bool,
    threads: usize,
) -> FilterResult {
    let sb_cols = mi_cols.div_ceil(16);
    let sb_rows = mi_rows.div_ceil(16);
    let cdef_stride = mi_stride / 16;

    // 1. Deblocking level selection & application.
    crate::progress::begin(crate::progress::Stage::Deblock, 1);
    let (loop_filter, loop_filter_sharpness) = select_and_apply_deblock(
        source,
        planes,
        lf_tx_sizes,
        inter_skip,
        mi_rows,
        mi_cols,
        mi_stride,
        sub_x,
        sub_y,
        bit_depth,
        width,
        height,
        base_q_idx,
        speed,
        threads,
    );
    crate::progress::tick();

    if !enable_cdef && !enable_restoration {
        return FilterResult {
            loop_filter,
            loop_filter_sharpness,
            cdef: None,
            cdef_idx: Vec::new(),
            cdef_stride,
            restoration: None,
            lr_units: [Vec::new(), Vec::new(), Vec::new()],
        };
    }

    let deblocked = planes.to_vec();

    // 2. CDEF preset construction & per-64x64 search.
    let (cdef, cdef_idx) = if enable_cdef {
        let bits = match speed {
            SpeedPreset::Fast => 2,
            SpeedPreset::Medium | SpeedPreset::Thorough | SpeedPreset::Slow => 3,
        };
        let params = build_cdef_presets(base_q_idx, bits);
        crate::progress::begin(crate::progress::Stage::Cdef, sb_rows * sb_cols);
        let idx = select_and_apply_cdef(
            source,
            &deblocked,
            planes,
            skips,
            mi_rows,
            mi_cols,
            mi_stride,
            sub_x,
            sub_y,
            bit_depth,
            cdef_stride,
            sb_rows,
            sb_cols,
            &params,
            threads,
        );
        (Some(params), idx)
    } else {
        (None, Vec::new())
    };

    // 3. Loop Restoration (Wiener / SGR) for Slow preset.
    let (restoration, lr_units) = if enable_restoration {
        crate::progress::begin(crate::progress::Stage::Restoration, 1);
        let cdef_planes = if enable_cdef {
            Some(planes.to_vec())
        } else {
            None
        };
        select_and_apply_restoration(
            source,
            &deblocked,
            cdef_planes.as_ref().unwrap_or(&deblocked),
            planes,
            sub_x,
            sub_y,
            bit_depth,
            width,
            height,
            base_q_idx,
        )
    } else {
        (None, [Vec::new(), Vec::new(), Vec::new()])
    };
    if enable_restoration {
        crate::progress::tick();
    }

    FilterResult {
        loop_filter,
        loop_filter_sharpness,
        cdef,
        cdef_idx,
        cdef_stride,
        restoration,
        lr_units,
    }
}

fn plane_sse<S: Sample>(a: &Plane<S>, b: &Plane<S>, w: usize, h: usize) -> u64 {
    let mut sse = 0u64;
    for y in 0..h {
        let ra = &a.data[y * a.stride..][..w];
        let rb = &b.data[y * b.stride..][..w];
        for (&va, &vb) in ra.iter().zip(rb) {
            let d = va.to_i32() - vb.to_i32();
            sse += (d * d) as u64;
        }
    }
    sse
}

#[allow(clippy::too_many_arguments)]
fn select_and_apply_deblock<S: Sample>(
    source: &[Plane<S>],
    planes: &mut [Plane<S>],
    lf_tx_sizes: &[Vec<u8>; 3],
    inter_skip: Option<(&[bool], &[bool], &[u8])>,
    mi_rows: usize,
    mi_cols: usize,
    mi_stride: usize,
    sub_x: usize,
    sub_y: usize,
    bit_depth: u32,
    width: usize,
    height: usize,
    base_q_idx: u8,
    speed: SpeedPreset,
    threads: usize,
) -> ([u8; 4], u8) {
    let heur_y = if base_q_idx < 10 {
        0
    } else {
        (u16::from(base_q_idx) * 20 / 100).clamp(1, 52) as u8
    };
    if heur_y == 0 {
        return ([0; 4], 0);
    }
    let heur_uv = (heur_y * 3 / 4).max(1);
    let candidates: Vec<[u8; 4]> = match speed {
        SpeedPreset::Fast => {
            let lf = [heur_y, heur_y, heur_uv, heur_uv];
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
                lf,
                0,
                threads,
                inter_skip,
            );
            return (lf, 0);
        }
        SpeedPreset::Medium | SpeedPreset::Thorough => vec![
            [0, 0, 0, 0],
            [heur_y / 2, heur_y / 2, heur_uv / 2, heur_uv / 2],
            [heur_y, heur_y, heur_uv, heur_uv],
        ],
        SpeedPreset::Slow => vec![
            [0, 0, 0, 0],
            [heur_y / 2, heur_y / 2, heur_uv / 2, heur_uv / 2],
            [heur_y, heur_y, heur_uv, heur_uv],
            [
                (heur_y * 3 / 2).min(63),
                (heur_y * 3 / 2).min(63),
                (heur_uv * 3 / 2).min(63),
                (heur_uv * 3 / 2).min(63),
            ],
        ],
    };

    let base_planes = planes.to_vec();
    let mut best_lf = [0u8; 4];
    let mut best_planes = base_planes.clone();
    let mut trial = base_planes.clone();
    let mut best_sse = total_sse(source, &best_planes, sub_x, sub_y, width, height);

    for (idx, lf) in candidates.into_iter().enumerate() {
        if lf[0] == 0 && lf[1] == 0 {
            continue;
        }
        if idx > 0 {
            for (d, s) in trial.iter_mut().zip(&base_planes) {
                d.data.copy_from_slice(&s.data);
            }
        }
        deblock_planes(
            &mut trial,
            lf_tx_sizes,
            mi_rows,
            mi_cols,
            mi_stride,
            sub_x,
            sub_y,
            bit_depth,
            width,
            height,
            lf,
            0,
            threads,
            inter_skip,
        );
        let sse = total_sse(source, &trial, sub_x, sub_y, width, height);
        if sse < best_sse {
            best_sse = sse;
            best_lf = lf;
            std::mem::swap(&mut best_planes, &mut trial);
        }
    }
    planes.clone_from_slice(&best_planes);
    (best_lf, 0)
}

fn total_sse<S: Sample>(
    source: &[Plane<S>],
    planes: &[Plane<S>],
    sub_x: usize,
    sub_y: usize,
    width: usize,
    height: usize,
) -> u64 {
    let mut total = plane_sse(&source[0], &planes[0], width, height);
    if planes.len() > 1 {
        let (cw, ch) = ((width + sub_x) >> sub_x, (height + sub_y) >> sub_y);
        total += plane_sse(&source[1], &planes[1], cw, ch);
        total += plane_sse(&source[2], &planes[2], cw, ch);
    }
    total
}

fn build_cdef_presets(base_q_idx: u8, bits: u8) -> CdefParams {
    let scale = (f64::from(base_q_idx) / 255.0).powf(1.1);
    let max_y = (scale * 15.0).round().clamp(1.0, 15.0) as u8;
    let max_uv = (scale * 12.0).round().clamp(1.0, 15.0) as u8;
    let damping = 3 + (base_q_idx >> 6).min(3);
    let n = 1usize << bits;
    let mut y_pri = [0u8; 8];
    let mut y_sec = [0u8; 8];
    let mut uv_pri = [0u8; 8];
    let mut uv_sec = [0u8; 8];
    // Valid CDEF sec values: 0, 1, 2, 4. Index 0 is "off" (0, 0).
    let sec_map = |p: u8| match p {
        0 => 0,
        1..=3 => 1,
        4..=8 => 2,
        _ => 4,
    };
    for i in 1..n {
        let yp = ((u16::from(max_y) * i as u16 + (n as u16 - 1) / 2) / (n as u16 - 1)) as u8;
        let uvp = ((u16::from(max_uv) * i as u16 + (n as u16 - 1) / 2) / (n as u16 - 1)) as u8;
        y_pri[i] = yp.min(15);
        y_sec[i] = if i % 2 == 1 { sec_map(yp) } else { 0 };
        uv_pri[i] = uvp.min(15);
        uv_sec[i] = if i % 2 == 1 { sec_map(uvp) } else { 0 };
    }
    CdefParams {
        damping,
        bits,
        y_pri,
        y_sec,
        uv_pri,
        uv_sec,
    }
}

#[allow(clippy::too_many_arguments)]
fn select_and_apply_cdef<S: Sample>(
    source: &[Plane<S>],
    deblocked: &[Plane<S>],
    planes: &mut [Plane<S>],
    skips: &[bool],
    mi_rows: usize,
    mi_cols: usize,
    mi_stride: usize,
    sub_x: usize,
    sub_y: usize,
    bit_depth: u32,
    cdef_stride: usize,
    sb_rows: usize,
    sb_cols: usize,
    cdef: &CdefParams,
    threads: usize,
) -> Vec<i8> {
    let mut cdef_idx = vec![0i8; sb_rows * cdef_stride];
    let n = 1usize << cdef.bits;
    let coeff_shift = bit_depth - 8;
    let damping = u32::from(cdef.damping) + coeff_shift;
    let num_planes = planes.len();

    let process_sb_row =
        |sb_r: usize,
         idx_row: &mut [i8],
         y_band: &mut [S],
         y_stride: usize,
         uv_bands: Option<(&mut [S], usize, &mut [S], usize)>| {
            let mut y_buf = [S::ZERO; 64];
            let mut u_buf = [S::ZERO; 64];
            let mut v_buf = [S::ZERO; 64];
            let mut uv_bands = uv_bands;
            let r_start = sb_r * 16;
            let r_end = (r_start + 16).min(mi_rows);
            let eval_sse = |buf: &[S], plane: usize, r: usize, c: usize| -> u64 {
                let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
                let (x0, y0) = ((c * 4) >> sx, (r * 4) >> sy);
                let (bw, bh) = (8 >> sx, 8 >> sy);
                let max_x = (mi_cols * 4) >> sx;
                let max_y = (mi_rows * 4) >> sy;
                let vw = bw.min(max_x.saturating_sub(x0));
                let vh = bh.min(max_y.saturating_sub(y0));
                let src_p = &source[plane];
                let mut sse = 0u64;
                for i in 0..vh {
                    for j in 0..vw {
                        let d = buf[i * bw + j].to_i32() - src_p.at(x0 + j, y0 + i);
                        sse += (d * d) as u64;
                    }
                }
                sse
            };

            for (sb_c, idx_slot) in idx_row.iter_mut().enumerate().take(sb_cols) {
                crate::progress::tick();
                let c_start = sb_c * 16;
                let c_end = (c_start + 16).min(mi_cols);

                let mut best_idx = 0usize;
                let mut best_sse = u64::MAX;

                let mut active_blocks = [(0usize, 0usize, 0usize, 0i32); 64];
                let mut active_len = 0usize;
                for r in (r_start..r_end).step_by(2) {
                    for c in (c_start..c_end).step_by(2) {
                        let all_skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
                            .iter()
                            .all(|&(rr, cc)| skips[rr * mi_stride + cc]);
                        if !all_skip {
                            let (y_dir, var) = cdef_find_dir(&deblocked[0], r, c, bit_depth);
                            active_blocks[active_len] = (r, c, y_dir, var);
                            active_len += 1;
                        }
                    }
                }
                if active_len == 0 {
                    continue;
                }

                for idx in 0..n {
                    let y_pri = i32::from(cdef.y_pri[idx]) << coeff_shift;
                    let y_sec = i32::from(cdef.y_sec[idx]) << coeff_shift;
                    let uv_pri = i32::from(cdef.uv_pri[idx]) << coeff_shift;
                    let uv_sec = i32::from(cdef.uv_sec[idx]) << coeff_shift;
                    let mut sb_sse = 0u64;
                    for &(r, c, y_dir, var) in &active_blocks[..active_len] {
                        let var_str = if var >> 6 != 0 {
                            (var >> 6).ilog2().min(12) as i32
                        } else {
                            0
                        };
                        let eff_y_pri = if var != 0 {
                            (y_pri * (4 + var_str) + 8) >> 4
                        } else {
                            0
                        };
                        let dir = if y_pri == 0 { 0 } else { y_dir };
                        cdef_filter_block(
                            &deblocked[0],
                            &mut y_buf,
                            8,
                            (0, 0),
                            (mi_rows, mi_cols),
                            r,
                            c,
                            eff_y_pri,
                            y_sec,
                            damping,
                            dir,
                            bit_depth,
                        );
                        sb_sse += eval_sse(&y_buf, 0, r, c);
                        if num_planes > 1 {
                            let uv_dir = if uv_pri == 0 {
                                0
                            } else {
                                cdef_uv_dir(sub_x, sub_y, y_dir)
                            };
                            let w_uv = 8 >> sub_x;
                            cdef_filter_block(
                                &deblocked[1],
                                &mut u_buf,
                                w_uv,
                                (sub_x, sub_y),
                                (mi_rows, mi_cols),
                                r,
                                c,
                                uv_pri,
                                uv_sec,
                                damping - 1,
                                uv_dir,
                                bit_depth,
                            );
                            sb_sse += eval_sse(&u_buf, 1, r, c);
                            cdef_filter_block(
                                &deblocked[2],
                                &mut v_buf,
                                w_uv,
                                (sub_x, sub_y),
                                (mi_rows, mi_cols),
                                r,
                                c,
                                uv_pri,
                                uv_sec,
                                damping - 1,
                                uv_dir,
                                bit_depth,
                            );
                            sb_sse += eval_sse(&v_buf, 2, r, c);
                        }
                        if sb_sse >= best_sse {
                            break;
                        }
                    }
                    if sb_sse < best_sse {
                        best_sse = sb_sse;
                        best_idx = idx;
                    }
                }

                *idx_slot = best_idx as i8;
                if best_idx > 0 {
                    let y_pri = i32::from(cdef.y_pri[best_idx]) << coeff_shift;
                    let y_sec = i32::from(cdef.y_sec[best_idx]) << coeff_shift;
                    let uv_pri = i32::from(cdef.uv_pri[best_idx]) << coeff_shift;
                    let uv_sec = i32::from(cdef.uv_sec[best_idx]) << coeff_shift;
                    for &(r, c, y_dir, var) in &active_blocks[..active_len] {
                        let var_str = if var >> 6 != 0 {
                            (var >> 6).ilog2().min(12) as i32
                        } else {
                            0
                        };
                        let eff_y_pri = if var != 0 {
                            (y_pri * (4 + var_str) + 8) >> 4
                        } else {
                            0
                        };
                        let dir = if y_pri == 0 { 0 } else { y_dir };
                        let ly0 = (r - r_start) * 4;
                        let x0 = c * 4;
                        cdef_filter_block(
                            &deblocked[0],
                            &mut y_band[ly0 * y_stride + x0..],
                            y_stride,
                            (0, 0),
                            (mi_rows, mi_cols),
                            r,
                            c,
                            eff_y_pri,
                            y_sec,
                            damping,
                            dir,
                            bit_depth,
                        );
                        if let Some((u_band, u_stride, v_band, v_stride)) = uv_bands.as_mut() {
                            let uv_dir = if uv_pri == 0 {
                                0
                            } else {
                                cdef_uv_dir(sub_x, sub_y, y_dir)
                            };
                            let ux0 = (c * 4) >> sub_x;
                            let uly0 = ((r - r_start) * 4) >> sub_y;
                            cdef_filter_block(
                                &deblocked[1],
                                &mut u_band[uly0 * *u_stride + ux0..],
                                *u_stride,
                                (sub_x, sub_y),
                                (mi_rows, mi_cols),
                                r,
                                c,
                                uv_pri,
                                uv_sec,
                                damping - 1,
                                uv_dir,
                                bit_depth,
                            );
                            cdef_filter_block(
                                &deblocked[2],
                                &mut v_band[uly0 * *v_stride + ux0..],
                                *v_stride,
                                (sub_x, sub_y),
                                (mi_rows, mi_cols),
                                r,
                                c,
                                uv_pri,
                                uv_sec,
                                damping - 1,
                                uv_dir,
                                bit_depth,
                            );
                        }
                    }
                }
            }
        };

    let y_stride = planes[0].stride;
    let y_band_len = 64 * y_stride;
    if num_planes > 1 {
        let (p0, rest) = planes.split_at_mut(1);
        let (p1, p2) = rest.split_at_mut(1);
        let u_stride = p1[0].stride;
        let v_stride = p2[0].stride;
        let uv_band_rows = 64 >> sub_y;
        let u_band_len = uv_band_rows * u_stride;
        let v_band_len = uv_band_rows * v_stride;
        let mut jobs: Vec<_> = cdef_idx
            .chunks_exact_mut(cdef_stride)
            .zip(p0[0].data.chunks_mut(y_band_len))
            .zip(p1[0].data.chunks_mut(u_band_len))
            .zip(p2[0].data.chunks_mut(v_band_len))
            .enumerate()
            .take(sb_rows)
            .map(|(sb_r, (((idx_row, yb), ub), vb))| (sb_r, idx_row, yb, ub, vb))
            .collect();
        if threads > 1 && jobs.len() > 1 {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let jobs_ref = std::sync::Mutex::new(&mut jobs);
            std::thread::scope(|s| {
                let workers = threads.min(sb_rows);
                for _ in 0..workers {
                    s.spawn(|| {
                        while let Some((sb_r, idx_row, yb, ub, vb)) = {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let mut g = jobs_ref.lock().unwrap();
                            if i < g.len() {
                                let (_, ref mut ir, ref mut y, ref mut u, ref mut v) = g[i];
                                Some((
                                    i,
                                    std::mem::take(ir),
                                    std::mem::take(y),
                                    std::mem::take(u),
                                    std::mem::take(v),
                                ))
                            } else {
                                None
                            }
                        } {
                            process_sb_row(
                                sb_r,
                                idx_row,
                                yb,
                                y_stride,
                                Some((ub, u_stride, vb, v_stride)),
                            );
                        }
                    });
                }
            });
        } else {
            for (sb_r, idx_row, yb, ub, vb) in jobs {
                process_sb_row(
                    sb_r,
                    idx_row,
                    yb,
                    y_stride,
                    Some((ub, u_stride, vb, v_stride)),
                );
            }
        }
    } else {
        for (sb_r, (idx_row, yb)) in cdef_idx
            .chunks_exact_mut(cdef_stride)
            .zip(planes[0].data.chunks_mut(y_band_len))
            .enumerate()
            .take(sb_rows)
        {
            process_sb_row(sb_r, idx_row, yb, y_stride, None);
        }
    }
    cdef_idx
}

#[allow(clippy::too_many_arguments)]
fn select_and_apply_restoration<S: Sample>(
    source: &[Plane<S>],
    deblocked: &[Plane<S>],
    cdef: &[Plane<S>],
    planes: &mut [Plane<S>],
    sub_x: usize,
    sub_y: usize,
    bit_depth: u32,
    width: usize,
    height: usize,
    base_q_idx: u8,
) -> (Option<LrParams>, [Vec<LrUnit>; 3]) {
    let mut lr = LrParams {
        types: [0; 3],
        luma_shift: 1, // 128x128 units
        uv_shift: sub_x == 1 && sub_y == 1,
    };
    let mut units: [Vec<LrUnit>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let num_planes = planes.len();

    let shift_scale = f64::from(1u32 << (2 * (bit_depth - 8)));
    let lambda = (0.015 * f64::from(base_q_idx).powi(2) * shift_scale).max(4.0);

    for plane in 0..num_planes {
        let (sx, sy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
        let pw = (width + sx) >> sx;
        let ph = (height + sy) >> sy;
        let unit_size = usize::from(lr.unit_size(plane, sub_x == 1, sub_y == 1));
        let unit_cols = ((pw + (unit_size >> 1)) / unit_size).max(1);
        let unit_rows = ((ph + (unit_size >> 1)) / unit_size).max(1);
        let mut plane_units = vec![LrUnit::default(); unit_rows * unit_cols];

        let end_x = pw as isize - 1;
        let end_y = ph as isize - 1;
        let stripe_start = |num: usize| (-8 + num as isize * 64) >> sy;
        let stripes = (0..).take_while(|&n| stripe_start(n) <= end_y).count();

        let mut any_active = false;
        for u_row in 0..unit_rows {
            // Units start where stripes do, 8 luma rows up.
            let y0 = (u_row * unit_size).saturating_sub(8 >> sy);
            let y1 = if u_row + 1 == unit_rows {
                ph
            } else {
                (u_row + 1) * unit_size - (8 >> sy)
            };
            for u_col in 0..unit_cols {
                let x0 = u_col * unit_size;
                let x1 = if u_col + 1 == unit_cols {
                    pw
                } else {
                    (u_col + 1) * unit_size
                };
                let uw = x1 - x0;

                // Measure baseline SSE (RESTORE_NONE).
                let mut none_sse = 0u64;
                for y in y0..y1 {
                    let s_row = &source[plane].data[y * source[plane].stride + x0..][..uw];
                    let c_row = &cdef[plane].data[y * cdef[plane].stride + x0..][..uw];
                    for (&sv, &cv) in s_row.iter().zip(c_row) {
                        let d = sv.to_i32() - cv.to_i32();
                        none_sse += (d * d) as u64;
                    }
                }
                let mut best_cost = none_sse as f64 + 2.0 * lambda;
                let mut best_unit = LrUnit::default();

                // Estimate Wiener taps on the unit.
                let wiener_taps =
                    estimate_wiener_taps(&source[plane], &cdef[plane], x0, y0, uw, y1 - y0, plane);
                if wiener_taps != [[0; 3]; 2] {
                    let mut w_sse = 0u64;
                    let mut w_buf = Vec::with_capacity((y1 - y0) * uw);
                    for s_idx in 0..stripes {
                        let ss = stripe_start(s_idx);
                        let se = ss + (64 >> sy) - 1;
                        let sy0 = ss.max(0) as usize;
                        let sy1 = (se as usize).min(ph - 1) + 1;
                        let iy0 = sy0.max(y0);
                        let iy1 = sy1.min(y1);
                        if iy0 >= iy1 {
                            continue;
                        }
                        let stripe_res = lr_wiener_region(
                            &deblocked[plane],
                            &cdef[plane],
                            end_x,
                            end_y,
                            ss,
                            se,
                            x0,
                            sy0,
                            uw,
                            sy1 - sy0,
                            wiener_taps,
                            bit_depth,
                        );
                        for y in iy0..iy1 {
                            let row = &stripe_res[(y - sy0) * uw..][..uw];
                            w_buf.extend_from_slice(row);
                            let s_row = &source[plane].data[y * source[plane].stride + x0..][..uw];
                            for (&rv, &sv) in row.iter().zip(s_row) {
                                let d = rv.to_i32() - sv.to_i32();
                                w_sse += (d * d) as u64;
                            }
                        }
                    }
                    let wiener_bits = if plane == 0 { 26.0 } else { 18.0 };
                    let cost = w_sse as f64 + wiener_bits * lambda;
                    if cost < best_cost {
                        best_cost = cost;
                        best_unit = LrUnit {
                            kind: 1,
                            wiener: wiener_taps,
                            sgr_set: 0,
                            sgr_xqd: [0; 2],
                        };
                        for y in y0..y1 {
                            let row = &w_buf[(y - y0) * uw..][..uw];
                            planes[plane].data[y * planes[plane].stride + x0..][..uw]
                                .copy_from_slice(row);
                        }
                    }
                }

                // Try representative SGR sets via projection LS + exact filter verify.
                for set in [0u8, 2, 5, 8, 10, 12, 14] {
                    if let Some(xqd) = estimate_sgr_xqd(
                        &source[plane],
                        &deblocked[plane],
                        &cdef[plane],
                        end_x,
                        end_y,
                        stripe_start,
                        stripes,
                        sy,
                        x0,
                        y0,
                        uw,
                        y1 - y0,
                        ph,
                        set,
                        bit_depth,
                    ) {
                        let mut s_sse = 0u64;
                        let mut s_buf = Vec::with_capacity((y1 - y0) * uw);
                        for s_idx in 0..stripes {
                            let ss = stripe_start(s_idx);
                            let se = ss + (64 >> sy) - 1;
                            let sy0 = ss.max(0) as usize;
                            let sy1 = (se as usize).min(ph - 1) + 1;
                            let iy0 = sy0.max(y0);
                            let iy1 = sy1.min(y1);
                            if iy0 >= iy1 {
                                continue;
                            }
                            let stripe_res = lr_sgr_region(
                                &deblocked[plane],
                                &cdef[plane],
                                end_x,
                                end_y,
                                ss,
                                se,
                                x0,
                                sy0,
                                uw,
                                sy1 - sy0,
                                set,
                                xqd,
                                bit_depth,
                            );
                            for y in iy0..iy1 {
                                let row = &stripe_res[(y - sy0) * uw..][..uw];
                                s_buf.extend_from_slice(row);
                                let s_row =
                                    &source[plane].data[y * source[plane].stride + x0..][..uw];
                                for (&rv, &sv) in row.iter().zip(s_row) {
                                    let d = rv.to_i32() - sv.to_i32();
                                    s_sse += (d * d) as u64;
                                }
                            }
                        }
                        let sgr_bits = if SGR_PARAMS[usize::from(set)][0] != 0
                            && SGR_PARAMS[usize::from(set)][2] != 0
                        {
                            20.0
                        } else {
                            14.0
                        };
                        let cost = s_sse as f64 + sgr_bits * lambda;
                        if cost < best_cost {
                            best_cost = cost;
                            best_unit = LrUnit {
                                kind: 2,
                                wiener: [[0; 3]; 2],
                                sgr_set: set,
                                sgr_xqd: xqd,
                            };
                            for y in y0..y1 {
                                let row = &s_buf[(y - y0) * uw..][..uw];
                                planes[plane].data[y * planes[plane].stride + x0..][..uw]
                                    .copy_from_slice(row);
                            }
                        }
                    }
                }

                if best_unit.kind != 0 {
                    any_active = true;
                } else {
                    for y in y0..y1 {
                        planes[plane].data[y * planes[plane].stride + x0..][..uw].copy_from_slice(
                            &cdef[plane].data[y * cdef[plane].stride + x0..][..uw],
                        );
                    }
                }
                plane_units[u_row * unit_cols + u_col] = best_unit;
            }
        }
        if any_active {
            lr.types[plane] = 1; // Switchable
            units[plane] = plane_units;
        }
    }

    (Some(lr), units)
}

/// Solves a small symmetric 3×3 (or 2×2 when `start == 1`) least-squares system.
fn solve_normal_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3], start: usize) -> [f64; 3] {
    let mut x = [0.0f64; 3];
    for i in start..3 {
        let mut pivot = i;
        for r in i + 1..3 {
            if a[r][i].abs() > a[pivot][i].abs() {
                pivot = r;
            }
        }
        a.swap(i, pivot);
        b.swap(i, pivot);
        if a[i][i].abs() < 1e-6 {
            continue;
        }
        for r in i + 1..3 {
            let f = a[r][i] / a[i][i];
            for c in i..3 {
                a[r][c] -= f * a[i][c];
            }
            b[r] -= f * b[i];
        }
    }
    for i in (start..3).rev() {
        if a[i][i].abs() < 1e-6 {
            continue;
        }
        let mut sum = b[i];
        for c in i + 1..3 {
            sum -= a[i][c] * x[c];
        }
        x[i] = sum / a[i][i];
    }
    x
}

fn estimate_wiener_taps<S: Sample>(
    src: &Plane<S>,
    cdef: &Plane<S>,
    x0: usize,
    y0: usize,
    uw: usize,
    uh: usize,
    plane: usize,
) -> [[i32; 3]; 2] {
    if uw < 8 || uh < 8 {
        return [[0; 3]; 2];
    }
    let start = usize::from(plane > 0);
    let max_x = x0 + uw;
    let max_y = y0 + uh;
    let sample_at = |x: isize, y: isize| -> f64 {
        let cx = x.clamp(0, max_x as isize - 1) as usize;
        let cy = y.clamp(0, max_y as isize - 1) as usize;
        f64::from(cdef.at(cx, cy))
    };

    let mut m = [[0.0f64; 3]; 3];
    let mut b = [0.0f64; 3];
    for y in (y0..max_y).step_by(4) {
        for x in (x0..max_x).step_by(4) {
            let center = sample_at(x as isize, y as isize);
            let target = (f64::from(src.at(x, y)) - center) * 128.0;
            let mut d = [0.0f64; 3];
            for (k, d_k) in d.iter_mut().enumerate().skip(start) {
                let dist = (3 - k) as isize;
                *d_k = sample_at(x as isize - dist, y as isize)
                    + sample_at(x as isize + dist, y as isize)
                    - 2.0 * center;
            }
            for i in start..3 {
                b[i] += d[i] * target;
                for j in start..3 {
                    m[i][j] += d[i] * d[j];
                }
            }
        }
    }
    for (i, row) in m.iter_mut().enumerate().skip(start) {
        row[i] += 100.0;
    }
    let ch_f = solve_normal_3x3(m, b, start);
    let mut h_taps = [0i32; 3];
    for (k, tap) in h_taps.iter_mut().enumerate().skip(start) {
        *tap = (ch_f[k].round() as i32).clamp(WIENER_MIN[k], WIENER_MAX[k]);
    }
    let h_center = 128 - 2 * (h_taps[0] + h_taps[1] + h_taps[2]);

    let h_at = |x: isize, y: isize| -> f64 {
        let mut s = h_center as f64 * sample_at(x, y);
        for (k, &tap) in h_taps.iter().enumerate().skip(start) {
            let dist = (3 - k) as isize;
            s += tap as f64 * (sample_at(x - dist, y) + sample_at(x + dist, y));
        }
        s / 128.0
    };
    let mut mv = [[0.0f64; 3]; 3];
    let mut bv = [0.0f64; 3];
    for y in (y0..max_y).step_by(4) {
        for x in (x0..max_x).step_by(4) {
            let center = h_at(x as isize, y as isize);
            let target = (f64::from(src.at(x, y)) - center) * 128.0;
            let mut d = [0.0f64; 3];
            for (k, d_k) in d.iter_mut().enumerate().skip(start) {
                let dist = (3 - k) as isize;
                *d_k = h_at(x as isize, y as isize - dist) + h_at(x as isize, y as isize + dist)
                    - 2.0 * center;
            }
            for i in start..3 {
                bv[i] += d[i] * target;
                for j in start..3 {
                    mv[i][j] += d[i] * d[j];
                }
            }
        }
    }
    for (i, row) in mv.iter_mut().enumerate().skip(start) {
        row[i] += 100.0;
    }
    let cv_f = solve_normal_3x3(mv, bv, start);
    let mut v_taps = [0i32; 3];
    for (k, tap) in v_taps.iter_mut().enumerate().skip(start) {
        *tap = (cv_f[k].round() as i32).clamp(WIENER_MIN[k], WIENER_MAX[k]);
    }
    [v_taps, h_taps]
}

#[allow(clippy::too_many_arguments)]
fn estimate_sgr_xqd<S: Sample>(
    src: &Plane<S>,
    deblocked: &Plane<S>,
    cdef: &Plane<S>,
    end_x: isize,
    end_y: isize,
    stripe_start: impl Fn(usize) -> isize,
    stripes: usize,
    sy: usize,
    x0: usize,
    y0: usize,
    uw: usize,
    uh: usize,
    ph: usize,
    set: u8,
    bit_depth: u32,
) -> Option<[i32; 2]> {
    let p0_active = SGR_PARAMS[usize::from(set)][0] != 0;
    let p1_active = SGR_PARAMS[usize::from(set)][2] != 0;
    if !p0_active && !p1_active {
        return None;
    }
    let eval_basis = |xqd: [i32; 2]| -> Vec<S> {
        let mut buf = vec![S::ZERO; uh * uw];
        for s_idx in 0..stripes {
            let ss = stripe_start(s_idx);
            let se = ss + (64 >> sy) - 1;
            let sy0 = ss.max(0) as usize;
            let sy1 = (se as usize).min(ph - 1) + 1;
            let iy0 = sy0.max(y0);
            let iy1 = sy1.min(y0 + uh);
            if iy0 >= iy1 {
                continue;
            }
            let r = lr_sgr_region(
                deblocked,
                cdef,
                end_x,
                end_y,
                ss,
                se,
                x0,
                sy0,
                uw,
                sy1 - sy0,
                set,
                xqd,
                bit_depth,
            );
            for y in iy0..iy1 {
                buf[(y - y0) * uw..][..uw].copy_from_slice(&r[(y - sy0) * uw..][..uw]);
            }
        }
        buf
    };
    let b0 = if p0_active {
        Some(eval_basis([127, 0]))
    } else {
        None
    };
    let b1 = if p1_active {
        Some(eval_basis([0, 0]))
    } else {
        None
    };
    let (mut m00, mut m01, mut m11, mut rhs0, mut rhs1) = (0.0f64, 0.0, 0.0, 0.0, 0.0);
    for y in (0..uh).step_by(2) {
        for x in (0..uw).step_by(2) {
            let xv = f64::from(cdef.at(x0 + x, y0 + y));
            let sv = f64::from(src.at(x0 + x, y0 + y)) - xv;
            let f1 = b1
                .as_ref()
                .map_or(0.0, |b| f64::from(b[y * uw + x].to_i32()) - xv);
            let f0 = b0.as_ref().map_or(0.0, |b| {
                ((f64::from(b[y * uw + x].to_i32()) - xv) - f1 / 128.0) * (128.0 / 127.0)
            });
            let d0 = f0 / 128.0;
            let d1 = f1 / 128.0;
            m00 += d0 * d0;
            m01 += d0 * d1;
            m11 += d1 * d1;
            rhs0 += d0 * sv;
            rhs1 += d1 * sv;
        }
    }
    let (w0_f, w2_f) = if p0_active && p1_active {
        m00 += 10.0;
        m11 += 10.0;
        let det = m00 * m11 - m01 * m01;
        if det.abs() < 1e-6 {
            return None;
        }
        (
            (rhs0 * m11 - rhs1 * m01) / det,
            (rhs1 * m00 - rhs0 * m01) / det,
        )
    } else if p0_active {
        (rhs0 / (m00 + 10.0), 0.0)
    } else {
        (0.0, rhs1 / (m11 + 10.0))
    };
    let w0 = if p0_active {
        (w0_f.round() as i32).clamp(SGR_MIN[0], SGR_MAX[0])
    } else {
        0
    };
    let w1 = if p1_active {
        ((128.0 - w0 as f64 - w2_f).round() as i32).clamp(SGR_MIN[1], SGR_MAX[1])
    } else {
        (128 - w0).clamp(SGR_MIN[1], SGR_MAX[1])
    };
    Some([w0, w1])
}
