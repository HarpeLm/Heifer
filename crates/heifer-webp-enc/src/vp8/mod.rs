//! Lossy bitstream: VP8 key frames (RFC 6386).

mod analysis;
mod bool_enc;
mod convert;
mod filter;
mod fit;
mod frame;
mod macroblock;
mod modes;
mod quant;
mod threads;
mod tokens;
mod whole;

use std::sync::Mutex;

use heifer_webp_dec::vp8::tables::{AC_QUANT, DEFAULT_COEFF_PROBS};

use crate::vp8l::threads::effective;
use crate::{Error, SpeedPreset};
use analysis::Weights;
use convert::Planes;
use frame::{FilterParams, Frame, MAX_FIRST_PARTITION};
use macroblock::{Effort, MbInfo, Pass, Planned, Quantizers, RowOutput, Wavefront};
use quant::{IndexDeltas, Quantizer};
use threads::for_each_item;
use tokens::{TokenBuffer, TokenCosts, TokenStats};

/// Settings of [`encode`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Config {
    /// Quality from 0 (smallest files) to 100, on the scale of libwebp's `cwebp`.
    pub quality: f32,
    /// Speed and compression trade-off.
    pub speed: SpeedPreset,
    /// Number of threads (`0` = one per core; always one on WASM). The output does not depend on
    /// it.
    pub threads: usize,
    /// Whether to fit the colours to what decoders show, for sharper edges between colours.
    pub sharp_yuv: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            quality: 75.0,
            speed: SpeedPreset::Medium,
            threads: 0,
            sharp_yuv: false,
        }
    }
}

impl Config {
    /// Sets [`quality`](Self::quality).
    #[must_use]
    pub const fn with_quality(mut self, quality: f32) -> Self {
        self.quality = quality;
        self
    }

    /// Sets [`speed`](Self::speed).
    #[must_use]
    pub const fn with_speed(mut self, speed: SpeedPreset) -> Self {
        self.speed = speed;
        self
    }

    /// Sets [`sharp_yuv`](Self::sharp_yuv).
    #[must_use]
    pub const fn with_sharp_yuv(mut self, sharp_yuv: bool) -> Self {
        self.sharp_yuv = sharp_yuv;
        self
    }

    /// Sets [`threads`](Self::threads).
    #[must_use]
    pub const fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }
}

/// Largest width and height of a VP8 picture.
const MAX_SIZE: u32 = 16383;

/// Encodes an RGBA picture to the payload of a `VP8 ` chunk. Alpha is not stored: it only says how
/// much the colours matter.
pub fn encode(width: u32, height: u32, rgba: &[u8], config: &Config) -> Result<Vec<u8>, Error> {
    encode_picture(width, height, rgba, config, MAX_FIRST_PARTITION).map(|(data, ..)| data)
}

/// [`encode`], with the luma and chroma planes of whole macroblocks that decoders get, before
/// their loop filter then after it. `max_first` is the largest first partition: real pictures only
/// reach the limit of the format when they are huge.
#[doc(hidden)]
#[allow(clippy::type_complexity)] // For the tests only.
pub fn encode_with_reconstruction(
    width: u32,
    height: u32,
    rgba: &[u8],
    config: &Config,
    max_first: usize,
) -> Result<(Vec<u8>, [Vec<u8>; 3], [Vec<u8>; 3]), Error> {
    let (data, coded, filter) = encode_picture(width, height, rgba, config, max_first)?;
    let mut filtered = coded.planes.clone();
    filter::filter_rows(
        filtered.each_mut().map(|p| &mut p[..]),
        coded.mb_w,
        &coded.infos,
        |info| filter.levels[usize::from(info.segment)],
    );
    Ok((data, coded.planes, filtered))
}

/// [`encode`], with the luma and chroma that decoders get.
pub(crate) fn encode_shown(
    width: u32,
    height: u32,
    rgba: &[u8],
    config: &Config,
) -> Result<(Vec<u8>, [Vec<u8>; 3]), Error> {
    let (data, coded, filter) = encode_picture(width, height, rgba, config, MAX_FIRST_PARTITION)?;
    let Coded {
        mb_w,
        mut planes,
        infos,
        ..
    } = coded;
    let slices = planes.each_mut().map(|p| &mut p[..]);
    filter::filter_rows(slices, mb_w, &infos, |info| {
        filter.levels[usize::from(info.segment)]
    });
    // Without what completes the last macroblocks.
    for (plane, (side, shift)) in planes.iter_mut().zip([(16, 0), (8, 1), (8, 1)]) {
        let [columns, rows] = [width, height].map(|v| (v as usize).div_ceil(1 << shift));
        let stride = mb_w * side;
        for y in 1..rows {
            plane.copy_within(y * stride..y * stride + columns, y * columns);
        }
        plane.truncate(rows * columns);
    }
    Ok((data, planes))
}

fn encode_picture(
    width: u32,
    height: u32,
    rgba: &[u8],
    config: &Config,
    max_first: usize,
) -> Result<(Vec<u8>, Coded, FilterParams), Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidInput("the picture is empty"));
    }
    if width > MAX_SIZE || height > MAX_SIZE {
        return Err(Error::Unsupported(
            "WebP pictures over 16383 pixels wide or high",
        ));
    }
    if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return Err(Error::InvalidInput("the pixels do not match the size"));
    }
    if !(0.0..=100.0).contains(&config.quality) {
        return Err(Error::InvalidInput("the quality is not within 0 to 100"));
    }
    let threads = effective(config.threads);
    let source = Planes::from_rgba(
        width as usize,
        height as usize,
        rgba,
        config.sharp_yuv,
        threads,
    );
    let threads = threads.min(source.mb_h);
    let search = Search::new(config.speed);
    let weights = Weights::new(&source, threads);
    let chroma_weight = if config.sharp_yuv {
        SHARP_CHROMA_WEIGHT
    } else {
        CHROMA_WEIGHT
    };

    let mut coded = Coded::new(&source);
    // The modes of large pictures may not fit in the first partition: their bits then count for
    // more, and as a last resort there is a single mode, which always fits.
    // shortcut: a whole pass is lost each time, predict the size from the sampled rows if pictures
    // over 40 megapixels become common.
    for (mode_weight, single_mode) in [(1.0, false), (4.0, false), (16.0, false), (1.0, true)] {
        let plan = Plan::new(
            &source,
            base_step(config.quality, search.effort.trellis),
            &weights,
            single_mode,
            if config.sharp_yuv { SHARP_UV_DC } else { 0 },
        );
        let default_costs = TokenCosts::new(&DEFAULT_COEFF_PROBS);
        let mut pass = Pass {
            source: &source,
            quantizers: plan.quantizers,
            segment_bits: plan.segment_bits,
            segment_map: &plan.segment_map,
            lambda_map: &plan.lambda_map,
            costs: &default_costs,
            chroma_weight,
            effort: Effort {
                sub: 1,
                chroma: 1,
                quantizers: Quantizers::Planned,
                ..search.effort
            },
            mode_weight,
            single_mode,
        };
        let sampled_costs;
        if search.effort.trellis {
            let stats = sampled_stats(&pass, threads);
            sampled_costs = TokenCosts::new(&stats.estimated_probs());
            pass.costs = &sampled_costs;
        }
        pass.effort = search.effort;
        coded.run(&pass, threads);

        let probs = coded.stats().best_probs();
        let filter = FilterParams {
            levels: filter::Search {
                source: &source,
                planes: &coded.planes,
                infos: &coded.infos,
                weights: &weights.error,
                chroma_weight,
                steps: plan.indices.map(|i| f32::from(AC_QUANT[i as usize])),
                sampling: search.filter_sampling,
            }
            .levels(search.filter_ratios, threads),
        };
        let frame = Frame {
            width,
            height,
            mb_w: source.mb_w,
            indices: plan.indices,
            deltas: plan.deltas,
            filter,
            segmented: plan.segmented,
            skips: !single_mode,
            infos: &coded.infos,
            tokens: &coded.tokens,
            probs: &probs,
        };
        if let Some(data) = frame::write(&frame, max_first, threads)? {
            return Ok((data, coded, filter));
        }
    }
    Err(Error::Unsupported("too many macroblocks for a VP8 frame"))
}

/// What a speed preset looks for.
struct Search {
    effort: Effort,
    /// See [`filter::Search`].
    filter_sampling: usize,
    filter_ratios: &'static [f32],
}

impl Search {
    fn new(speed: SpeedPreset) -> Self {
        let effort = Effort {
            luma: 2,
            sub: 4,
            all_sub_modes: true,
            chroma: 2,
            trellis: true,
            quantizers: Quantizers::Planned,
        };
        match speed {
            SpeedPreset::Fast => Self {
                effort: Effort {
                    luma: 1,
                    sub: 1,
                    all_sub_modes: false,
                    chroma: 1,
                    trellis: false,
                    ..effort
                },
                filter_sampling: 24,
                filter_ratios: &[0.2, 0.4],
            },
            SpeedPreset::Medium => Self {
                effort,
                filter_sampling: 12,
                filter_ratios: &[0.12, 0.2, 0.3, 0.45, 0.65],
            },
            SpeedPreset::Thorough => Self {
                effort: Effort {
                    quantizers: Quantizers::Close,
                    ..effort
                },
                filter_sampling: 6,
                filter_ratios: &[0.1, 0.15, 0.2, 0.27, 0.35, 0.45, 0.6, 0.8],
            },
            SpeedPreset::Slow => Self {
                effort: Effort {
                    sub: 5,
                    chroma: 3,
                    quantizers: Quantizers::Two,
                    ..effort
                },
                filter_sampling: 6,
                filter_ratios: &[0.1, 0.15, 0.2, 0.27, 0.35, 0.45, 0.6, 0.8],
            },
        }
    }
}

/// Quantizer step for a quality, before adaptive quantization.
fn base_step(quality: f32, trellis: bool) -> f32 {
    // libwebp's scale, so that a quality means about the same here: the size is roughly
    // proportional to a line with a knee at 75, and to the cube of the quantizer index.
    let q = quality / 100.0;
    let size = if q < 0.75 {
        q * 2.0 / 3.0
    } else {
        2.0 * q - 1.0
    };
    let index = 127.0 * (1.0 - size.cbrt());
    let low = (index as usize).min(126);
    let [a, b] = [low, low + 1].map(|i| f32::from(AC_QUANT[i]));
    // Finer than libwebp's for the same error: trellis quantization drops more coefficients.
    let ratio = if trellis { 0.8 } else { 0.9 };
    (a + (b - a) * (index - low as f32)) * ratio
}

/// Typical quantizer step for a quality.
pub(crate) fn quantizer_step(quality: f32) -> f32 {
    base_step(quality, true)
}

/// Cost of a bit for each squared quantizer step, in squared error of the coefficients.
const LAMBDA: f32 = 0.065;
/// The same for text and line art: what a dropped coefficient leaves shows on the flat areas around.
const HARD_LAMBDA: f32 = 0.04;

/// Weight of the chroma error against that of luma. More than one: a chroma sample covers four
/// pixels, and changes all of red, green and blue.
const CHROMA_WEIGHT: f32 = 1.5;
/// The same when colours matter more.
const SHARP_CHROMA_WEIGHT: f32 = 2.0;
/// Offset of the quantizer index of chroma DC then: the finest that the format allows. It costs luma
/// 2% on graphics.
const SHARP_UV_DC: i32 = -15;

/// Quantizers of the segments, and what each macroblock is coded with.
struct Plan {
    indices: [i32; 4],
    deltas: IndexDeltas,
    quantizers: [Quantizer; 4],
    segmented: bool,
    segment_map: Vec<Planned>,
    segment_bits: [f32; 4],
    lambda_map: Vec<f32>,
}

impl Plan {
    fn new(source: &Planes, step: f32, weights: &Weights, one_segment: bool, uv_dc: i32) -> Self {
        // The best step goes with the square root of the cost of a bit: these are the logarithms
        // of the steps, over the base one.
        let mut targets: Vec<f32> = weights
            .error
            .iter()
            .map(|w| (-0.5 * w.max(1e-6).log2()).clamp(-1.3, 1.3))
            .collect();
        let index = |target: f32| nearest_index(step * target.exp2());
        let (mut segment_map, centres) = analysis::segments(&targets, &source.coverage);
        let mut indices = centres.map(index);
        let segmented = !one_segment
            && indices.iter().any(|&i| i != indices[0])
            && weights.worth_segments(source, step, &targets, &segment_map);
        if !segmented {
            // Right for the macroblocks that take the bits.
            let (mut sum, mut textured) = (0.0, 0f32);
            for (target, variance) in targets.iter().zip(&weights.variance) {
                if *variance > analysis::FLAT {
                    sum += target;
                    textured += 1.0;
                }
            }
            let mean = sum / textured.max(1.0);
            targets.fill(mean);
            segment_map.fill(Planned::default());
            indices = [index(mean); 4];
        }
        let bit = LAMBDA + (HARD_LAMBDA - LAMBDA) * weights.hard;
        let lambda_map = targets
            .iter()
            .zip(&weights.error)
            .map(|(t, w)| {
                let square = (2.0 * t).exp2();
                // Bits are worth less still where alpha hides more than the steps can follow.
                bit * step * step * square / (w * square).clamp(1e-3, 1.0)
            })
            .collect();

        // The offsets are shared by the segments: right for the middle one.
        let middle = nearest_index(step);
        let target = f32::from(AC_QUANT[middle as usize]) * Y2_AC_RATIO;
        let deltas = IndexDeltas {
            y2_ac: (nearest_index(target) - middle).min(15),
            uv_dc,
        };
        let mut counts = [0usize; 4];
        for planned in &segment_map {
            counts[usize::from(planned.segment & 3)] += 1;
        }
        let total = segment_map.len() as f32;
        Self {
            indices,
            deltas,
            quantizers: indices.map(|index| Quantizer::new(index, &deltas)),
            segmented,
            segment_map,
            segment_bits: counts.map(|n| (total / n.max(1) as f32).log2()),
            lambda_map,
        }
    }
}

/// Step of the second-order AC coefficients against their nominal one, too fine by itself: their
/// error is spread over 16 blocks.
const Y2_AC_RATIO: f32 = 1.3;

/// Index whose AC step is the closest to `step`.
fn nearest_index(step: f32) -> i32 {
    let after = AC_QUANT.partition_point(|&s| f32::from(s) < step).min(127);
    let before = after.saturating_sub(1);
    let distance = |i: usize| (f32::from(AC_QUANT[i]) - step).abs();
    if distance(before) < distance(after) {
        before as i32
    } else {
        after as i32
    }
}

/// Tokens of one row in eight, each coded on its own: enough to know what tokens cost.
fn sampled_stats(pass: &Pass<'_>, threads: usize) -> TokenStats {
    const STEP: usize = 8;
    let source = pass.source;
    let mb_w = source.mb_w;
    let total = Mutex::new(TokenStats::new());
    let rows = (source.mb_h.min(STEP) / 2..source.mb_h).step_by(STEP);
    for_each_item(rows, threads, |mb_y| {
        let mut y = vec![0; mb_w * 256];
        let mut uv = [vec![0; mb_w * 64], vec![0; mb_w * 64]];
        let mut tokens = TokenBuffer::default();
        let out = RowOutput {
            y: &mut y,
            uv: uv.each_mut().map(|v| &mut v[..]),
            infos: &mut vec![MbInfo::default(); mb_w],
            tokens: &mut tokens,
        };
        let wavefront = Wavefront::below_source(source, mb_y);
        macroblock::encode_row(pass, &wavefront, mb_y, out);
        tokens.count(&mut total.lock().unwrap_or_else(|e| e.into_inner()));
    });
    total.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// The outcome of a pass over the picture.
struct Coded {
    mb_w: usize,
    planes: [Vec<u8>; 3],
    infos: Vec<MbInfo>,
    tokens: Vec<TokenBuffer>,
}

impl Coded {
    fn new(source: &Planes) -> Self {
        let count = source.mb_w * source.mb_h;
        Self {
            mb_w: source.mb_w,
            planes: [256, 64, 64].map(|n| vec![0; count * n]),
            infos: vec![MbInfo::default(); count],
            tokens: std::iter::repeat_with(TokenBuffer::default)
                .take(source.mb_h)
                .collect(),
        }
    }

    fn run(&mut self, pass: &Pass<'_>, threads: usize) {
        let wavefront = Wavefront::new(self.mb_w, self.tokens.len());
        let [y, u, v] = &mut self.planes;
        let rows = y
            .chunks_exact_mut(self.mb_w * 256)
            .zip(u.chunks_exact_mut(self.mb_w * 64))
            .zip(v.chunks_exact_mut(self.mb_w * 64))
            .zip(self.infos.chunks_exact_mut(self.mb_w))
            .zip(&mut self.tokens)
            .enumerate();
        for_each_item(rows, threads, |(mb_y, ((((y, u), v), infos), tokens))| {
            tokens.clear();
            let out = RowOutput {
                y,
                uv: [u, v],
                infos,
                tokens,
            };
            macroblock::encode_row(pass, &wavefront, mb_y, out);
        });
    }

    fn stats(&self) -> TokenStats {
        let mut stats = TokenStats::new();
        for row in &self.tokens {
            row.count(&mut stats);
        }
        stats
    }
}
