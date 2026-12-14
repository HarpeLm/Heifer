//! Film grain synthesis (§7.18.3), applied to the picture of a shown frame.
//!
//! The specification builds a noise image for the whole frame before blending it in. This works
//! one 32-row luma stripe at a time, keeping only the previous stripe for the vertical overlap,
//! which gives the same samples: the chroma of a stripe reads only the luma rows of that stripe,
//! and they are blended (chroma first, as specified) before the next stripe is touched.

use crate::frame::FilmGrain;
use crate::predict::Sample;
use crate::spec_tables::GAUSSIAN_SEQUENCE;

/// `RandomRegister` and the random number process (§7.18.3.2).
struct Random(u16);

impl Random {
    fn next(&mut self, bits: u32) -> usize {
        let r = self.0;
        let bit = (r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) & 1;
        self.0 = (r >> 1) | (bit << 15);
        usize::from((self.0 >> (16 - bits)) & ((1 << bits) - 1))
    }
}

fn round2(x: i32, n: u32) -> i32 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

/// A grain template (`LumaGrain`, `CbGrain` or `CrGrain`), row-major.
struct Grain {
    width: usize,
    samples: Vec<i32>,
}

impl Grain {
    fn at(&self, y: usize, x: usize) -> i32 {
        self.samples[y * self.width + x]
    }
}

/// Adds film grain to `planes` (§7.18.3.1). `identity_matrix` is `matrix_coefficients ==
/// MC_IDENTITY`, which keeps restricted-range chroma at the luma maximum.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply<S: Sample>(
    width: u32,
    height: u32,
    bit_depth: u8,
    subsampling_x: bool,
    subsampling_y: bool,
    planes: &mut [Vec<S>],
    grain: &FilmGrain,
    identity_matrix: bool,
) {
    let bit_depth = u32::from(bit_depth);
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 {
        return;
    }
    let (sub_x, sub_y) = (usize::from(subsampling_x), usize::from(subsampling_y));
    let num_planes = planes.len();
    let center = 128 << (bit_depth - 8);
    let (grain_min, grain_max) = (-center, (256 << (bit_depth - 8)) - 1 - center);
    let templates = generate_grain(
        grain, bit_depth, sub_x, sub_y, num_planes, grain_min, grain_max,
    );
    let luts: Vec<[i32; 256]> = (0..num_planes)
        .map(|plane| scaling_lut(grain, plane))
        .collect();
    let scale = |plane: usize, index: i32| -> i32 {
        // scale_lut()
        let shift = bit_depth - 8;
        let x = (index >> shift) as usize;
        let lut = &luts[plane];
        if bit_depth == 8 || x == 255 {
            lut[x]
        } else {
            let rem = index - ((x as i32) << shift);
            lut[x] + round2((lut[x + 1] - lut[x]) * rem, shift)
        }
    };

    let (min_value, max_luma, max_chroma) = if grain.clip_to_restricted_range {
        let max_luma = 235 << (bit_depth - 8);
        (
            16 << (bit_depth - 8),
            max_luma,
            if identity_matrix {
                max_luma
            } else {
                240 << (bit_depth - 8)
            },
        )
    } else {
        let max = (256 << (bit_depth - 8)) - 1;
        (0, max, max)
    };
    let pixel_max = (1 << bit_depth) - 1;
    let scaling_shift = u32::from(grain.grain_scaling);
    let chroma_w = (w + sub_x) >> sub_x;
    // Every sample a stripe writes, the few past the frame's width included.
    let half_w = w.div_ceil(2);
    let stripe_w = (half_w - 1) / 16 * 32 + 34;
    let mut previous: Option<Vec<Vec<i32>>> = None;
    for luma_num in 0..h.div_ceil(2).div_ceil(16) {
        // The noise stripe of 32 luma rows (34 with the rows overlapping the next stripe).
        let mut stripe: Vec<Vec<i32>> = (0..num_planes)
            .map(|plane| vec![0; (34 >> if plane > 0 { sub_y } else { 0 }) * stripe_w])
            .collect();
        let mut random = Random(grain.grain_seed);
        random.0 ^=
            ((((luma_num * 37 + 178) & 255) << 8) as u16) | (((luma_num * 173 + 105) & 255) as u16);
        for x in (0..half_w).step_by(16) {
            let rand = random.next(8);
            let (offset_x, offset_y) = (rand >> 4, rand & 15);
            for (plane, noise) in stripe.iter_mut().enumerate() {
                let (psx, psy) = if plane > 0 { (sub_x, sub_y) } else { (0, 0) };
                let plane_offset_x = if psx == 1 {
                    6 + offset_x
                } else {
                    9 + offset_x * 2
                };
                let plane_offset_y = if psy == 1 {
                    6 + offset_y
                } else {
                    9 + offset_y * 2
                };
                let template = &templates[plane];
                for i in 0..(34 >> psy) {
                    for j in 0..(34 >> psx) {
                        let mut g = template.at(plane_offset_y + i, plane_offset_x + j);
                        let column = if psx == 0 { x * 2 + j } else { x + j };
                        let old = noise[i * stripe_w + column];
                        if grain.overlap && x > 0 {
                            if psx == 0 && j < 2 {
                                g = if j == 0 {
                                    old * 27 + g * 17
                                } else {
                                    old * 17 + g * 27
                                };
                                g = round2(g, 5).clamp(grain_min, grain_max);
                            } else if psx == 1 && j == 0 {
                                g = round2(old * 23 + g * 22, 5).clamp(grain_min, grain_max);
                            }
                        }
                        noise[i * stripe_w + column] = g;
                    }
                }
            }
        }
        // noiseImage at row i of the stripe, blended with the previous stripe's last rows.
        let noise_at = |plane: usize, i: usize, x: usize| -> i32 {
            let psy = if plane > 0 { sub_y } else { 0 };
            let g = stripe[plane][i * stripe_w + x];
            let Some(prev) = previous.as_ref().filter(|_| grain.overlap) else {
                return g;
            };
            if psy == 0 && i < 2 {
                let old = prev[plane][(i + 32) * stripe_w + x];
                let g = if i == 0 {
                    old * 27 + g * 17
                } else {
                    old * 17 + g * 27
                };
                round2(g, 5).clamp(grain_min, grain_max)
            } else if psy == 1 && i < 1 {
                let old = prev[plane][(i + 16) * stripe_w + x];
                round2(old * 23 + g * 22, 5).clamp(grain_min, grain_max)
            } else {
                g
            }
        };

        // Chroma first: it is scaled by the luma samples before their own noise.
        if num_planes == 3 {
            let first = luma_num << (5 - sub_y);
            let end = (((h + sub_y) >> sub_y).min((luma_num + 1) << (5 - sub_y))).max(first);
            for plane in 1..3 {
                let (points, mult) = if plane == 1 {
                    (grain.cb_points.len(), grain.cb_mult)
                } else {
                    (grain.cr_points.len(), grain.cr_mult)
                };
                if points == 0 && !grain.chroma_scaling_from_luma {
                    continue;
                }
                for y in first..end {
                    let luma_row = (y << sub_y) * w;
                    for x in 0..chroma_w {
                        let luma_x = x << sub_x;
                        let (luma, chroma) = planes.split_at_mut(1);
                        let luma = &luma[0];
                        let average_luma = if sub_x == 1 {
                            let next = (luma_x + 1).min(w - 1);
                            round2(
                                luma[luma_row + luma_x].to_i32() + luma[luma_row + next].to_i32(),
                                1,
                            )
                        } else {
                            luma[luma_row + luma_x].to_i32()
                        };
                        let sample = &mut chroma[plane - 1][y * chroma_w + x];
                        let orig = sample.to_i32();
                        let merged = if grain.chroma_scaling_from_luma {
                            average_luma
                        } else {
                            let (m, luma_m, offset) =
                                (i32::from(mult.0), i32::from(mult.1), i32::from(mult.2));
                            let combined = average_luma * (luma_m - 128) + orig * (m - 128);
                            ((combined >> 6) + ((offset - 256) << (bit_depth - 8)))
                                .clamp(0, pixel_max)
                        };
                        let noise = round2(
                            scale(plane, merged) * noise_at(plane, y - first, x),
                            scaling_shift,
                        );
                        *sample = S::from_i32((orig + noise).clamp(min_value, max_chroma));
                    }
                }
            }
        }
        if !grain.y_points.is_empty() {
            let first = luma_num << 5;
            let end = h.min((luma_num + 1) << 5).max(first);
            for y in first..end {
                for x in 0..w {
                    let sample = &mut planes[0][y * w + x];
                    let orig = sample.to_i32();
                    let noise = round2(scale(0, orig) * noise_at(0, y - first, x), scaling_shift);
                    *sample = S::from_i32((orig + noise).clamp(min_value, max_luma));
                }
            }
        }
        previous = Some(stripe);
    }
}

/// The generate grain process (§7.18.3.3): white noise shaped by the auto-regressive filter.
fn generate_grain(
    grain: &FilmGrain,
    bit_depth: u32,
    sub_x: usize,
    sub_y: usize,
    num_planes: usize,
    grain_min: i32,
    grain_max: i32,
) -> Vec<Grain> {
    let noise_shift = 12 - bit_depth + u32::from(grain.grain_scale_shift);
    let ar_shift = u32::from(grain.ar_coeff_shift);
    let lag = i32::from(grain.ar_coeff_lag);
    // Coefficients the bitstream does not send belong to templates that are never read.
    let coeff = |coeffs: &[i8], pos: usize| coeffs.get(pos).map_or(0, |&c| i32::from(c));
    let white = |random: &mut Random, width: usize, height: usize, enabled: bool| Grain {
        width,
        samples: (0..width * height)
            .map(|_| {
                if enabled {
                    round2(i32::from(GAUSSIAN_SEQUENCE[random.next(11)]), noise_shift)
                } else {
                    0
                }
            })
            .collect(),
    };

    let mut random = Random(grain.grain_seed);
    let mut luma = white(&mut random, 82, 73, !grain.y_points.is_empty());
    for y in 3..73 {
        for x in 3..82 - 3 {
            let (mut s, mut pos) = (0, 0);
            'rows: for dy in -lag..=0 {
                for dx in -lag..=lag {
                    if dy == 0 && dx == 0 {
                        break 'rows;
                    }
                    s += luma.at((y as i32 + dy) as usize, (x as i32 + dx) as usize)
                        * coeff(&grain.ar_coeffs_y, pos);
                    pos += 1;
                }
            }
            let i = y * 82 + x;
            luma.samples[i] = (luma.samples[i] + round2(s, ar_shift)).clamp(grain_min, grain_max);
        }
    }
    if num_planes == 1 {
        return vec![luma];
    }

    let (chroma_w, chroma_h) = (
        if sub_x == 1 { 44 } else { 82 },
        if sub_y == 1 { 38 } else { 73 },
    );
    let csfl = grain.chroma_scaling_from_luma;
    let mut cb = white(
        &mut Random(grain.grain_seed ^ 0xb524),
        chroma_w,
        chroma_h,
        !grain.cb_points.is_empty() || csfl,
    );
    let mut cr = white(
        &mut Random(grain.grain_seed ^ 0x49d8),
        chroma_w,
        chroma_h,
        !grain.cr_points.is_empty() || csfl,
    );
    for y in 3..chroma_h {
        for x in 3..chroma_w - 3 {
            let (mut s0, mut s1, mut pos) = (0, 0, 0);
            'rows: for dy in -lag..=0 {
                for dx in -lag..=lag {
                    let (c0, c1) = (
                        coeff(&grain.ar_coeffs_cb, pos),
                        coeff(&grain.ar_coeffs_cr, pos),
                    );
                    if dy == 0 && dx == 0 {
                        if !grain.y_points.is_empty() {
                            let (luma_x, luma_y) = (((x - 3) << sub_x) + 3, ((y - 3) << sub_y) + 3);
                            let mut sum = 0;
                            for i in 0..=sub_y {
                                for j in 0..=sub_x {
                                    sum += luma.at(luma_y + i, luma_x + j);
                                }
                            }
                            let average = round2(sum, (sub_x + sub_y) as u32);
                            s0 += average * c0;
                            s1 += average * c1;
                        }
                        break 'rows;
                    }
                    let (yy, xx) = ((y as i32 + dy) as usize, (x as i32 + dx) as usize);
                    s0 += cb.at(yy, xx) * c0;
                    s1 += cr.at(yy, xx) * c1;
                    pos += 1;
                }
            }
            let i = y * chroma_w + x;
            cb.samples[i] = (cb.samples[i] + round2(s0, ar_shift)).clamp(grain_min, grain_max);
            cr.samples[i] = (cr.samples[i] + round2(s1, ar_shift)).clamp(grain_min, grain_max);
        }
    }
    vec![luma, cb, cr]
}

/// `ScalingLut[plane]` (§7.18.3.4): the piecewise linear scaling function of the plane's points.
fn scaling_lut(grain: &FilmGrain, plane: usize) -> [i32; 256] {
    let points = if plane == 0 || grain.chroma_scaling_from_luma {
        &grain.y_points
    } else if plane == 1 {
        &grain.cb_points
    } else {
        &grain.cr_points
    };
    let mut lut = [0; 256];
    let (Some(&(first_x, first_y)), Some(&(last_x, last_y))) = (points.first(), points.last())
    else {
        return lut;
    };
    lut[..usize::from(first_x)].fill(i32::from(first_y));
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let delta_x = i64::from(x1 - x0);
        let delta = (i64::from(y1) - i64::from(y0)) * ((65536 + (delta_x >> 1)) / delta_x);
        for x in 0..delta_x {
            lut[usize::from(x0) + x as usize] = i32::from(y0) + ((x * delta + 32768) >> 16) as i32;
        }
    }
    lut[usize::from(last_x)..].fill(i32::from(last_y));
    lut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_numbers_follow_the_specified_register() {
        // r = 1: bit = 1, r becomes 0x8000, and the top 8 bits are 0x80.
        let mut random = Random(1);
        assert_eq!(random.next(8), 0x80);
        assert_eq!(random.0, 0x8000);
        // r = 0x8000: bit = 0 (bit 12 is 0), r becomes 0x4000.
        assert_eq!(random.next(11), 0x4000 >> 5);
    }

    fn grain() -> FilmGrain {
        FilmGrain {
            grain_seed: 4321,
            y_points: vec![(16, 40), (32, 80)],
            chroma_scaling_from_luma: false,
            cb_points: Vec::new(),
            cr_points: Vec::new(),
            grain_scaling: 8,
            ar_coeff_lag: 0,
            ar_coeffs_y: Vec::new(),
            ar_coeffs_cb: Vec::new(),
            ar_coeffs_cr: Vec::new(),
            ar_coeff_shift: 6,
            grain_scale_shift: 0,
            cb_mult: (0, 0, 0),
            cr_mult: (0, 0, 0),
            overlap: false,
            clip_to_restricted_range: false,
        }
    }

    #[test]
    fn scaling_lut_interpolates_between_points() {
        let grain = grain();
        let lut = scaling_lut(&grain, 0);
        assert_eq!(lut[0], 40);
        assert_eq!(lut[16], 40);
        assert_eq!(lut[24], 60);
        assert_eq!(lut[32], 80);
        assert_eq!(lut[255], 80);
        assert_eq!(
            scaling_lut(&grain, 1),
            [0; 256],
            "no Cb points: no Cb noise"
        );
    }

    /// Restricted-range chroma is clipped at 240, or at the luma maximum (235) when the matrix is
    /// the identity. No aomenc test vector puts chroma noise in that band, so it is checked here.
    #[test]
    fn restricted_range_clips_chroma_at_240_or_235_for_identity() {
        use crate::Picture;
        let grain = FilmGrain {
            y_points: Vec::new(),
            cb_points: vec![(0, 255), (255, 255)],
            cb_mult: (128, 128, 256), // merged = orig
            clip_to_restricted_range: true,
            ..grain()
        };
        let picture = Picture {
            width: 64,
            height: 64,
            bit_depth: 8,
            subsampling_x: false,
            subsampling_y: false,
            planes: vec![vec![128; 64 * 64], vec![236; 64 * 64], vec![128; 64 * 64]],
        };
        let max_cb = |identity| {
            let mut picture = picture.clone();
            apply(
                picture.width,
                picture.height,
                picture.bit_depth,
                picture.subsampling_x,
                picture.subsampling_y,
                &mut picture.planes,
                &grain,
                identity,
            );
            assert_eq!(
                picture.planes[2],
                vec![128; 64 * 64],
                "no Cr points: Cr untouched"
            );
            assert_eq!(
                picture.planes[0],
                vec![128; 64 * 64],
                "no luma points: luma untouched"
            );
            *picture.planes[1].iter().max().unwrap()
        };
        assert_eq!(max_cb(false), 240);
        assert_eq!(max_cb(true), 235);
    }
}
