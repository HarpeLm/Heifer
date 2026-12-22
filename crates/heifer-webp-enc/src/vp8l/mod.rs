//! Lossless bitstream, VP8L (RFC 9649 §3).

mod alpha;
mod bits;
mod cluster;
mod entropy;
mod image;
mod lz77;
mod prefix;
pub(crate) mod threads;
mod transform;

#[cfg(test)]
mod tests;

use crate::{Error, SpeedPreset};
pub use alpha::encode_alpha;
pub(crate) use alpha::{check_alpha, encode_mask, encode_plane, estimate_plane};
use bits::BitWriter;
use cluster::{Effort, Groups};
use image::{Coding, Parsed};
use lz77::{Search, Token};
use std::borrow::Cow;
use std::sync::Mutex;
use transform::{Cross, Loss, SKIP, TileMap};

/// Largest width and height of an image.
pub(crate) const MAX_SIZE: u32 = (1 << 14) - 1;

/// Encodes an RGBA image as the payload of a `VP8L` chunk. All four channels are kept exactly, even
/// colours under a zero alpha.
///
/// `threads` is the number of threads (`0` = one per core; always one on WASM). The output does not
/// depend on it.
pub fn encode(
    width: u32,
    height: u32,
    rgba: &[u8],
    speed: SpeedPreset,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    encode_pixels(width, height, rgba, speed, true, 100, threads)
}

/// [`encode`], where `exact` is whether to keep the colours of fully transparent pixels, and
/// `near` is as [`Config::near_lossless`](crate::Config::near_lossless).
pub(crate) fn encode_pixels(
    width: u32,
    height: u32,
    rgba: &[u8],
    speed: SpeedPreset,
    exact: bool,
    near: u8,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    let pixels = checked_size(width, height)?;
    if rgba.len() != pixels * 4 {
        return Err(Error::InvalidInput("wrong number of RGBA bytes"));
    }
    let px: Vec<u32> = rgba
        .chunks_exact(4)
        .map(|p| u32::from_be_bytes([p[3], p[0], p[1], p[2]]))
        .collect();
    let mut w = BitWriter::default();
    w.put(0x2f, 8);
    w.put(width - 1, 14);
    w.put(height - 1, 14);
    let translucent = px.iter().any(|p| p >> 24 != 0xff);
    w.put(u32::from(translucent), 1);
    w.put(0, 3);
    let threads = threads::effective(threads);
    let width = width as usize;
    let stream = if near < 100 {
        encode_nearly(px, width, speed, near, threads)
    } else {
        encode_stream(px.into(), width, speed, exact, threads)
    };
    w.append(&stream);
    Ok(w.finish())
}

fn write_palette(w: &mut BitWriter, colours: &[u32]) {
    w.put(1, 1);
    w.put(3, 2);
    w.put(colours.len() as u32 - 1, 8);
    image::write_small(w, &transform::palette_deltas(colours), colours.len());
}

fn checked_size(width: u32, height: u32) -> Result<usize, Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidInput("empty image"));
    }
    if width > MAX_SIZE || height > MAX_SIZE {
        return Err(Error::Unsupported("sides over 16383 pixels"));
    }
    Ok(width as usize * height as usize)
}

/// The transforms that suit an image. A palette goes without the others: predicting its indices
/// gained nothing on any test image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Family {
    palette: bool,
    subtract_green: bool,
    predictor: bool,
}

/// How to look for the parameters of the transforms, and to code the result.
#[derive(Clone, Copy)]
struct Settings {
    /// Tile sizes of the predictor and of the cross-colour transform.
    predictor_bits: u32,
    cross_bits: Option<u32>,
    /// Modes of the predictor to try.
    modes: &'static [u8],
    /// Rounds of choosing the transforms: with a general model, with that of the residuals, then
    /// with those of the prefix codes that they led to.
    rounds: usize,
    /// Whether to keep the colours of fully transparent pixels.
    exact: bool,
    coding: Coding,
}

/// Tile size of the cross-colour transform.
const CROSS_BITS: u32 = 5;

/// `Coding::far_min` without and with a predictor.
const FAR_MIN: (usize, usize) = (8, 12);

/// The mode that stands for a mode in each tile when the transforms are ranked: the pixel to the
/// left or above.
const SELECT: u8 = 11;

/// The pixel to the left, and that plus the one above minus the one between them.
const LEFT: u8 = 1;
const GRADIENT: u8 = 12;

/// Modes worth having everywhere: they keep what the channels and the rows of a smooth image have in
/// common.
const SINGLE_MODES: [u8; 2] = [LEFT, GRADIENT];

const ALL_MODES: [u8; transform::MODES] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

impl Settings {
    /// A quick look, then a single parse.
    fn fast(family: Family, pixels: usize) -> Self {
        let predicted = family.predictor;
        Self {
            predictor_bits: 4,
            cross_bits: Some(CROSS_BITS),
            modes: &[1, 2, 7, 11, 12],
            rounds: 1,
            exact: true,
            coding: Coding {
                cache_bits: (0, 10),
                cache_sampling: sampling(pixels, 17),
                limit: f32::INFINITY,
                passes: 0,
                fresh: 0,
                far_min: if predicted { FAR_MIN.1 } else { FAR_MIN.0 },
                diagonals: false,
                search: Search {
                    near: 4,
                    depth: 1,
                    long_depth: 1,
                    nice: 64,
                    goes_on: 16,
                },
                groups: Some((
                    (4, 4),
                    Effort {
                        start: 32,
                        rounds: 1,
                    },
                )),
            },
        }
    }

    /// With one good parse, which gains little on photos but much on everything else.
    fn fast_graphic(family: Family, pixels: usize) -> Self {
        let mut settings = Self::fast(family, pixels);
        settings.modes = &ALL_MODES;
        settings.coding.passes = 1;
        settings.coding.search.long_depth = 4;
        settings
    }

    /// One pass with everything in moderation.
    fn medium(family: Family, pixels: usize) -> Self {
        let predicted = family.predictor;
        Self {
            predictor_bits: if pixels < 40_000 { 2 } else { 3 },
            cross_bits: Some(CROSS_BITS),
            modes: &ALL_MODES,
            rounds: 2,
            exact: true,
            coding: Coding {
                cache_bits: (0, 10),
                cache_sampling: sampling(pixels, 18),
                limit: f32::INFINITY,
                passes: 1,
                fresh: 0,
                far_min: if predicted { FAR_MIN.1 } else { FAR_MIN.0 },
                diagonals: false,
                search: Search {
                    near: 12,
                    depth: if predicted { 2 } else { 8 },
                    long_depth: 4,
                    nice: 128,
                    goes_on: 16,
                },
                groups: Some((
                    if predicted { (3, 3) } else { (4, 4) },
                    Effort {
                        start: 64,
                        rounds: 3,
                    },
                )),
            },
        }
    }

    /// For images that take little time: several parses, and the best size of the tiles.
    fn careful(&mut self) {
        self.coding.passes = 3;
        self.coding.fresh = 1;
        self.coding.search.near = 120;
        self.group_tiles((2, 6));
    }

    fn group_tiles(&mut self, sizes: (u32, u32)) {
        if let Some((old, _)) = &mut self.coding.groups {
            *old = sizes;
        }
    }

    /// Predicts with one of [`SINGLE_MODES`] everywhere.
    fn keep_one_mode(&mut self, mode: u8) {
        self.modes = if mode == LEFT { &[LEFT] } else { &[GRADIENT] };
        self.predictor_bits = 9;
        self.cross_bits = None;
        self.rounds = 1;
        self.coding.diagonals = mode == GRADIENT;
    }

    /// The settings of a preset for an image and its transforms.
    fn new(speed: SpeedPreset, look: Look, candidate: &Candidate) -> Self {
        let &Candidate { family, mode, .. } = candidate;
        let Look { pixels, density } = look;
        let mut settings = match speed {
            SpeedPreset::Fast if family.palette || look.is_quick() || density < GRAPHIC => {
                Self::fast_graphic(family, pixels)
            }
            SpeedPreset::Fast => Self::fast(family, pixels),
            SpeedPreset::Medium => Self::medium(family, pixels),
            SpeedPreset::Thorough => Self::thorough(family, pixels),
            SpeedPreset::Slow => Self::slow(family, pixels),
        };
        if speed == SpeedPreset::Fast {
            if look.is_quick() {
                settings.coding.passes = 2;
                settings.group_tiles((3, 4));
            } else if density < SIMPLE {
                settings.coding.passes = 2;
                settings.coding.search.near = 12;
                settings.coding.search.depth = 8;
            } else if density >= SMOOTH && pixels <= DETAILED {
                settings.predictor_bits = 3;
                settings.rounds = 2;
                settings.modes = &ALL_MODES;
            }
        }
        if matches!(speed, SpeedPreset::Thorough | SpeedPreset::Slow) && look.is_quick() {
            settings.coding.search.near = 120;
        }
        if speed == SpeedPreset::Medium {
            if look.is_quick() {
                settings.careful();
            } else if look.density < SIMPLE {
                settings.careful();
                settings.coding.passes = 3;
                settings.coding.search.near = 12;
                settings.group_tiles((3, 6));
            } else if density < SMOOTH {
                settings.group_tiles((4, 4));
                if look.pixels as f32 * density < 2.0 * FEW_BITS {
                    settings.coding.passes = 3;
                }
            }
        }
        if let Some(((first, _), effort)) = &mut settings.coding.groups {
            // Tiles of photos differ less.
            if density >= GRAPHIC || speed == SpeedPreset::Medium && look.is_quick() {
                effort.start = effort.start.min(32);
            }
            if look.is_quick() {
                effort.rounds = effort.rounds.max(2);
            }
            if density >= GRAPHIC && pixels < DETAILED && speed != SpeedPreset::Fast {
                *first = 2;
            }
        }
        if density < SIMPLE {
            // Copies are long, and the longest ones are most of the file.
            settings.coding.search.nice = 1024;
        }
        if density < SMOOTH && family.predictor {
            // The residuals of ramps repeat, but not all from the same place.
            settings.coding.search.long_depth = 32;
        }
        if SINGLE_MODES.contains(&mode) {
            settings.keep_one_mode(mode);
        }
        settings
    }

    /// Several parses, with small tiles.
    fn thorough(family: Family, pixels: usize) -> Self {
        let medium = Self::medium(family, pixels);
        let slow = Self::slow(family, pixels);
        Self {
            rounds: 2,
            coding: Coding {
                passes: 2,
                fresh: 1,
                search: Search {
                    depth: slow.coding.search.depth / 4,
                    ..medium.coding.search
                },
                groups: slow
                    .coding
                    .groups
                    .map(|((_, last), effort)| ((3, last), effort)),
                ..slow.coding
            },
            ..slow
        }
    }

    /// Little is left to gain by looking harder.
    fn slow(family: Family, pixels: usize) -> Self {
        Self {
            predictor_bits: Self::medium(family, pixels).predictor_bits,
            cross_bits: Some(CROSS_BITS),
            modes: &ALL_MODES,
            rounds: 3,
            exact: true,
            coding: Coding {
                cache_bits: (0, 11),
                cache_sampling: sampling(pixels, 20),
                limit: f32::INFINITY,
                passes: 10,
                fresh: 2,
                far_min: if family.predictor {
                    FAR_MIN.1
                } else {
                    FAR_MIN.0
                },
                diagonals: false,
                search: Search {
                    near: if family.predictor { 12 } else { 120 },
                    depth: if family.predictor { 16 } else { 64 },
                    long_depth: 4,
                    nice: 256,
                    goes_on: lz77::MAX_LENGTH,
                },
                groups: Some((
                    (2, 7),
                    Effort {
                        start: 64,
                        rounds: 5,
                    },
                )),
            },
        }
    }
}

/// The transforms and the image.
fn encode_stream(
    mut px: Cow<'_, [u32]>,
    width: usize,
    speed: SpeedPreset,
    exact: bool,
    workers: usize,
) -> BitWriter {
    let colours = transform::palette(&px);
    let colours = colours.as_deref();
    let encode = |px: Cow<'_, [u32]>, family, settings: &Settings, workers| {
        let settings = Settings { exact, ..*settings };
        encode_with(px, width, colours, family, &settings, workers)
    };
    let mut judged = ranked_rows(&px, width, if speed == SpeedPreset::Fast { 16 } else { 17 });
    let mut families = rank_families(&judged, width, px.len(), colours);
    let look = Look {
        pixels: px.len(),
        density: families[0].cost / judged.len() as f32,
    };
    if look.is_tried() && judged.len() < px.len() {
        // Bands of rows hide what repeats from one to the next.
        judged = (&px[..]).into();
        families = rank_families(&judged, width, px.len(), colours);
    }
    let (quick, tried) = (look.is_quick(), look.is_tried());
    let limit = families[0].rank() * look.ratio(speed);
    // Copies of packed indices are hard to find for the quick parse.
    families.retain(|c| c.rank() <= limit || c.family.palette);
    if speed != SpeedPreset::Slow {
        // Subtracting green or not: the estimates tell which is better.
        let mut kinds = Vec::new();
        families.retain(|c| {
            let kind = (c.family.palette, c.family.predictor, c.mode);
            let new = !kinds.contains(&kind);
            kinds.push(kind);
            new
        });
    }
    if !quick && look.density >= SMOOTH {
        // The best without a predictor, with one, and with the same everywhere.
        let kind = |c: &Candidate| (c.family.predictor, SINGLE_MODES.contains(&c.mode));
        let mut kinds = Vec::new();
        families.retain(|c| {
            let new = !kinds.contains(&kind(c));
            kinds.push(kind(c));
            new
        });
    }
    let mut results = Vec::new();
    if families.len() > 1 || tried && speed != SpeedPreset::Fast {
        // Of all the pixels when that is quick: the slower presets then do no worse than Fast.
        let sample = if tried { &px[..] } else { &judged[..] };
        let quick_look = Look {
            pixels: sample.len(),
            ..look
        };
        let trial = |candidate: &Candidate, limit: f32| {
            let mut settings = Settings::new(SpeedPreset::Fast, quick_look, candidate);
            if !tried && look.density >= SIMPLE {
                settings.coding.passes = 0;
                if let Some((_, effort)) = &mut settings.coding.groups {
                    effort.start = 16;
                }
            }
            settings.coding.limit = limit;
            encode(sample.into(), candidate.family, &settings, 1)
        };
        // The first is likely to be the best: the others stop when they are far from it.
        let first = trial(&families[0], f32::INFINITY);
        let limit = first.bits() as f32 * BEATEN;
        let others = threads::map(families.len() - 1, together(workers, sample.len()), |i| {
            trial(&families[i + 1], limit)
        });
        let trials: Vec<_> = std::iter::once(first).chain(others).collect();
        for (candidate, trial) in families.iter_mut().zip(&trials) {
            // The other presets choose better modes.
            let tiled = candidate.mode == SELECT && speed != SpeedPreset::Fast;
            candidate.cost = trial.bits() as f32 * if tiled { TILED } else { 1.0 };
        }
        if tried {
            results.extend(trials.into_iter().min_by_key(BitWriter::bits));
        }
        families.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        let best = families[0];
        if best.mode == SELECT && px.len() <= SMALL / 4 {
            // The modes of small tiles may cost more than they save.
            let preset = match speed {
                SpeedPreset::Fast => speed,
                _ => SpeedPreset::Medium,
            };
            let mut settings = Settings::new(preset, look, &best);
            settings.predictor_bits = CROSS_BITS;
            results.push(encode((&*px).into(), best.family, &settings, workers));
        }
    }
    drop(judged);
    if speed == SpeedPreset::Fast && !results.is_empty() {
        let best = results.into_iter().min_by_key(BitWriter::bits);
        return best.unwrap_or_default();
    }
    // Where little is left to code, looking harder does not always end better: the faster presets
    // come first, and show which transforms are worth it.
    let slow = speed == SpeedPreset::Slow;
    let small = px.len() <= SMALL;
    let thorough = speed == SpeedPreset::Thorough || slow && (small || look.density < GRAPHIC);
    let medium = speed == SpeedPreset::Medium
        || thorough && (small && look.density < GRAPHIC || look.density < SMOOTH);
    let mut finalists = families.clone();
    let mut limit = if tried { FINALISTS } else { 1.0 };
    for (preset, wanted) in [
        (SpeedPreset::Fast, speed == SpeedPreset::Fast),
        (SpeedPreset::Medium, medium),
        (SpeedPreset::Thorough, thorough),
    ] {
        if !wanted {
            continue;
        }
        let best = finalists[0];
        // The best of the other kind, on which bands of rows are often wrong.
        let mut other = (preset == SpeedPreset::Medium && look.density < SMOOTH)
            .then_some(best.cost * OTHER_FINALIST);
        finalists.retain(|c| {
            let is_other = c.family.predictor != best.family.predictor
                && other.take_if(|limit| c.cost <= *limit).is_some();
            c.cost <= best.cost * limit || is_other
        });
        let count = finalists.len();
        for (i, candidate) in finalists.iter_mut().enumerate() {
            let mut settings = Settings::new(preset, look, candidate);
            let smallest = results.iter().map(BitWriter::bits).min();
            settings.coding.limit = smallest.map_or(f32::INFINITY, |bits| bits as f32 * BEATEN);
            if preset == SpeedPreset::Thorough && quick && i == 0 {
                // Whether a cache pays is not clear before the last parse.
                let mut settings = settings;
                settings.coding.cache_bits = (0, 0);
                results.push(encode((&*px).into(), candidate.family, &settings, workers));
                if candidate.mode == SELECT {
                    // Nor whether small tiles do.
                    settings.predictor_bits = 4;
                    results.push(encode((&*px).into(), candidate.family, &settings, workers));
                }
            }
            let source = if preset == speed && i + 1 == count {
                std::mem::take(&mut px)
            } else {
                (&*px).into()
            };
            let new = encode(source, candidate.family, &settings, workers);
            candidate.cost = new.bits() as f32;
            results.push(new);
        }
        finalists.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        limit = NEXT_FINALISTS;
    }
    if slow {
        results.extend(encode_slowly(&px, look, &families, encode, workers));
    }
    let best = results.into_iter().min_by_key(BitWriter::bits);
    best.unwrap_or_default()
}

/// How much larger than the best the quick encoding may be of transforms that a preset tries with all
/// its settings.
const FINALISTS: f32 = 1.05;

/// How much larger than the smallest file yet the first optimal parse of another may be for it to go
/// on.
const BEATEN: f32 = 1.05;

/// [`FINALISTS`] when the encoding is that of the preset before.
const NEXT_FINALISTS: f32 = 1.025;

/// The same for the best without a predictor when the best has one, and the reverse.
const OTHER_FINALIST: f32 = 1.1;

/// What there is to know of an image to choose how to encode it.
#[derive(Clone, Copy)]
struct Look {
    pixels: usize,
    /// Bits per pixel, as estimated.
    density: f32,
}

impl Look {
    /// Whether encoding takes little time, so that several ways can be tried.
    fn is_quick(self) -> bool {
        self.pixels as f32 * self.density < FEW_BITS && self.pixels <= SMALL
    }

    /// Whether the quick encodings are of all the pixels: in files this small, what the estimates
    /// leave out weighs more than what they count.
    fn is_tried(self) -> bool {
        self.is_quick() || self.pixels as f32 * self.density < TRIED_BITS && self.pixels <= TRIED
    }

    /// How much larger than the best an estimate may be for its transforms to be tried.
    fn ratio(self, speed: SpeedPreset) -> f32 {
        if speed == SpeedPreset::Slow || self.is_quick() {
            RATIO
        } else if self.density < SMOOTH {
            CLOSE
        } else {
            CLOSER
        }
    }
}

/// The transforms and the image, or one near it when that is worth the difference.
fn encode_nearly(
    mut px: Vec<u32>,
    width: usize,
    speed: SpeedPreset,
    near: u8,
    workers: usize,
) -> BitWriter {
    transform::clear_hidden(&mut px);
    // On libwebp's scale, 20 levels less double the step between the values of residuals.
    let step = ((100.0 - f32::from(near)) / 20.0).exp2();
    // Bits that a uniform quantizer of that step saves for each unit of squared error.
    let weight = |step: f32| 6.0 / (std::f32::consts::LN_2 * step * step);
    let loss = |step: f32| Loss {
        step: step.round() as i32,
        weight: (weight(step) * 256.0) as u32,
    };
    let weight = weight(step);
    let judged = ranked_rows(&px, width, 17);
    let mut families = rank_families(&judged, width, px.len(), None);
    let look = Look {
        pixels: px.len(),
        density: families[0].cost / judged.len() as f32,
    };
    drop(judged);
    families.retain(|c| c.mode == SELECT);
    let limit = families[0].cost * SIMILAR;
    families.retain(|c| c.cost <= limit);
    let kept = encode_stream((&px[..]).into(), width, speed, false, workers);
    let mut best = (kept.bits() as f32, kept);
    // Differences were asked for: they count half.
    let cost = |w: &BitWriter, error: u64| w.bits() as f32 + error as f32 * weight / 2.0;
    if let Some(merged) = transform::merge_colours(&px, width, loss(step)) {
        let error = transform::error(&merged, &px, false);
        let new = encode_stream(merged.into(), width, speed, false, workers);
        let cost = cost(&new, error);
        if cost < best.0 {
            best = (cost, new);
        }
    }
    // Errors as large as the pixels differ make worse predictions, that take more bits: then a
    // smaller step is better in all respects.
    let mut tried = step;
    loop {
        let before = best.0;
        for candidate in &families {
            let green_subtracted = candidate.family.subtract_green;
            let mut settings = Settings::new(speed, look, candidate);
            settings.exact = false;
            // A third round would keep fewer of the residuals at multiples of the step.
            settings.rounds = 2;
            let mut coded = px.clone();
            if green_subtracted {
                transform::subtract_green(&mut coded);
            }
            let near = Some((&px[..], green_subtracted, loss(tried)));
            let chosen = choose_transforms(coded.into(), width, &settings, near, workers);
            let mut w = BitWriter::default();
            if green_subtracted {
                w.put(0b101, 3);
            }
            write_transformed(&mut w, width, &chosen);
            let cost = cost(&w, chosen.error);
            if cost < best.0 {
                best = (cost, w);
            }
        }
        if tried < LARGE_STEP || tried < step && best.0 >= before {
            break;
        }
        tried /= 2.0;
    }
    best.1
}

/// Steps from which half of them is tried too.
const LARGE_STEP: f32 = 7.0;

/// How much larger than the best an estimate may be for its transforms to be tried on pixels near
/// those of the image.
const SIMILAR: f32 = 1.05;

/// Tries the promising transforms quickly, then works on the best, with and without a predictor when
/// these are close.
fn encode_slowly(
    px: &[u32],
    look: Look,
    families: &[Candidate],
    encode: impl Fn(Cow<'_, [u32]>, Family, &Settings, usize) -> BitWriter + Sync,
    workers: usize,
) -> Vec<BitWriter> {
    let mut trials = Vec::new();
    for candidate in families {
        let settings = Settings::new(SpeedPreset::Medium, look, candidate);
        if SINGLE_MODES.contains(&candidate.mode) {
            for subtract_green in [false, true] {
                let family = Family {
                    subtract_green,
                    ..candidate.family
                };
                trials.push((
                    Candidate {
                        family,
                        ..*candidate
                    },
                    settings,
                ));
            }
        } else if candidate.family.predictor {
            for predictor_bits in 2..=5 {
                trials.push((
                    *candidate,
                    Settings {
                        predictor_bits,
                        ..settings
                    },
                ));
            }
        } else {
            trials.push((*candidate, settings));
        }
    }
    let together = together(workers, px.len());
    let best_of = |predictor: bool| {
        let kind = |t: &&(Candidate, Settings)| t.0.family.predictor == predictor;
        let kind: Vec<_> = trials.iter().filter(kind).collect();
        let (i, quick) = smallest(kind.len(), together, |i| {
            let (candidate, settings) = kind[i];
            encode(
                px.into(),
                candidate.family,
                settings,
                workers.div_ceil(together),
            )
        })?;
        Some((kind[i], quick))
    };
    let mut quick: Vec<_> = [false, true].into_iter().filter_map(best_of).collect();
    quick.sort_by_key(|q| q.1.bits());
    if let [best, other] = &quick[..]
        && other.1.bits() > best.1.bits() / 50 * 51
    {
        quick.pop();
    }
    let slow = smallest(quick.len(), 1, |i| {
        let (candidate, tried) = quick[i].0;
        let mut settings = Settings::new(SpeedPreset::Slow, look, candidate);
        settings.predictor_bits = tried.predictor_bits;
        encode(px.into(), candidate.family, &settings, workers)
    });
    let quick = quick.into_iter().map(|q| q.1);
    quick.chain(slow.map(|s| s.1)).collect()
}

/// The smallest of `count` results, the first of equals, and its number. Keeps no other.
fn smallest(
    count: usize,
    workers: usize,
    encode: impl Fn(usize) -> BitWriter + Sync,
) -> Option<(usize, BitWriter)> {
    let best = Mutex::new(None::<(usize, BitWriter)>);
    threads::map(count, workers, |i| {
        let new = encode(i);
        let mut best = best.lock().unwrap_or_else(|e| e.into_inner());
        if best
            .as_ref()
            .is_none_or(|(j, old)| (new.bits(), i) < (old.bits(), *j))
        {
            *best = Some((i, new));
        }
    });
    best.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// Trials to run at the same time: each takes several times the memory of the image.
fn together(workers: usize, pixels: usize) -> usize {
    workers.min((1 << 24) / pixels).max(1)
}

/// How much larger than the best an estimate may be for its transforms to be tried on an image that
/// is quick to encode.
const RATIO: f32 = 1.5;

/// Bits per pixel, as estimated, below which an image is not a photo, below which it is made of flat
/// areas and ramps, and below which it repeats itself so much that the estimates are poor but
/// encoding is quick.
const GRAPHIC: f32 = 4.5;
const SMOOTH: f32 = 1.5;
const SIMPLE: f32 = 0.15;

/// Pixels of a photo, below which groups take the smallest tiles.
const DETAILED: usize = 1 << 18;

/// Pixels and estimated bits of an image that is quick to encode several times.
const SMALL: usize = 1 << 16;
const FEW_BITS: f32 = 131_072.0;

/// Pixels and estimated bits of an image whose transforms are all tried on all the pixels.
const TRIED: usize = 1 << 21;
const TRIED_BITS: f32 = 150_000.0;

/// One in how many pixels to look at, for about `1 << bits` of them.
fn sampling(pixels: usize, bits: usize) -> usize {
    (pixels >> bits).max(1)
}

/// Rows in each band of large images that decides the transforms.
const RANKED_ROWS: usize = 16;

/// All the pixels, or about `1 << bits` in bands of rows of a large image.
fn ranked_rows(px: &[u32], width: usize, bits: usize) -> Cow<'_, [u32]> {
    let step = sampling(px.len(), bits);
    if step == 1 {
        return px.into();
    }
    let bands = px.chunks(width * RANKED_ROWS).step_by(step);
    bands.flatten().copied().collect()
}

/// Transforms that may suit an image.
#[derive(Clone, Copy, Debug)]
struct Candidate {
    family: Family,
    /// Estimated size after a quick parse, in bits.
    cost: f32,
    /// The mode of the predictor, the same everywhere.
    mode: u8,
}

impl Candidate {
    /// A mode in each tile gains more over `GRADIENT` than it does over `SELECT`.
    fn rank(&self) -> f32 {
        self.cost * if self.mode == GRADIENT { 1.5 } else { 1.0 }
    }
}

/// Whether one of [`SINGLE_MODES`] leaves clearly less than [`SELECT`], as in gradients without noise,
/// which no photo does.
fn is_clean(px: &[u32], width: usize) -> bool {
    let sample = ranked_rows(px, width, 14);
    let left = |mode| {
        let modes = TileMap::new(width, sample.len() / width, 9, mode);
        transform::entropy(&transform::predict(&sample, width, &modes, 1))
    };
    let limit = left(SELECT) * CLEAN;
    SINGLE_MODES.into_iter().any(|mode| left(mode) < limit)
}

/// See [`is_clean`]: photos are over 0.95.
const CLEAN: f32 = 0.9;

/// The cross-colour transform does what subtracting green does, and better in small tiles, which the
/// estimates of [`rank_families`] show only in part.
const GREEN_TWICE: f32 = 1.02;

/// Transforms that may suit an image, the best first.
/// `pixels` is their number in the whole image.
fn rank_families(
    px: &[u32],
    width: usize,
    pixels: usize,
    colours: Option<&[u32]>,
) -> Vec<Candidate> {
    // Without a predictor.
    let indexed = colours.map(|c| transform::index_colours(px, width, c));
    let raw = indexed.as_deref().unwrap_or(px);
    let packed_width = colours.map_or(width, |c| {
        transform::tiles(width, transform::bundling(c.len()))
    });
    let tokens = lz77::greedy(raw, packed_width, FAR_MIN.0, false);
    let candidate = |family, mode, px: &[u32], tokens: &[Token]| Candidate {
        family,
        mode,
        cost: image::estimate(px, tokens),
    };
    let plain = Family {
        palette: colours.is_some(),
        subtract_green: false,
        predictor: false,
    };
    let mut ranking = vec![candidate(plain, 0, raw, &tokens)];
    if let Some(colours) = colours {
        // Of small files, the palette itself is a large part.
        let deltas = transform::palette_deltas(colours);
        let mut w = BitWriter::default();
        image::write_small(&mut w, &deltas, deltas.len());
        ranking[0].cost += w.bits() as f32 * px.len() as f32 / pixels as f32;
    }
    if colours.is_some() {
        // The palette itself may cost more than it saves.
        let tokens = lz77::greedy(px, width, FAR_MIN.0, false);
        let family = Family {
            palette: false,
            subtract_green: true,
            predictor: false,
        };
        let mut green = px.to_vec();
        transform::subtract_green(&mut green);
        ranking.push(candidate(family, 0, &green, &tokens));
        let raw = Family {
            subtract_green: false,
            ..family
        };
        ranking.push(candidate(raw, 0, px, &tokens));
    }
    let mut green = px.to_vec();
    transform::subtract_green(&mut green);
    if colours.is_none() {
        // The same pixels are equal, so that the parse is the same.
        let subtracted = Family {
            subtract_green: true,
            ..plain
        };
        ranking.push(candidate(subtracted, 0, &green, &tokens));
    }
    let unpredicted = ranking.iter().map(|c| c.cost).fold(f32::MAX, f32::min);
    // With the same predictor everywhere.
    let mut predicted = |subtract_green: bool, mode: u8| {
        let px = if subtract_green { &green } else { px };
        let family = Family {
            palette: false,
            subtract_green,
            predictor: true,
        };
        let modes = TileMap::new(width, px.len() / width, 9, mode);
        let mut residual = transform::predict(px, width, &modes, 1);
        if mode == SELECT {
            let costs = transform::measured_costs(&residual);
            let cross = transform::choose_cross(&residual, width, CROSS_BITS, |_, _| &costs, 16, 1);
            transform::cross_colour(&mut residual, width, &cross, 1);
        }
        let tokens = lz77::greedy(&residual, width, FAR_MIN.1, mode == GRADIENT);
        let mut candidate = candidate(family, mode, &residual, &tokens);
        if mode == SELECT && subtract_green {
            candidate.cost *= GREEN_TWICE;
        }
        ranking.push(candidate);
        candidate.cost
    };
    let (green, plain) = (predicted(true, SELECT), predicted(false, SELECT));
    // The same mode everywhere suits smooth images only, and gradients without noise.
    let best = green.min(plain);
    let smooth = best < SMOOTH * px.len() as f32 || is_clean(px, width);
    if smooth && best < unpredicted * RATIO {
        predicted(green < plain, LEFT);
        // Leaves nothing of channels that are ramps, which subtracting green would mix.
        predicted(false, GRADIENT);
    }
    ranking.sort_by(|a, b| a.rank().total_cmp(&b.rank()));
    ranking
}

/// The same for [`SMOOTH`] images, and for the others.
const CLOSE: f32 = 1.26;
const CLOSER: f32 = 1.1;

/// What a mode in each tile gains with the slower presets over a quick encoding.
const TILED: f32 = 0.95;

/// Encodes with the given transforms.
fn encode_with(
    mut px: Cow<'_, [u32]>,
    mut width: usize,
    colours: Option<&[u32]>,
    family: Family,
    settings: &Settings,
    workers: usize,
) -> BitWriter {
    let mut w = BitWriter::default();
    let transform = |w: &mut BitWriter, kind: u32| {
        w.put(1, 1);
        w.put(kind, 2);
    };
    if let Some(colours) = colours
        && family.palette
    {
        write_palette(&mut w, colours);
        px = transform::index_colours(&px, width, colours).into();
        width = transform::tiles(width, transform::bundling(colours.len()));
    }
    if family.subtract_green {
        transform(&mut w, 2);
        transform::subtract_green(px.to_mut());
    }
    if !family.predictor {
        w.put(0, 1);
        let parsed = image::parse(&px, width, &settings.coding, workers);
        image::write(&mut w, &px, width, &parsed, true);
        return w;
    }
    let chosen = choose_transforms(px, width, settings, None, workers);
    write_transformed(&mut w, width, &chosen);
    w
}

fn write_transformed(w: &mut BitWriter, width: usize, chosen: &Transformed) {
    let transform = |w: &mut BitWriter, kind: u32| {
        w.put(1, 1);
        w.put(kind, 2);
    };
    transform(w, 0);
    w.put(chosen.modes.bits - 2, 3);
    let names: Vec<u32> = chosen
        .modes
        .tiles
        .iter()
        .map(|&m| 0xff00_0000 | u32::from(m) << 8)
        .collect();
    image::write_small(w, &names, chosen.modes.cols);
    if let Some(cross) = chosen
        .cross
        .as_ref()
        .filter(|c| c.tiles.iter().any(|&t| t != Cross::default()))
    {
        transform(w, 1);
        w.put(cross.bits - 2, 3);
        let names: Vec<u32> = cross.tiles.iter().map(|&m| m.pixel()).collect();
        image::write_small(w, &names, cross.cols);
    }
    w.put(0, 1);
    image::write(w, &chosen.residual, width, &chosen.parsed, true);
}

/// Parameters of the predictor and cross-colour transforms, and what they lead to.
struct Transformed {
    modes: TileMap<u8>,
    cross: Option<TileMap<Cross>>,
    residual: Vec<u32>,
    parsed: Parsed,
    /// Sum of the squared differences from the image.
    error: u64,
}

/// `near` holds the pixels to stay near to, whether green is subtracted from `px`, and how near.
fn choose_transforms(
    mut px: Cow<'_, [u32]>,
    width: usize,
    settings: &Settings,
    near: Option<(&[u32], bool, Loss)>,
    workers: usize,
) -> Transformed {
    // First with a model of residuals in general, then with that of these residuals.
    let mut costs = vec![transform::default_costs()];
    let mut groups: Option<Groups> = None;
    let mut prices = [SKIP; transform::MODES];
    for &mode in settings.modes {
        prices[usize::from(mode)] = 4 * 256;
    }
    let mut cross = None;
    let mut round = 1;
    loop {
        let model = |x: usize, y: usize| &costs[groups.as_ref().map_or(0, |g| g.at(x, y))];
        let modes = transform::choose_predictors(
            &px,
            width,
            settings.predictor_bits,
            &prices,
            model,
            cross.as_ref(),
            settings.exact,
            workers,
        );
        if !settings.exact {
            transform::hide(px.to_mut(), width, &modes);
        }
        for (price, new) in prices.iter_mut().zip(transform::mode_prices(&modes)) {
            if *price != SKIP {
                *price = new;
            }
        }
        let mut residual = transform::predict(&px, width, &modes, workers);
        // Images of one channel have nothing to gain.
        if let Some(bits) = settings.cross_bits
            && residual.iter().any(|&p| p & 0x00ff_00ff != 0)
        {
            let measured = transform::measured_costs(&residual);
            let model = |x: usize, y: usize| match &groups {
                Some(g) => &costs[g.at(x, y)],
                None => &measured,
            };
            cross = Some(transform::choose_cross(
                &residual, width, bits, model, 16, workers,
            ));
        }
        if let Some((original, green_subtracted, loss)) = near
            && round == settings.rounds
        {
            costs
                .iter_mut()
                .for_each(|c| transform::prefer_steps(c, loss));
            let model = |x: usize, y: usize| &costs[groups.as_ref().map_or(0, |g| g.at(x, y))];
            transform::approximate(
                px.to_mut(),
                original,
                width,
                green_subtracted,
                &modes,
                cross.as_ref(),
                model,
                loss,
            );
            residual = transform::predict(&px, width, &modes, workers);
        }
        if let Some(cross) = &cross {
            transform::cross_colour(&mut residual, width, cross, workers);
        }
        if round == 1 && settings.rounds > 1 {
            costs = vec![transform::measured_costs(&residual)];
        } else {
            if round >= settings.rounds {
                let error = near.map_or(0, |(original, green_subtracted, _)| {
                    transform::error(&px, original, green_subtracted)
                });
                drop(px);
                let parsed = image::parse(&residual, width, &settings.coding, workers);
                return Transformed {
                    modes,
                    cross,
                    residual,
                    parsed,
                    error,
                };
            }
            // Only the groups are of use, and a quick parse gives good ones.
            let coding = Coding {
                passes: 0,
                ..settings.coding
            };
            let parsed = image::parse(&residual, width, &coding, workers);
            costs = parsed.groups.channel_costs(&residual, width);
            groups = Some(parsed.groups);
        }
        round += 1;
    }
}
