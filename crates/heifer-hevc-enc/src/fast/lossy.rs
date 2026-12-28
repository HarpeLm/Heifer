//! Pictures with loss, for [`SpeedPreset::Fastest`](crate::SpeedPreset::Fastest),
//! [`SpeedPreset::Fast`](crate::SpeedPreset::Fast) and, but in 4:4:4,
//! [`SpeedPreset::Medium`](crate::SpeedPreset::Medium),
//! [`SpeedPreset::Thorough`](crate::SpeedPreset::Thorough) and
//! [`SpeedPreset::Slow`](crate::SpeedPreset::Slow).
//!
//! Sizes and modes of the blocks are decided from the source, for all rows at once; rows are then
//! predicted from what was decoded, transformed, quantized and coded in one pass, each two tree
//! blocks behind the one above. Nothing is coded twice, and since the in-loop filters do not take
//! part in intra prediction, they are left to the decoder: deblocking is on.
//!
//! `Fast` takes these decisions as hints: before a tree block is coded, [`search`] compares sizes
//! and modes around them on what was decoded, by their errors and bits, and chooses levels and SAO.
//! `Medium` compares more modes, and transforms of half the size, weighs the errors of 8×8 blocks by
//! their activity, and chooses SAO on deblocked samples. `Thorough` always tries the larger
//! sizes, and counts chroma in the choice of sizes. `Slow` also compares more modes and all sizes.
//! All of them count errors in fine details less than in the mean of a block, as the eye does.

use super::coder::ResidualTools;
use super::intra::{Around, Refs, predict, smooths};
use super::transform::{forward, forward_dst, inverse, inverse_dst, satd8};
use super::*;
use crate::encoder::SpeedPreset;
use crate::sao::{self, CtbSao};
use deblock::Edges;
use heifer_hevc_dec::syntax::SaoParams;
use search::{AllRates, Costs, Reach, Search, TreeCosts};

mod deblock;
mod search;

/// Costs count squared errors in units of `(quantization step / 64)²`: the Lagrangian is then the
/// same for every QP.
const FRACTION: u32 = 6;

/// Pictures with at most so many tree blocks that are not flat are one substream: starting one per
/// row, which lets readers use threads, takes up to a tenth of a small file. Fuzzed pictures have
/// nine at most.
const SMALL: usize = if cfg!(fuzzing) { 2 } else { 256 };

/// `Medium` raises that limit with the quantization step from this QP on: the rows of coarser
/// pictures have fewer bits.
const COARSE_FROM: i32 = 28;

/// The Lagrangian: the cost of a bit.
const BIT: u32 = 310;

/// Added to 1/64 levels before they are cut to whole ones: a dead zone of about a third.
const ROUND: u32 = 21;

/// Estimated bits of a level that is not zero, in quarters, besides those of its magnitude.
const LEVEL_BITS: u32 = 6;

/// Bits below which a block of 32×32, or of 16×16 samples is not split.
const ENOUGH_32: u32 = 80;
const ENOUGH_16: u32 = 60;

/// The mean logarithm of the variance below which 32×32 blocks are tried before smaller ones.
const FLAT: f64 = 6.2;

/// The cost of a bit of the SAO parameters.
const SAO_BIT: u32 = 360;

/// 8×8 blocks that cost fewer bits than this are not split.
const SMALL_FROM: u32 = 60;

/// What the split costs besides the four blocks.
const SMALL_BITS: u32 = 14;

/// The cost of a bit of the mode, in 1/64 of the quantization step.
const MODE_BIT: u32 = 32;

/// What hiding a sign pays for a level that comes or saves for one that goes, in 1/64 of a level.
const HIDE: i32 = 16;

/// `pps_tc_offset_div2`: SSIMULACRA2 and SSIM both prefer a deblocking weaker than the default.
const TC_OFFSET: i32 = -2;

/// Of the variance of luma, what that of chroma is at least in pictures that are not nearly grey.
const COLOURED: f64 = 0.01;

/// Encodes a 4:2:0, 4:4:4 or monochrome picture whose planes were checked by the caller.
pub(crate) fn encode_lossy(
    width: u32,
    height: u32,
    rows16: &Rows16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
) -> EncodedPicture {
    let (w, h) = (width as usize, height as usize);
    let chroma_format = options.chroma_format.idc();
    let half = u32::from(chroma_format == 1);
    let rows = h.div_ceil(CTB);
    let bit_depth = rows16.bit_depth;
    let source = &Source {
        rows: rows16,
        width: w,
        height: h,
        half: half as usize,
        mono: chroma_format == 0,
    };
    let components = if source.mono { 1 } else { 3 };
    let thorough = !matches!(config.speed, SpeedPreset::Fastest | SpeedPreset::Fast);
    let rates = (config.speed != SpeedPreset::Fastest).then(|| AllRates::new(thorough));
    let survey = Survey::new(source, config);
    let coloured = {
        let [y, cb, cr] = survey.details.map(|d| d.mean(bit_depth));
        cb + cr >= COLOURED * y
    };
    let mut params = StreamParams {
        width: width.next_multiple_of(CTB as u32),
        height: height.next_multiple_of(CTB as u32),
        output_width: width.next_multiple_of(1 + half),
        output_height: height.next_multiple_of(1 + half),
        chroma_format,
        bit_depth,
        qp: i32::from(config.qp),
        full_range: config.full_range,
        colour: config.colour,
        lossless: false,
        inter: false,
        reorder_pics: 0,
        wpp: rows > 1,
        log2_ctb: LOG2_CTB,
        tu_depth: u8::from(thorough),
        range_tools: RangeTools::default(),
        sao: config.speed != SpeedPreset::Fastest,
        transform_skip: config.speed != SpeedPreset::Fastest,
        qp_delta_depth: 0,
        // Without SAO, it gains nothing.
        tc_offset: if config.speed == SpeedPreset::Fastest {
            0
        } else {
            TC_OFFSET
        },
        // One less in 4:2:0: sizes are chosen for luma only, which costs chroma quality. With more
        // sizes and modes, only nearly grey pictures need it, where it costs few bits.
        chroma_qp_offset: chroma_qp_offset(&survey.details, bit_depth, options)
            - i32::from(chroma_format == 1 && !(thorough && coloured)),
    };
    let columns = params.width as usize / CTB;
    if rates.is_some() {
        // The mean logarithm of a flat block is that of the constant.
        let busy = survey.energies.iter().filter(|&&e| e > 5.9).count();
        let coarse = if thorough {
            (params.qp - COARSE_FROM).clamp(0, 18)
        } else {
            0
        };
        params.wpp &= busy as f64 > SMALL as f64 * 2f64.powf(f64::from(coarse) / 6.0);
    }
    #[cfg(test)]
    let kept = Mutex::new([0, 1, 2].map(|c| {
        let half = if c > 0 { half } else { 0 };
        vec![0; (params.width >> half) as usize * ((rows * CTB) >> half)]
    }));
    let picture = Picture {
        width: params.width as usize,
        height: rows * CTB,
        src: &[],
        half: half as usize,
        bit_depth,
        qp: params.qp,
        chroma_offset: params.chroma_qp_offset,
        qps: &survey.qps,
        energies: &survey.energies,
        initial: Contexts::new(params.qp),
        wpp: params.wpp,
        rates: rates.as_ref(),
        thorough,
        reach: match config.speed {
            SpeedPreset::Slow => &Reach::SLOW,
            SpeedPreset::Thorough => &Reach::THOROUGH,
            SpeedPreset::Medium => &Reach::MEDIUM,
            _ => &Reach::FAST,
        },
        #[cfg(test)]
        kept: &kept,
    };
    let starts: Vec<OnceLock<Contexts>> = (0..=rows).map(|_| OnceLock::new()).collect();
    let _ = starts[0].set(picture.initial);
    let coders: Vec<Mutex<Option<(Coder, i32)>>> = (0..=rows).map(|_| Mutex::new(None)).collect();
    let edges: Vec<OnceLock<Edge>> = (0..rows * columns).map(|_| OnceLock::new()).collect();
    let threads = threads_for(picture.width * picture.height, config.threads).min(rows);
    let mut substreams = code_rows(
        (picture.width, rows),
        threads,
        Scratch::default,
        |y, scratch| {
            // Decisions are made on luma. One thread codes the row next, with all its planes.
            let count = if threads > 1 { 1 } else { components };
            let src = &scratch.band.load(source, y, count)[..1];
            Picture { src, ..picture }.decide_row(y)
        },
        |y, decided, depths, scratch| {
            let above = (y > 0).then(|| &edges[(y - 1) * columns..][..columns]);
            let here = &edges[y * columns..][..columns];
            let (start, next) = (&starts[y], &starts[y + 1]);
            let coders = [&coders[y], &coders[y + 1]];
            let Scratch {
                bytes,
                decoded,
                band,
            } = scratch;
            let src = band.load(source, y, components);
            Picture { src, ..picture }.code_row(
                (y, decided, depths),
                (start, above),
                (next, here),
                coders,
                (bytes, decoded),
            )
        },
    );
    #[cfg(test)]
    DECODED.set(kept.into_inner().unwrap());
    substreams.retain(|s| !s.is_empty());
    encoded(&params, substreams)
}

/// The last lines of the planes of a coded tree block, its coding depths there, and its SAO, for
/// the row below.
type Edge = ([[u16; CTB]; 3], [u8; CTB / 8], SaoParams);

/// Buffers that a thread keeps from row to row.
#[derive(Default)]
struct Scratch {
    bytes: Vec<u8>,
    /// The decoded samples of the row, below the last line of the row above.
    decoded: [Vec<u16>; 3],
    band: Band,
}

#[derive(Clone, Copy)]
struct Picture<'a> {
    width: usize,
    height: usize,
    /// The planes of the row at hand.
    src: &'a [Plane],
    /// 1 when chroma has half the width and height.
    half: usize,
    bit_depth: u8,
    qp: i32,
    chroma_offset: i32,
    /// The QP of each coding tree block.
    qps: &'a [i32],
    /// How busy each coding tree block is: the mean logarithm of the variance of its
    /// 8×8 blocks.
    energies: &'a [f64],
    initial: Contexts,
    wpp: bool,
    /// For the presets that compare modes and levels by their bits.
    rates: Option<&'a AllRates>,
    /// Whether to search as `Medium` and the slower presets do.
    thorough: bool,
    reach: &'a Reach,
    #[cfg(test)]
    kept: &'a Mutex<[Vec<u16>; 3]>,
}

#[cfg(test)]
thread_local! {
    /// The planes of the last picture coded by this thread as its encoder decoded them, before the
    /// in-loop filters.
    pub(super) static DECODED: std::cell::RefCell<[Vec<u16>; 3]> = const {
        std::cell::RefCell::new([const { Vec::new() }; 3])
    };
}

/// Quantization with a QP, for blocks of a size.
#[derive(Clone, Copy)]
struct Quantizer {
    scale: u32,
    /// Shift of the scaled coefficients to 1/64 of a level.
    shift: u32,
    back: i32,
    back_shift: u32,
}

impl Quantizer {
    /// `qp` includes the offset of the bit depth.
    fn new(qp: i32, log2: u32, bit_depth: u8) -> Self {
        const SCALE: [u32; 6] = [26214, 23302, 20560, 18396, 16384, 14564];
        const BACK: [i32; 6] = [40, 45, 51, 57, 64, 72];
        let (period, rest) = (qp as u32 / 6, qp as usize % 6);
        let depth = u32::from(bit_depth);
        Self {
            scale: SCALE[rest],
            shift: 14 + period + 15 - depth - log2 - FRACTION,
            back: (16 * BACK[rest]) << period,
            back_shift: depth + log2 - 5,
        }
    }

    /// The magnitude of a coefficient in 1/64 of a level.
    #[inline(always)]
    fn exact(&self, c: i32) -> u32 {
        (c.unsigned_abs() * self.scale) >> self.shift
    }

    #[inline(always)]
    fn restore(&self, level: i16) -> i32 {
        let v = i32::from(level).wrapping_mul(self.back);
        ((v + (1 << (self.back_shift - 1))) >> self.back_shift).clamp(-32768, 32767)
    }
}

/// The logarithm of the activity of 8×8 samples, as SSIM sees it.
fn energy(plane: &Plane, x: usize, y: usize, shift: u8) -> f64 {
    let (mut sum, mut squares) = (0u32, 0u32);
    for y in y..y + 8 {
        for &v in &plane.samples[plane.at(x, y)..][..8] {
            let v = u32::from(v >> shift);
            sum += v;
            squares += v * v;
        }
    }
    let variance = f64::from(squares) / 64.0 - f64::from(sum).powi(2) / 4096.0;
    (2.0 * variance + 58.5).log2()
}

/// What the coding needs to know of the whole picture.
struct Survey {
    /// The QP of each coding tree block.
    qps: Vec<i32>,
    energies: Vec<f64>,
    /// Of the planes, where the offset of chroma depends on them.
    details: [Detail; 3],
}

impl Survey {
    /// The QP of each tree block is lower where the picture is smooth, higher where it is busy, as
    /// in the other presets.
    fn new(source: &Source<'_>, config: &EncoderConfig) -> Self {
        let columns = source.width.div_ceil(CTB);
        let rows = source.height.div_ceil(CTB);
        let shift = source.rows.bit_depth - 8;
        let thorough = !matches!(config.speed, SpeedPreset::Fastest | SpeedPreset::Fast);
        let planes = if source.mono || source.half > 0 && !thorough {
            1
        } else {
            3
        };
        let of_rows = for_rows(
            rows,
            threads_for(columns * rows * CTB * CTB / 8, config.threads),
            Band::default,
            |row, band| {
                let src = band.load(source, row, planes);
                let plane = &src[0];
                let energies = (0..columns)
                    .map(|c| {
                        let (x, y) = (c * CTB, row * CTB);
                        let windows =
                            (0..16).map(|i| energy(plane, x + i % 4 * 8, y + i / 4 * 8, shift));
                        windows.sum::<f64>() / 16.0
                    })
                    .collect::<Vec<_>>();
                let mut details = [Detail::default(); 3];
                if planes == 3 {
                    let lines = CTB.min(source.height - row * CTB);
                    for (c, (detail, p)) in details.iter_mut().zip(src).enumerate() {
                        let half = if c > 0 { source.half } else { 0 };
                        let at = p.at(0, (row * CTB) >> half);
                        let samples = &p.samples[at..][..(lines >> half) * p.width];
                        *detail = Detail::of(samples, p.width, source.width >> half);
                    }
                }
                (energies, details)
            },
        );
        let mut details = [Detail::default(); 3];
        for (_, of_row) in &of_rows {
            for (all, of_row) in details.iter_mut().zip(of_row) {
                all.add(of_row);
            }
        }
        let energies: Vec<f64> = of_rows.into_iter().flat_map(|(e, _)| e).collect();
        let mean = energies.iter().sum::<f64>() / energies.len() as f64;
        let strength = if config.speed == SpeedPreset::Fastest {
            1.4
        } else {
            1.6
        };
        let qp = i32::from(config.qp);
        let qps = energies
            .iter()
            .map(|e| {
                let delta = (strength * (e - mean)).round() as i32;
                (qp + delta.clamp(-8, 8)).clamp(0, 51)
            })
            .collect();
        Self {
            qps,
            energies,
            details,
        }
    }
}

/// The cost of a block over that of its parts, in 1/32. A block that was not tried costs `u32::MAX`.
fn gain(whole: u32, split: u32) -> u8 {
    (u64::from(whole) * 32 / u64::from(split.max(1))).min(255) as u8
}

impl Picture<'_> {
    /// The QPs of the three planes for a luma QP, with the offset of the bit depth.
    fn plane_qps(&self, qp: i32) -> [i32; 3] {
        let c = (qp + self.chroma_offset).max(-6 * (i32::from(self.bit_depth) - 8));
        let c = match self.half {
            1 if c >= 30 => crate::transform::chroma_qp(c),
            _ => c.min(51),
        };
        [qp, c, c].map(|qp| qp + 6 * (i32::from(self.bit_depth) - 8))
    }

    fn decide_row(&self, row: usize) -> Decided {
        Decided::new(self.width, row * CTB, |x, modes, units| {
            let at = row * (self.width / CTB) + x / CTB;
            let quantizers = self.quantizers(self.qps[at])[0];
            let flat = self.energies[at] < FLAT;
            self.decide((x, row * CTB), flat, &quantizers, modes, units);
        })
    }

    /// Codes a row of coding tree blocks; returns its substream.
    fn code_row(
        &self,
        (row, decided, depths): (usize, &Decided, &Depths),
        (start, above): (&OnceLock<Contexts>, Option<&[OnceLock<Edge>]>),
        (next, edges): (&OnceLock<Contexts>, &[OnceLock<Edge>]),
        // Without a substream per row, the coder and its last QP go from row to row.
        [coder_above, coder_below]: [&Mutex<Option<(Coder, i32)>>; 2],
        (bytes, decoded): (&mut Vec<u8>, &mut [Vec<u16>; 3]),
    ) -> Vec<u8> {
        let _contexts = Release(next, || self.initial);
        let _edges: Vec<_> = edges
            .iter()
            .map(|e| Release(e, || ([[0; CTB]; 3], [0; CTB / 8], SaoParams::default())))
            .collect();
        let y0 = row * CTB;
        let decided_units = decided.take_units();
        let Decided {
            modes: decided_modes,
            ends,
            ..
        } = decided;
        let mut searched = self.rates.as_ref().map(|_| Modes::new(self.width, y0));
        let mut found = Vec::new();
        let mut depths = depths.clone();
        let columns = self.width / CTB;
        for (c, plane) in decoded.iter_mut().enumerate().take(self.src.len()) {
            let half = if c > 0 { self.half } else { 0 };
            plane.resize((self.width >> half) * ((CTB >> half) + 1), 0);
        }
        // What the next tree block needs of the row above, once it is there.
        let wait = |x: usize, decoded: &mut [Vec<u16>; 3], depths: &mut Depths| {
            let Some(edge) = above.and_then(|a| a.get(x)) else {
                return;
            };
            let (lines, below, _) = edge.wait();
            depths.depths[x * (CTB / 8)..][..CTB / 8].copy_from_slice(below);
            for (c, (plane, line)) in decoded.iter_mut().zip(lines).enumerate() {
                if c < self.src.len() {
                    let n = if c > 0 { CTB >> self.half } else { CTB };
                    plane[x * n..][..n].copy_from_slice(&line[..n]);
                }
            }
        };
        wait(0, decoded, &mut depths);
        if columns > 1 {
            wait(1, decoded, &mut depths);
        }
        let start = start.wait();
        let carried = coder_above.lock().ok().and_then(|mut c| c.take());
        let (mut coder, mut qp) =
            carried.unwrap_or_else(|| (Coder::new(*start, std::mem::take(bytes)), self.qp));
        let (mut levels, mut exact) = ([[[0; 16]; 64]; 3], [[0; 16]; 64]);
        let mut from = 0;
        let mut written: Vec<Coded> = Vec::new();
        let mut left = None;
        let mut costs = self.rates.map(TreeCosts::new);
        for (i, &end) in ends.iter().enumerate() {
            if i > 0 {
                wait(i + 1, decoded, &mut depths);
            }
            let mut units = &decided_units[from..end];
            from = end;
            let target = self.qps[row * columns + i];
            let quantizers = self.quantizers(target);
            let mut modes = decided_modes;
            let models = &coder.contexts.models;
            if let (Some(rates), Some(costs)) = (self.rates, &mut costs) {
                let shift = self.bit_depth - 8;
                let classes = search::classes(std::array::from_fn(|k| {
                    let (x, y) = (i * CTB + k % 4 * 8, y0 + k / 4 * 8);
                    energy(&self.src[0], x, y, shift)
                }));
                costs.update(rates, classes, models);
            }
            let mut chosen = None;
            let mut colours = Vec::new();
            if let (Some(costs), Some(searched)) = (&costs, &mut searched) {
                found.clear();
                let buffers = (&mut *decoded, &mut levels, &mut exact);
                let mut search = Search::new(costs, &quantizers, buffers, searched, y0);
                search.hint(units);
                self.search((i * CTB, y0), LOG2_CTB, &mut search, &mut found, u32::MAX);
                chosen = Some(search.coded);
                colours = search.colours;
                depths.set(&found);
                (units, modes) = (&found, searched);
            }
            let mut rest = units.iter();
            let mut block = Block {
                quantizers,
                delta: Some(target - qp),
                modes,
                decoded,
                levels: &mut levels,
                exact: &mut exact,
                costs: costs.as_ref().map(TreeCosts::chroma),
                chosen,
                paid: None,
                y0,
            };
            let at = (i * CTB, y0);
            written.clear();
            let mut first = 0;
            let mut colours = colours.into_iter();
            for unit in units {
                let mut coded = colours.next().unwrap_or_else(|| Coded::new(unit, first));
                self.decode_luma(unit, &mut coded, &mut block);
                if !self.reach.colour {
                    self.decode_colour(unit, &mut coded, &mut block);
                }
                written.push(coded);
                first += 1 << (2 * (unit.log2 - 2));
            }
            #[cfg(test)]
            for (c, kept) in self.kept.lock().unwrap().iter_mut().enumerate() {
                if c < self.src.len() {
                    let half = if c > 0 { self.half } else { 0 };
                    let (n, stride) = (CTB >> half, self.width >> half);
                    for y in 0..n {
                        kept[(row * n + y) * stride + i * n..][..n]
                            .copy_from_slice(&block.decoded[c][(y + 1) * stride + i * n..][..n]);
                    }
                }
            }
            let mut sao = SaoParams::default();
            if self.rates.is_some() {
                let up = above.and_then(|a| a[i].get()).map(|e| e.2);
                let choice = self.choose_sao((i * CTB, y0), block.decoded, target, left, up, units);
                let mut code = |model: Option<usize>, value: u32, bits: u32| match model {
                    Some(model) => coder.bin(model, value != 0),
                    None => coder.bypass(value, bits),
                };
                let inside = (i > 0, row > 0);
                let colour = self.src.len() == 3;
                sao::write(&mut code, &choice.0, inside, colour, self.bit_depth);
                sao = choice.1;
                left = Some(sao);
            }
            let mut decoded_units = written.iter();
            let mut code = |coder: &mut Coder, unit: &Unit| {
                if let Some(coded) = decoded_units.next() {
                    self.code_unit(coder, unit, coded, &mut block);
                }
            };
            depths.code_tree(&mut coder, at, LOG2_CTB, &mut rest, &mut code);
            if block.delta.is_none() {
                qp = target;
            }
            let mut edge = ([[0; CTB]; 3], [0; CTB / 8], sao);
            let last = depths.stride * (CTB / 8) + i * (CTB / 8);
            edge.1.copy_from_slice(&depths.depths[last..][..CTB / 8]);
            for (c, line) in edge.0.iter_mut().enumerate().take(self.src.len()) {
                let half = if c > 0 { self.half } else { 0 };
                let (n, stride) = (CTB >> half, self.width >> half);
                line[..n].copy_from_slice(&decoded[c][n * stride + i * n..][..n]);
            }
            let _ = edges[i].set(edge);
            if i == 1 && self.wpp {
                let _ = next.set(coder.contexts);
            }
            if i + 1 < columns || y0 + CTB < self.height {
                coder.go_on();
            }
        }
        if !self.wpp && y0 + CTB < self.height {
            let contexts = coder.contexts;
            if let Ok(mut below) = coder_below.lock() {
                *below = Some((coder, qp));
            }
            let _ = next.set(contexts);
            return Vec::new();
        }
        *bytes = coder.finish();
        let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 64);
        escape(bytes, &mut out);
        out
    }

    /// Per plane, the quantizers of blocks of 4 to 32 samples.
    fn quantizers(&self, qp: i32) -> [[Quantizer; 4]; 3] {
        self.plane_qps(qp)
            .map(|qp| [2, 3, 4, 5].map(|log2| Quantizer::new(qp, log2, self.bit_depth)))
    }

    /// Chooses how to code a coding tree block.
    fn decide(
        &self,
        (x, y): (usize, usize),
        flat: bool,
        quantizers: &[Quantizer; 4],
        modes: &mut Modes,
        units: &mut Vec<Unit>,
    ) {
        let first = units.len();
        // Flat areas stop at the first blocks tried.
        let mut whole = (u32::MAX, 0);
        if flat {
            whole = self.try_block::<32, 16>(x, y, &quantizers[3], modes);
        }
        let mut split = 0;
        if whole.0 > ENOUGH_32 * BIT {
            for k in 0..4 {
                let (x, y) = (x + (k & 1) * 16, y + (k >> 1) * 16);
                split += self.decide16(x, y, quantizers, modes, units);
            }
            // Where a quarter was split, the whole never wins.
            if !flat && units.len() == first + 4 {
                whole = self.try_block::<32, 16>(x, y, &quantizers[3], modes);
            }
        }
        if whole.0 <= split || split == 0 {
            units.truncate(first);
            units.push(Unit::new(x, y, 5, whole.1));
            modes.set(x, y, 32, whole.1);
        } else {
            let gain = gain(whole.0, split);
            for unit in &mut units[first..] {
                unit.gains[2] = gain;
            }
        }
    }

    /// Chooses how to code 16×16 samples; returns their cost.
    fn decide16(
        &self,
        x: usize,
        y: usize,
        quantizers: &[Quantizer; 4],
        modes: &mut Modes,
        units: &mut Vec<Unit>,
    ) -> u32 {
        let first = units.len();
        let (whole, mode) = self.try_block::<16, 8>(x, y, &quantizers[2], modes);
        if whole > ENOUGH_16 * BIT {
            let mut split = 0;
            for k in 0..4 {
                let (x, y) = (x + (k & 1) * 8, y + (k >> 1) * 8);
                let (cost, mode) = self.try_block::<8, 4>(x, y, &quantizers[1], modes);
                modes.set(x, y, 8, mode);
                let mut unit = Unit::new(x, y, 3, mode);
                split += self.try_small(&mut unit, cost, &quantizers[0], modes);
                units.push(unit);
            }
            if split < whole {
                let gain = gain(whole, split);
                for unit in &mut units[first..] {
                    unit.gains[1] = gain;
                }
                return split;
            }
        }
        units.truncate(first);
        units.push(Unit::new(x, y, 4, mode));
        modes.set(x, y, 16, mode);
        whole
    }

    /// Splits the 8×8 unit, of cost `cost`, into 4×4 blocks if that is better; returns its cost.
    fn try_small(
        &self,
        unit: &mut Unit,
        cost: u32,
        quantizer: &Quantizer,
        modes: &mut Modes,
    ) -> u32 {
        if cost < SMALL_FROM * BIT {
            return cost;
        }
        let p = &self.src[0];
        let mode = unit.blocks[0].mode;
        let mut blocks = unit.blocks;
        let mut split = SMALL_BITS * BIT;
        for (k, block) in blocks.iter_mut().enumerate() {
            let (x, y) = (unit.x + (k & 1) * 4, unit.y + (k >> 1) * 4);
            let at = p.at(x, y);
            let mut refs = Refs::EMPTY;
            let around = Around::new(x, y, 4, self.width);
            refs.read(&p.samples, p.width, at, 4, around, self.bit_depth);
            let likely = modes.likely(x, y);
            let mut best = (u32::MAX, 0);
            let mut attempt = |mode: u8| {
                let pred = self.predicted::<4>(0, &refs, mode);
                let mut r = [[0i32; 4]; 4];
                for (j, (r, p)) in r.iter_mut().zip(&pred).enumerate() {
                    let row = &self.src[0].samples[at + j * self.width..][..4];
                    for ((r, &s), &p) in r.iter_mut().zip(row).zip(p) {
                        *r = i32::from(s) - i32::from(p);
                    }
                }
                let bits = if likely.contains(&mode) { 3 } else { 6 };
                let c = forward_dst(&r, self.bit_depth);
                let cost = rate_distortion(&c, quantizer) + bits * BIT;
                if cost < best.0 {
                    best = (cost, mode);
                }
            };
            for mode in [0, 1, 10, 26] {
                attempt(mode);
            }
            if ![0, 1, 10, 26].contains(&mode) {
                attempt(mode);
            }
            block.mode = best.1;
            modes.set(x, y, 4, best.1);
            split += best.0;
            if split >= cost {
                modes.set(unit.x, unit.y, 8, mode);
                return cost;
            }
        }
        unit.four = true;
        unit.blocks = blocks;
        unit.gains[0] = gain(cost, split);
        split
    }

    /// The prediction of a block of plane `c` by `mode`, from references smoothed as it needs.
    #[inline(always)]
    fn predicted<const N: usize>(&self, c: usize, refs: &Refs, mode: u8) -> [[u16; N]; N] {
        let max = (1 << self.bit_depth) - 1;
        let mut pred = [[0u16; N]; N];
        predict(refs, mode, c == 0 && N < 32, max, &mut pred);
        if (2..18).contains(&mode) {
            let turned = pred;
            for (j, row) in pred.iter_mut().enumerate() {
                for (i, p) in row.iter_mut().enumerate() {
                    *p = turned[i][j];
                }
            }
        }
        pred
    }

    /// The best mode of a block by its Hadamard cost, and its estimated cost.
    #[inline(never)]
    fn try_block<const N: usize, const H: usize>(
        &self,
        x: usize,
        y: usize,
        quantizer: &Quantizer,
        modes: &Modes,
    ) -> (u32, u8) {
        let p = &self.src[0];
        let at = p.at(x, y);
        let mut refs = Refs::EMPTY;
        let around = Around::new(x, y, N, self.width);
        refs.read(&p.samples, p.width, at, N, around, self.bit_depth);
        let mut smoothed = Refs::EMPTY;
        if N < 32 || !refs.strong(self.bit_depth, &mut smoothed) {
            refs.smooth(N, &mut smoothed);
        }
        let mut source = [[[0i16; N]; N]; 2];
        for j in 0..N {
            let row = &p.samples[at + j * p.width..][..N];
            for i in 0..N {
                source[0][j][i] = row[i] as i16;
                source[1][i][j] = row[i] as i16;
            }
        }
        let likely = modes.likely(x, y);
        // One step of the quantizer is worth this many bits of mode.
        let bit = (1u32 << (quantizer.shift + FRACTION)) / quantizer.scale;
        let bit = (bit >> (15 - u32::from(self.bit_depth) - N.ilog2())) * MODE_BIT / 64;
        let mut best = (u32::MAX, 0, [[0i16; N]; N]);
        let mut attempt = |mode: u8| {
            let refs = if smooths(mode, N) { &smoothed } else { &refs };
            let mut pred = [[0u16; N]; N];
            predict(refs, mode, N < 32, (1 << self.bit_depth) - 1, &mut pred);
            let mut r = source[usize::from((2..18).contains(&mode))];
            for (r, &p) in r.as_flattened_mut().iter_mut().zip(pred.as_flattened()) {
                *r -= p as i16;
            }
            let bits = match likely.iter().position(|&m| m == mode) {
                Some(0) => 2 * bit,
                Some(_) => 3 * bit,
                None => 6 * bit,
            };
            let limit = best.0.saturating_sub(bits);
            let cost = bits + search::hadamard(&r, self.bit_depth, limit);
            if cost < best.0 {
                best = (cost, mode, r);
            }
        };
        attempt(0);
        attempt(1);
        let angle = direction(&source[0]);
        attempt(angle);
        if N < 32 {
            for mode in [angle - 2, angle + 2] {
                if (2..=34).contains(&mode) {
                    attempt(mode);
                }
            }
            for mode in likely {
                if mode > 1 && mode.abs_diff(angle) > 2 {
                    attempt(mode);
                }
            }
        }
        let (_, mode, r) = best;
        let bits = if likely.contains(&mode) { 3 } else { 6 } + 3;
        let c = forward::<N, H>(&r.map(|row| row.map(i32::from)), self.bit_depth);
        (rate_distortion(&c, quantizer) + bits * BIT, mode)
    }

    /// [`code_block`](Self::code_block) for a size only known as a number.
    fn code_sized(
        &self,
        at: (usize, usize, usize, u8, bool),
        first: usize,
        log2: u8,
        block: &mut Block<'_>,
    ) -> bool {
        match log2 {
            2 => self.code_block::<4, 2>(at, first, block),
            3 => self.code_block::<8, 4>(at, first, block),
            4 => self.code_block::<16, 8>(at, first, block),
            _ => self.code_block::<32, 16>(at, first, block),
        }
    }

    /// Decodes the luma of a unit, or takes the levels that the search has chosen.
    fn decode_luma(&self, unit: &Unit, unit_coded: &mut Coded, block: &mut Block<'_>) {
        let (blocks, log2) = unit.transforms();
        let first = unit_coded.first;
        let of_luma = 1 << (2 * (log2 - 2));
        for (k, coded) in unit_coded.coded.iter_mut().enumerate().take(blocks) {
            let (x, y) = (unit.x + ((k & 1) << log2), unit.y + ((k >> 1) << log2));
            let Some(chosen) = &block.chosen else {
                let at = (0, x, y, unit.blocks[k].mode, unit.skips[k]);
                coded[0] = self.code_sized(at, first + k * of_luma, log2, block);
                continue;
            };
            let n = 1 << (log2 - 2);
            let from = y % CTB / 4 * 8 + x % CTB / 4;
            let mut any = 0;
            let lines = block.levels[0][first + k * of_luma..].chunks_mut(n).take(n);
            for (line, chosen) in lines.zip(chosen[from..].chunks(8)) {
                line.copy_from_slice(&chosen[..n]);
                any |= line.as_flattened().iter().fold(0, |a, l| a | l);
            }
            coded[0] = any != 0;
        }
    }

    /// Chooses the chroma modes of a unit and decodes its chroma.
    fn decode_colour(&self, unit: &Unit, unit_coded: &mut Coded, block: &mut Block<'_>) {
        if self.src.len() < 3 {
            return;
        }
        let (_, log2) = unit.transforms();
        let (chroma_blocks, log2_chroma) = self.chroma_transforms(unit);
        let of_chroma = 1 << (2 * (log2_chroma - 2));
        let Coded {
            first,
            chroma_modes,
            coded,
        } = unit_coded;
        // Block by block: the choice of a chroma mode reads the decoded neighbours of both planes.
        for k in 0..chroma_blocks {
            let (x, y) = (unit.x + ((k & 1) << log2), unit.y + ((k >> 1) << log2));
            if unit.split && k > 0 {
                chroma_modes[k] = chroma_modes[0];
            } else if let Some(costs) = block.costs {
                let mode = unit.blocks[k].mode;
                let whole = if unit.four {
                    log2_chroma
                } else {
                    unit.log2 - self.half as u8
                };
                chroma_modes[k] = match whole {
                    2 => self.chroma_mode::<4, 2>(costs, (x, y), mode, block),
                    3 => self.chroma_mode::<8, 4>(costs, (x, y), mode, block),
                    4 => self.chroma_mode::<16, 8>(costs, (x, y), mode, block),
                    _ => self.chroma_mode::<32, 16>(costs, (x, y), mode, block),
                };
            }
            for c in 1..3 {
                let (mode, _, skips) = chroma_modes[k];
                let at = (c, x, y, mode, skips[c - 1]);
                let from = (*first >> (2 * self.half)) + k * of_chroma;
                coded[k][c] = self.code_sized(at, from, log2_chroma, block);
            }
        }
    }

    /// The number of transform blocks of each chroma plane, and the logarithm of their size. In
    /// 4:2:0 the chroma of four 4×4 blocks is one block.
    fn chroma_transforms(&self, unit: &Unit) -> (usize, u8) {
        let (blocks, log2) = unit.transforms();
        match (self.half, log2) {
            (1, 2) => (1, 2),
            (1, _) => (blocks, log2 - 1),
            _ => (blocks, log2),
        }
    }

    /// Codes a unit.
    fn code_unit(&self, coder: &mut Coder, unit: &Unit, decoded: &Coded, block: &mut Block<'_>) {
        let colour = self.src.len() == 3;
        let (blocks, log2) = unit.transforms();
        let (chroma_blocks, log2_chroma) = self.chroma_transforms(unit);
        let &Coded {
            first,
            chroma_modes,
            coded,
        } = decoded;
        if unit.log2 == 3 {
            coder.bin(ctx::PART_MODE, !unit.four);
        }
        code_modes(coder, unit, block.modes);
        if colour {
            for &(_, index, _) in &chroma_modes[..if unit.four { chroma_blocks } else { 1 }] {
                coder.bin(ctx::INTRA_CHROMA_PRED_MODE, index < 4);
                if index < 4 {
                    coder.bypass(index, 2);
                }
            }
        }
        if self.thorough && !unit.four {
            coder.bin(
                ctx::SPLIT_TRANSFORM_FLAG + 5 - usize::from(unit.log2),
                unit.split,
            );
        }
        let any = [1, 2].map(|c| coded.iter().any(|k| k[c]));
        if colour {
            any.iter().for_each(|&any| coder.bin(ctx::CBF_CHROMA, any));
        }
        for k in 0..blocks {
            let mut chroma = any;
            if k > 0 || chroma_blocks > 1 {
                chroma = [coded[k][1], coded[k][2]];
            }
            if chroma_blocks > 1 {
                for c in 0..2 {
                    if any[c] {
                        coder.bin(ctx::CBF_CHROMA + 1, chroma[c]);
                    }
                }
            }
            coder.bin(ctx::CBF_LUMA + usize::from(blocks == 1), coded[k][0]);
            if coded[k][0] || chroma.contains(&true) {
                if let Some(delta) = block.delta.take() {
                    code_qp_delta(coder, delta);
                }
            }
            if coded[k][0] {
                let scan = scan_of(unit.blocks[k].mode, log2);
                if self.rates.is_some() && log2 == 2 {
                    coder.bin(ctx::TRANSFORM_SKIP_FLAG_LUMA, unit.skips[k]);
                }
                code_levels(
                    coder,
                    &block.levels[0][first + (k << (2 * (log2 - 2)))..],
                    log2,
                    true,
                    scan,
                );
            }
            // One block of chroma comes after the last one of luma.
            let k = if chroma_blocks == blocks {
                k
            } else if k == 3 {
                0
            } else {
                continue;
            };
            for c in 1..3 {
                if coded[k][c] {
                    let scan = self.chroma_scan(chroma_modes[k].0, log2_chroma);
                    if self.rates.is_some() && log2_chroma == 2 {
                        coder.bin(ctx::TRANSFORM_SKIP_FLAG_CHROMA, chroma_modes[k].2[c - 1]);
                    }
                    let at = (first >> (2 * self.half)) + (k << (2 * (log2_chroma - 2)));
                    let levels = &block.levels[c][at..];
                    code_levels(coder, levels, log2_chroma, false, scan);
                }
            }
        }
    }

    /// Chooses the SAO of a tree block from its decoded samples. They are not deblocked yet, and
    /// those on the right and below are not known.
    fn choose_sao(
        &self,
        (x, y): (usize, usize),
        decoded: &[Vec<u16>; 3],
        qp: i32,
        left: Option<SaoParams>,
        up: Option<SaoParams>,
        units: &[Unit],
    ) -> (CtbSao, SaoParams) {
        let edges = self.thorough.then(|| Edges::of(units, x > 0));
        let qps = self.plane_qps(qp);
        // With the sample on the left and that above, where there are some.
        let (before, over) = (4 * usize::from(x > 0), usize::from(y > 0));
        let mut rec = [0u16; (CTB + 4) * (CTB + 1)];
        let mut wanted = [0u16; (CTB + 4) * (CTB + 1)];
        let mut all = Vec::with_capacity(3);
        for (c, src) in self.src.iter().enumerate() {
            let half = if c > 0 { self.half } else { 0 };
            let (n, stride) = (CTB >> half, self.width >> half);
            let (w, h) = (n + before, n + over);
            let from = (1 - over) * stride + (x >> half) - before;
            for (line, d) in rec
                .chunks_mut(w)
                .zip(decoded[c][from..].chunks(stride))
                .take(h)
            {
                line.copy_from_slice(&d[..w]);
            }
            let from = src.at((x >> half) - before, (y >> half) - over);
            for (line, s) in wanted
                .chunks_mut(w)
                .zip(src.samples[from..].chunks(stride))
                .take(h)
            {
                line.copy_from_slice(&s[..w]);
            }
            if let Some(edges) = &edges {
                edges.filter(
                    (&mut rec, w, over * w + before),
                    (c == 0, half),
                    qps[c],
                    self.bit_depth,
                );
            }
            // Without errors, offsets only cost bits, but those of a neighbour may be taken over.
            let taken = |p: &Option<SaoParams>| p.is_some_and(|p| p.type_idx[c] != 0);
            if rec[..w * h] == wanted[..w * h] && !taken(&left) && !taken(&up) {
                all.push(sao::Stats::EMPTY);
                continue;
            }
            let area = (before, over, n, n);
            all.push(sao::stats(
                &rec,
                w,
                &wanted,
                w,
                (w, h),
                area,
                self.bit_depth,
            ));
        }
        let step = 2f64.powf(f64::from(qp - 4) / 6.0) * f64::from(1 << (self.bit_depth - 8));
        // The bits of an `f32` keep the sums of costs exact: ties are the same on every system.
        let lambda = f64::from((f64::from(SAO_BIT) / 4096.0 * step * step) as f32);
        sao::choose(&all, left, up, lambda, self.bit_depth)
    }

    /// The scan of the levels of a chroma block: 8×8 blocks of 4:2:0 are always diagonal
    /// (§7.4.9.11).
    fn chroma_scan(&self, mode: u8, log2: u8) -> ScanType {
        scan_of(mode, log2 + self.half as u8)
    }

    /// The coefficients of a residual. 4×4 luma blocks use the DST, of which only that size exists.
    #[inline(always)]
    fn transform<const N: usize, const H: usize>(
        &self,
        luma: bool,
        r: &[[i32; N]; N],
    ) -> [[i32; N]; N] {
        if !luma || N > 4 {
            return forward::<N, H>(r, self.bit_depth);
        }
        let mut four = [[0; 4]; 4];
        four.as_flattened_mut().copy_from_slice(r.as_flattened());
        let four = forward_dst(&four, self.bit_depth);
        let mut out = [[0; N]; N];
        out.as_flattened_mut().copy_from_slice(four.as_flattened());
        out
    }

    /// The residual that a decoder gets from levels.
    #[inline(always)]
    fn restore<const N: usize, const H: usize>(
        &self,
        luma: bool,
        skip: bool,
        levels: &[[i16; N]; N],
        quantizer: &Quantizer,
    ) -> [[i32; N]; N] {
        if skip {
            let shift = 20 - self.bit_depth;
            return levels.map(|row| {
                row.map(|l| ((quantizer.restore(l) << 7) + (1 << (shift - 1))) >> shift)
            });
        }
        // The extent of the levels.
        let (mut width, mut height) = (0, 0);
        let mut columns = [0i16; N];
        for (j, row) in levels.iter().enumerate() {
            let mut any = 0;
            for (c, l) in columns.iter_mut().zip(row) {
                *c |= l;
                any |= l;
            }
            if any != 0 {
                height = j + 1;
            }
        }
        for (i, &c) in columns.iter().enumerate() {
            if c != 0 {
                width = i + 1;
            }
        }
        let c = levels.map(|row| row.map(|l| quantizer.restore(l)));
        if !luma || N > 4 {
            return inverse::<N, H>(&c, (width, height), self.bit_depth);
        }
        let mut four = [[0; 4]; 4];
        four.as_flattened_mut().copy_from_slice(c.as_flattened());
        let four = inverse_dst(&four, self.bit_depth);
        let mut out = [[0; N]; N];
        out.as_flattened_mut().copy_from_slice(four.as_flattened());
        out
    }

    /// The decoded samples around a block of plane `c`, and the same smoothed.
    #[inline(always)]
    fn references<const N: usize>(
        &self,
        (c, x, y): (usize, usize, usize),
        block: &Block<'_>,
    ) -> [Refs; 2] {
        let half = if c > 0 { self.half } else { 0 };
        let stride = self.width >> half;
        let at = (((y - block.y0) >> half) + 1) * stride + (x >> half);
        let mut refs = [Refs::EMPTY; 2];
        let [sharp, smoothed] = &mut refs;
        let around = Around::new(x, y, N << half, self.width);
        sharp.read(&block.decoded[c], stride, at, N, around, self.bit_depth);
        if (c == 0 || self.half == 0)
            && (N < 32 || c > 0 || !sharp.strong(self.bit_depth, smoothed))
        {
            sharp.smooth(N, smoothed);
        }
        refs
    }

    /// The prediction of a block of plane `c` by `mode`, and what it leaves.
    #[inline(always)]
    fn difference<const N: usize>(
        &self,
        (c, x, y, mode): (usize, usize, usize, u8),
        refs: &[Refs; 2],
    ) -> ([[u16; N]; N], [[i32; N]; N]) {
        let half = if c > 0 { self.half } else { 0 };
        let stride = self.width >> half;
        let smoothed = (c == 0 || self.half == 0) && smooths(mode, N);
        let pred = self.predicted::<N>(c, &refs[usize::from(smoothed)], mode);
        let from = self.src[c].at(x >> half, y >> half);
        let mut r = [[0i32; N]; N];
        for (j, (r, p)) in r.iter_mut().zip(&pred).enumerate() {
            let row = &self.src[c].samples[from + j * stride..][..N];
            for ((r, &s), &p) in r.iter_mut().zip(row).zip(p) {
                *r = i32::from(s) - i32::from(p);
            }
        }
        (pred, r)
    }

    /// Predicts, transforms, quantizes and decodes the block of plane `c` of the unit at `(x, y)`,
    /// whose levels go from the 4×4 block `first` of the buffer on; returns whether it has levels.
    #[inline(never)]
    fn code_block<const N: usize, const H: usize>(
        &self,
        (c, x, y, mode, skip): (usize, usize, usize, u8, bool),
        first: usize,
        block: &mut Block<'_>,
    ) -> bool {
        let half = if c > 0 { self.half } else { 0 };
        let stride = self.width >> half;
        let at = (((y - block.y0) >> half) + 1) * stride + (x >> half);
        let max = (1 << self.bit_depth) - 1;
        let refs = self.references::<N>((c, x, y), block);
        let (pred, mut r) = self.difference::<N>((c, x, y, mode), &refs);
        let decoded = &mut block.decoded[c];
        let log2 = N.ilog2() as u8;
        let quantizer = block.quantizers[c][usize::from(log2) - 2];
        // No weight of the transform is above 90, so this bounds the coefficients. Below a level,
        // as in flat areas, the prediction stands.
        let sum: u32 = r.as_flattened().iter().map(|v| v.unsigned_abs()).sum();
        let scale = 2 * N.ilog2() + u32::from(self.bit_depth) - 3;
        let bound = ((u64::from(sum) * 90 * 90) >> scale) + 2;
        if block.paid.is_none()
            && !skip
            && bound < 1 << 15
            && quantizer.exact(bound as i32) + ROUND < 1 << FRACTION
        {
            for (j, p) in pred.iter().enumerate() {
                decoded[at + j * stride..][..N].copy_from_slice(p);
            }
            return false;
        }
        let coefficients = if skip {
            r.map(|row| row.map(|v| v << (15 - self.bit_depth - log2)))
        } else {
            self.transform::<N, H>(c == 0, &r)
        };
        let mut levels = [[0i16; N]; N];
        let mut exact = [[0u16; N]; N];
        let scan = if c == 0 {
            scan_of(mode, log2)
        } else {
            self.chroma_scan(mode, log2)
        };
        let out = &mut block.levels[c][first..][..N * N / 16];
        let fine = &mut block.exact[..N * N / 16];
        if let Some(costs) = block.costs {
            let cost = costs.choose(
                &coefficients,
                &quantizer,
                (c, scan, skip),
                out,
                fine,
                u32::MAX,
            );
            if let Some(paid) = &mut block.paid {
                *paid = paid.saturating_add(cost.unwrap_or(u32::MAX));
            }
            levels = from_blocks(out);
        } else {
            for ((l, e), &c) in levels
                .as_flattened_mut()
                .iter_mut()
                .zip(exact.as_flattened_mut())
                .zip(coefficients.as_flattened())
            {
                let x = quantizer.exact(c);
                *e = x.min(65535) as u16;
                let level = ((x + ROUND) >> FRACTION).min(32767) as i32;
                *l = if c < 0 { -level } else { level } as i16;
            }
            to_blocks(&levels, out);
            to_blocks(&exact, fine);
        }
        let mut any = levels.as_flattened().iter().fold(0, |a, l| a | l) != 0;
        if any {
            hide_signs(&coefficients, scan, out, fine);
            levels = from_blocks(out);
            any = levels.as_flattened().iter().fold(0, |a, l| a | l) != 0;
            r = self.restore::<N, H>(c == 0, skip, &levels, &quantizer);
        } else {
            r = [[0; N]; N];
        }
        for (j, (r, p)) in r.iter().zip(&pred).enumerate() {
            let row = &mut decoded[at + j * stride..][..N];
            for ((d, &r), &p) in row.iter_mut().zip(r).zip(p) {
                *d = (i32::from(p) + r).clamp(0, max) as u16;
            }
        }
        any
    }
}

/// A chroma mode, its `intra_chroma_pred_mode`, 4 for the mode of luma, and whether Cb and Cr skip
/// the transform.
type ChromaMode = (u8, u32, [bool; 2]);

/// What there is to code of a decoded unit.
struct Coded {
    /// Its first 4×4 block among those of luma of the tree block.
    first: usize,
    /// The chroma modes, and their `intra_chroma_pred_mode`: 4 is the mode of luma.
    chroma_modes: [ChromaMode; 4],
    /// Per block and plane, whether it has levels.
    coded: [[bool; 3]; 4],
}

impl Coded {
    fn new(unit: &Unit, first: usize) -> Self {
        Self {
            first,
            chroma_modes: unit.blocks.map(|b| (b.mode, 4, [false; 2])),
            coded: [[false; 3]; 4],
        }
    }
}

/// What the units of a tree block share.
struct Block<'a> {
    quantizers: [[Quantizer; 4]; 3],
    /// The change of QP, until it is coded.
    delta: Option<i32>,
    modes: &'a Modes,
    decoded: &'a mut [Vec<u16>; 3],
    levels: &'a mut [Levels; 3],
    /// The magnitudes of a block of coefficients in 1/64 of a level.
    exact: &'a mut [[u16; 16]; 64],
    costs: Option<&'a Costs>,
    /// The levels of luma, where the search has decoded it.
    chosen: Option<Levels>,
    /// The errors and bits of the blocks coded so far, where they are asked for.
    paid: Option<u32>,
    /// First line of the row.
    y0: usize,
}

/// The angular mode along the main direction of a block, from the gradients of its samples.
fn direction<const N: usize>(s: &[[i16; N]; N]) -> u8 {
    let (mut xx, mut yy, mut xy) = (0i32, 0i32, 0i32);
    for (a, b) in s.iter().zip(&s[1..]) {
        for i in 0..N - 1 {
            let gx = i32::from(a[i + 1]) - i32::from(a[i]) + i32::from(b[i + 1]) - i32::from(b[i]);
            let gy = i32::from(b[i]) - i32::from(a[i]) + i32::from(b[i + 1]) - i32::from(a[i + 1]);
            let (gx, gy) = (gx >> 1, gy >> 1);
            xx += gx * gx;
            yy += gy * gy;
            xy += gx * gy;
        }
    }
    // The gradient is across the edges: turn it by a quarter to get (dx, dy) along them.
    // Half the angle whose cosine and sine are as `c` and `s`, by a square root: unlike `atan2`, it
    // is the same on every system.
    let (c, s) = ((xx - yy) as f32, 2.0 * xy as f32);
    let length = (c * c + s * s).sqrt();
    let (dy, dx) = if c < 0.0 {
        (s, c - length)
    } else {
        (length + c, -s)
    };
    // Vertical modes predict from (angle / 32) samples to the right per line, going up.
    let nearest = |tangent: f32| {
        let t = (tangent.abs() * 32.0) as i32;
        let steps = [2, 5, 9, 13, 17, 21, 26, 32];
        let k = (0..8)
            .filter(|&k| 2 * t > steps[k] + if k > 0 { steps[k - 1] } else { 0 })
            .count();
        k as i32 * if tangent < 0.0 { -1 } else { 1 }
    };
    if dy.abs() >= dx.abs() {
        (26 - nearest(dx / dy)) as u8
    } else {
        (10 + nearest(dy / dx)) as u8
    }
}

/// The inverse of [`to_blocks`].
#[inline(always)]
fn from_blocks<const N: usize>(blocks: &[[i16; 16]]) -> [[i16; N]; N] {
    let mut out = [[0; N]; N];
    for (rows, line) in out.chunks_exact_mut(4).zip(blocks.chunks_exact(N / 4)) {
        for (i, block) in line.iter().enumerate() {
            for (row, b) in rows.iter_mut().zip(block.chunks_exact(4)) {
                row[i * 4..i * 4 + 4].copy_from_slice(b);
            }
        }
    }
    out
}

/// Hides a sign in each 4×4 block of levels that allows it.
#[inline(always)]
fn hide_signs<const N: usize>(
    coefficients: &[[i32; N]; N],
    scan: ScanType,
    levels: &mut [[i16; 16]],
    exact: &[[u16; 16]],
) {
    for (k, (block, fine)) in levels.iter_mut().zip(exact).enumerate() {
        let (j, i) = (k / (N / 4) * 4, k % (N / 4) * 4);
        let negative = |p: usize| coefficients[j + p / 4][i + p % 4] < 0;
        if let Some((p, level)) = hide_sign(block, fine, scan, negative) {
            block[p] = level;
        }
    }
}

/// Sign data hiding (§7.4.9.11): the change of one level that gives a 4×4 block the parity that
/// the sign of its first level asks for, if it needs one.
#[inline(always)]
fn hide_sign(
    block: &[i16; 16],
    exact: &[u16; 16],
    scan: ScanType,
    negative: impl Fn(usize) -> bool,
) -> Option<(usize, i16)> {
    let coded = coder::mask(block, scan);
    if coded == 0 {
        return None;
    }
    let (first, last) = (coded.trailing_zeros(), 31 - coded.leading_zeros());
    if last - first <= 3 {
        return None;
    }
    let raster = heifer_hevc_dec::scan::sub_raster(scan);
    let place = |n: u32| usize::from(raster[n as usize & 15] & 15);
    let odd = block.iter().fold(0, |a, &l| a ^ l) & 1 != 0;
    if odd == (block[place(first)] < 0) {
        return None;
    }
    let mut best = (i32::MAX, 0, 0);
    for n in first..=last {
        let p = place(n);
        let level = i32::from(block[p].unsigned_abs());
        let rest = i32::from(exact[p]) - (level << FRACTION);
        let (step, mut cost) = if rest > 0 {
            (1, -2 * rest)
        } else {
            (-1, 2 * rest)
        };
        if level == 0 {
            // A new level costs bits.
            cost += HIDE;
        } else if level == 1 && step < 0 {
            if n == first || n == last {
                continue;
            }
            cost -= HIDE;
        }
        if cost < best.0 {
            best = (cost, p, level + step);
        }
    }
    let (_, p, level) = best;
    Some((p, if negative(p) { -level } else { level } as i16))
}

/// Estimated cost of coding coefficients: their squared error once quantized, and their bits.
#[inline(always)]
fn rate_distortion<const N: usize>(c: &[[i32; N]; N], quantizer: &Quantizer) -> u32 {
    let (mut error, mut bits) = (0u32, 0u32);
    for &c in c.as_flattened() {
        let x = quantizer.exact(c).min(1 << 14);
        let level = (x + ROUND) >> FRACTION;
        let e = x as i32 - (level << FRACTION) as i32;
        error += (e * e) as u32;
        // In half bits.
        let coded = u32::from(level != 0);
        bits += coded * LEVEL_BITS / 2 + 4 * (32 - level.leading_zeros());
    }
    error + bits * BIT / 2
}

/// `cu_qp_delta_abs` and its sign.
fn code_qp_delta(coder: &mut Coder, delta: i32) {
    let v = delta.unsigned_abs();
    for i in 0..v.min(5) {
        coder.bin(ctx::CU_QP_DELTA_ABS + usize::from(i > 0), true);
    }
    if v < 5 {
        coder.bin(ctx::CU_QP_DELTA_ABS + usize::from(v > 0), false);
    } else {
        // Exponential Golomb of order 0.
        let rest = v - 5 + 1;
        let n = rest.ilog2();
        coder.bypass((1 << (n + 1)) - 2, n + 1);
        coder.bypass(rest - (1 << n), n);
    }
    if v > 0 {
        coder.bypass(u32::from(delta < 0), 1);
    }
}

/// The residual coding of the coder, compiled for the tools of these pictures.
#[inline(never)]
fn code_levels(coder: &mut Coder, levels: &[[i16; 16]], log2: u8, luma: bool, scan: ScanType) {
    coder.residual(levels, log2 - 2, luma, scan, ResidualTools::default(), true);
}
