//! Lossless bitstream, VP8L (RFC 9649 §3).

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
use bits::BitWriter;
use cluster::{Effort, Groups};
use image::{Coding, Parsed};
use lz77::{Chains, Search, Token};
use std::borrow::Cow;
use std::sync::Mutex;
use transform::{Cross, SKIP, TileMap};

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
    encode_pixels(width, height, rgba, speed, true, threads)
}

/// [`encode`], where `exact` is whether to keep the colours of fully transparent pixels.
pub(crate) fn encode_pixels(
    width: u32,
    height: u32,
    rgba: &[u8],
    speed: SpeedPreset,
    exact: bool,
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
    w.append(&encode_stream(px, width as usize, speed, exact, threads));
    Ok(w.finish())
}

/// Encodes an alpha plane as the headerless stream of an `ALPH` chunk with lossless compression.
/// `threads` is as for [`encode`].
pub fn encode_alpha(
    width: u32,
    height: u32,
    alpha: &[u8],
    speed: SpeedPreset,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    check_alpha(width, height, alpha)?;
    let threads = threads::effective(threads);
    let mut w = BitWriter::default();
    w.append(&encode_stream(
        green(alpha),
        width as usize,
        speed,
        true,
        threads,
    ));
    Ok(w.finish())
}

/// [`encode_alpha`] for the alpha of an RGBA image when it is a mask, with 4 values at most: quick,
/// and small when it has large flat areas, in multiples of 8 pixels wide.
pub(crate) fn encode_mask(width: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut values: Vec<u8> = Vec::new();
    for px in rgba.chunks_exact(4) {
        if !values.contains(&px[3]) {
            values.push(px[3]);
        }
        if values.len() > 4 {
            return None;
        }
    }
    values.sort_unstable();
    let colours = green(&values);
    let mut w = BitWriter::default();
    write_palette(&mut w, &colours);
    let packing = transform::bundling(colours.len());
    let index = |value: u8| values.iter().position(|&v| v == value).unwrap_or(0) as u32;
    let mut px = Vec::with_capacity(transform::tiles(width, packing) * (rgba.len() / width / 4));
    for row in rgba.chunks_exact(width * 4) {
        px.extend(row.chunks(4 << packing).map(|group| {
            let indices = group.chunks_exact(4).zip((0..).step_by(8 >> packing));
            let green = indices.fold(0, |sum, (px, shift)| sum | index(px[3]) << shift);
            0xff00_0000 | green << 8
        }));
    }
    w.put(0, 1);
    let family = Family {
        palette: true,
        subtract_green: false,
        predictor: false,
    };
    let mut coding = Settings::fast(family, px.len()).coding;
    coding.cache_bits = (0, 0);
    coding.groups = None;
    coding.passes = 1;
    let width = transform::tiles(width, packing);
    let parsed = image::parse(&px, width, &coding, 1);
    image::write(&mut w, &px, width, &parsed, true);
    Some(w.finish())
}

fn write_palette(w: &mut BitWriter, colours: &[u32]) {
    w.put(1, 1);
    w.put(3, 2);
    w.put(colours.len() as u32 - 1, 8);
    image::write_small(w, &transform::palette_deltas(colours), colours.len());
}

/// Checks the size of an alpha plane.
pub(crate) fn check_alpha(width: u32, height: u32, alpha: &[u8]) -> Result<(), Error> {
    if alpha.len() != checked_size(width, height)? {
        return Err(Error::InvalidInput("wrong number of alpha bytes"));
    }
    Ok(())
}

/// Roughly the bits that [`encode_alpha`] takes, judged on bands of rows when the plane is large.
pub(crate) fn estimate_alpha(width: usize, alpha: &[u8]) -> f32 {
    let px = green(alpha);
    let px = ranked_rows(&px, width);
    rank_families(&px, width, transform::palette(&px).as_deref())[0].cost
}

/// Pixels for an alpha plane: decoders read the green channel only.
fn green(alpha: &[u8]) -> Vec<u32> {
    let pixel = |&a| 0xff00_0000 | u32::from(a) << 8;
    alpha.iter().map(pixel).collect()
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
            cross_bits: None,
            modes: &[1, 2, 7, 11, 12],
            rounds: 1,
            exact: true,
            coding: Coding {
                cache_bits: (0, 10),
                cache_sampling: sampling(pixels, 17),
                passes: 0,
                fresh: 0,
                far_min: if predicted { FAR_MIN.1 } else { FAR_MIN.0 },
                diagonals: false,
                search: Search {
                    near: 4,
                    depth: 1,
                    long_depth: 1,
                    nice: 64,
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
            cross_bits: Some(5),
            modes: &ALL_MODES,
            rounds: 2,
            exact: true,
            coding: Coding {
                cache_bits: (0, 10),
                cache_sampling: sampling(pixels, 18),
                passes: 1,
                fresh: 0,
                far_min: if predicted { FAR_MIN.1 } else { FAR_MIN.0 },
                diagonals: false,
                search: Search {
                    near: 12,
                    depth: if predicted { 2 } else { 8 },
                    long_depth: 4,
                    nice: 128,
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

    /// For [`SIMPLE`] images: few codes, but good ones.
    fn medium_simple(family: Family, pixels: usize) -> Self {
        let mut settings = Self::medium(family, pixels);
        settings.coding.passes = 2;
        settings.coding.fresh = 1;
        settings.group_tiles((5, 6));
        settings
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

    /// For [`SMOOTH`] images.
    fn suit_smooth(&mut self, family: Family, speed: SpeedPreset) {
        if !family.predictor {
            return;
        }
        // The residuals of ramps repeat, but not all from the same place.
        self.coding.search.long_depth = 32;
        if speed != SpeedPreset::Fast || !family.subtract_green {
            self.cross_bits = Some(cross_bits(speed));
        }
    }

    /// Several parses, with small tiles.
    fn thorough(family: Family, pixels: usize) -> Self {
        let medium = Self::medium(family, pixels);
        let slow = Self::slow(family, medium.predictor_bits);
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
    fn slow(family: Family, predictor_bits: u32) -> Self {
        Self {
            predictor_bits,
            cross_bits: Some(5),
            modes: &ALL_MODES,
            rounds: 3,
            exact: true,
            coding: Coding {
                cache_bits: (0, 11),
                cache_sampling: 1,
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
    px: Vec<u32>,
    width: usize,
    speed: SpeedPreset,
    exact: bool,
    workers: usize,
) -> BitWriter {
    let colours = transform::palette(&px);
    let colours = colours.as_deref();
    let encode = |px, family, settings: &Settings, workers| {
        let settings = Settings { exact, ..*settings };
        encode_with(px, width, colours, family, &settings, workers)
    };
    // Large images are judged on bands of rows.
    let judged = match speed {
        SpeedPreset::Slow | SpeedPreset::Thorough => Cow::Borrowed(&px[..]),
        SpeedPreset::Fast | SpeedPreset::Medium => ranked_rows(&px, width),
    };
    let mut families = rank_families(&judged, width, colours);
    let density = families[0].cost / judged.len() as f32;
    drop(judged);
    if speed != SpeedPreset::Slow && density < GRAPHIC && px.len() > SMALL {
        let smooth = density < SMOOTH;
        let sample = ranked_rows(&px, width);
        let quick = |family, settings: &Settings| {
            let settings = Settings { exact, ..*settings };
            encode_with((&sample[..]).into(), width, colours, family, &settings, 1)
        };
        refine(&mut families, speed, smooth, sample.len(), quick, workers);
    }
    let best = families[0];
    let simple = density < SIMPLE;
    // Where little is left to code, looking harder does not always end better.
    let faster = match speed {
        SpeedPreset::Slow if density < SMOOTH => Some(SpeedPreset::Thorough),
        SpeedPreset::Thorough if density < SMOOTH => Some(SpeedPreset::Medium),
        _ => None,
    };
    let faster = faster.map(|speed| encode_stream(px.clone(), width, speed, exact, workers));
    let or_faster = |mut results: Vec<BitWriter>| {
        results.extend(faster);
        results
            .into_iter()
            .min_by_key(BitWriter::bits)
            .unwrap_or_default()
    };
    let settings = match speed {
        SpeedPreset::Fast if best.family.palette || px.len() <= SMALL || density < GRAPHIC => {
            Some(Settings::fast_graphic as fn(Family, usize) -> Settings)
        }
        SpeedPreset::Fast => Some(Settings::fast as _),
        SpeedPreset::Medium if simple => Some(Settings::medium_simple as _),
        SpeedPreset::Medium => Some(Settings::medium as _),
        SpeedPreset::Thorough => Some(Settings::thorough as _),
        SpeedPreset::Slow => None,
    };
    if let Some(settings) = settings {
        // The estimates are off by more than they differ, and small images take little time: these
        // try the best transforms of each kind. So do simple ones, with fewer kinds.
        let mut trials = vec![best];
        if speed != SpeedPreset::Fast && (simple || px.len() <= SMALL) {
            let ratio = if simple { RATIO } else { SMALL_RATIO };
            let single = |c: &Candidate| !simple && SINGLE_MODES.contains(&c.mode);
            let kind = |c: &Candidate| (c.family.predictor, single(c));
            for c in &families {
                if c.cost < best.cost * ratio && trials.iter().all(|t| kind(t) != kind(c)) {
                    trials.push(*c);
                }
            }
        }
        let packed = colours.is_some_and(|c| transform::bundling(c.len()) > 0);
        let together = together(workers, px.len()).min(trials.len());
        let pixels = px.len();
        let settings = |Candidate { family, mode, .. }: Candidate| {
            let mut settings = settings(family, pixels);
            if simple && packed && family.palette && speed != SpeedPreset::Fast {
                // Several pixels in one: the same area takes smaller tiles.
                settings.group_tiles((2, 2));
            }
            if density < SMOOTH {
                settings.suit_smooth(family, speed);
            }
            if SINGLE_MODES.contains(&mode) {
                settings.keep_one_mode(mode);
            }
            settings
        };
        if trials.len() == 1 {
            // Without a copy of the pixels.
            return or_faster(vec![encode(
                px.into(),
                best.family,
                &settings(best),
                workers,
            )]);
        }
        let result = smallest(trials.len(), together, |i| {
            let settings = settings(trials[i]);
            encode(
                (&px).into(),
                trials[i].family,
                &settings,
                workers.div_ceil(together),
            )
        });
        return or_faster(result.into_iter().map(|r| r.1).collect());
    }
    // Try the promising transforms quickly, then work on the best, with and without a predictor when
    // these are close.
    let mut trials = Vec::new();
    for &Candidate { cost, family, mode } in &families {
        if !trials.is_empty() && cost > best.cost * RATIO {
            break;
        }
        let mut settings = Settings::medium(family, px.len());
        if density < SMOOTH {
            settings.suit_smooth(family, speed);
        }
        if SINGLE_MODES.contains(&mode) {
            settings.keep_one_mode(mode);
            for subtract_green in [false, true] {
                let family = Family {
                    subtract_green,
                    ..family
                };
                trials.push((family, mode, settings));
            }
            continue;
        }
        if !family.predictor {
            trials.push((family, mode, settings));
            continue;
        }
        for predictor_bits in 2..=5 {
            settings.predictor_bits = predictor_bits;
            trials.push((family, mode, settings));
        }
    }
    let together = together(workers, px.len());
    let best_of = |predictor: bool| {
        let kind: Vec<_> = trials
            .iter()
            .filter(|t| t.0.predictor == predictor)
            .collect();
        let (i, quick) = smallest(kind.len(), together, |i| {
            let (family, _, settings) = kind[i];
            encode((&px).into(), *family, settings, workers.div_ceil(together))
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
        let &(family, mode, settings) = quick[i].0;
        let mut settings = Settings::slow(family, settings.predictor_bits);
        if density < SMOOTH {
            settings.suit_smooth(family, speed);
        }
        if SINGLE_MODES.contains(&mode) {
            settings.keep_one_mode(mode);
        }
        encode((&px).into(), family, &settings, workers)
    });
    let quick = quick.into_iter().map(|q| q.1);
    or_faster(quick.chain(slow.map(|s| s.1)).collect())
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
    workers.min((1 << 26) / pixels).max(1)
}

/// How much larger than the best an estimate may be for its transforms to be tried.
const RATIO: f32 = 1.5;

/// Bits per pixel, as estimated, below which an image is not a photo, below which it is made of flat
/// areas and ramps, and below which it repeats itself so much that the estimates are poor but
/// encoding is quick.
const GRAPHIC: f32 = 4.5;
const SMOOTH: f32 = 1.5;
const SIMPLE: f32 = 0.15;

/// Pixels of an image that is quick to encode several times, and like [`RATIO`] for these.
const SMALL: usize = 1 << 16;
const SMALL_RATIO: f32 = 1.12;

/// One in how many pixels to look at, for about `1 << bits` of them.
fn sampling(pixels: usize, bits: usize) -> usize {
    (pixels >> bits).max(1)
}

/// Rows in each band of large images that decides the transforms.
const RANKED_ROWS: usize = 32;

/// All the pixels, or bands of rows of a large image.
fn ranked_rows(px: &[u32], width: usize) -> Cow<'_, [u32]> {
    let step = sampling(px.len(), 18);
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

/// Transforms that may suit an image, the best first.
fn rank_families(px: &[u32], width: usize, colours: Option<&[u32]>) -> Vec<Candidate> {
    // Without a predictor.
    let indexed = colours.map(|c| transform::index_colours(px, width, c));
    let raw = indexed.as_deref().unwrap_or(px);
    let packed_width = colours.map_or(width, |c| {
        transform::tiles(width, transform::bundling(c.len()))
    });
    let tokens = lz77::greedy(
        raw,
        packed_width,
        Some(&Chains::new(raw, false)),
        FAR_MIN.0,
        false,
    );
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
        let residual = transform::predict(px, width, &modes, 1);
        let tokens = lz77::greedy(
            &residual,
            width,
            Some(&Chains::new(&residual, false)),
            FAR_MIN.1,
            mode == GRADIENT,
        );
        let candidate = candidate(family, mode, &residual, &tokens);
        ranking.push(candidate);
        candidate.cost
    };
    let (green, plain) = (predicted(true, SELECT), predicted(false, SELECT));
    if unpredicted * RATIO > green.min(plain) {
        predicted(green < plain, LEFT);
        // Leaves nothing of channels that are ramps, which subtracting green would mix.
        predicted(false, GRADIENT);
    }
    ranking.sort_by(|a, b| a.rank().total_cmp(&b.rank()));
    ranking
}

/// Transforms whose estimates are this close are compared again by [`refine`].
const CLOSE: f32 = 1.26;
const CLOSER: f32 = 1.1;

/// What a mode in each tile gains with the slower presets over a quick encoding.
const TILED: f32 = 0.95;

/// Ranks the best candidates by quick encodings, with `encode`, of a sample of `pixels`. The estimates know neither the colour cache, nor
/// groups, nor what a mode and a cross-colour element in each tile gain, which matters most where
/// little is left to code.
fn refine(
    families: &mut Vec<Candidate>,
    speed: SpeedPreset,
    smooth: bool,
    pixels: usize,
    encode: impl Fn(Family, &Settings) -> BitWriter + Sync,
    workers: usize,
) {
    let limit = families[0].rank() * if smooth { CLOSE } else { CLOSER };
    families.retain(|c| c.rank() <= limit);
    if !smooth {
        // The best with a predictor and the best without.
        let best = families[0].family.predictor;
        let other = families
            .iter()
            .copied()
            .find(|c| c.family.predictor != best);
        families.truncate(1);
        families.extend(other);
    }
    if families.len() < 2 {
        return;
    }
    let costs = threads::map(families.len(), workers, |i| {
        let Candidate { family, mode, .. } = families[i];
        let mut settings = Settings::fast(family, pixels);
        if let Some((_, effort)) = &mut settings.coding.groups {
            effort.start = 16;
        }
        if smooth && !family.subtract_green {
            settings.cross_bits = Some(cross_bits(speed));
        }
        if SINGLE_MODES.contains(&mode) {
            settings.keep_one_mode(mode);
        }
        let bits = encode(family, &settings).bits() as f32;
        // The other presets choose better modes.
        let tiled = mode == SELECT && speed != SpeedPreset::Fast;
        bits * if tiled { TILED } else { 1.0 }
    });
    for (candidate, cost) in families.iter_mut().zip(costs) {
        candidate.cost = cost;
    }
    families.sort_by(|a, b| a.cost.total_cmp(&b.cost));
}

/// Cross-colour tiles of [`SMOOTH`] images.
fn cross_bits(speed: SpeedPreset) -> u32 {
    if speed == SpeedPreset::Fast { 5 } else { 6 }
}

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
    let chosen = choose_transforms(px, width, settings, workers);
    transform(&mut w, 0);
    w.put(chosen.modes.bits - 2, 3);
    let names: Vec<u32> = chosen
        .modes
        .tiles
        .iter()
        .map(|&m| 0xff00_0000 | u32::from(m) << 8)
        .collect();
    image::write_small(&mut w, &names, chosen.modes.cols);
    if let Some(cross) = chosen
        .cross
        .filter(|c| c.tiles.iter().any(|&t| t != Cross::default()))
    {
        transform(&mut w, 1);
        w.put(cross.bits - 2, 3);
        let names: Vec<u32> = cross.tiles.iter().map(|&m| m.pixel()).collect();
        image::write_small(&mut w, &names, cross.cols);
    }
    w.put(0, 1);
    image::write(&mut w, &chosen.residual, width, &chosen.parsed, true);
    w
}

/// Parameters of the predictor and cross-colour transforms, and what they lead to.
struct Transformed {
    modes: TileMap<u8>,
    cross: Option<TileMap<Cross>>,
    residual: Vec<u32>,
    parsed: Parsed,
}

fn choose_transforms(
    mut px: Cow<'_, [u32]>,
    width: usize,
    settings: &Settings,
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
            let chosen = transform::choose_cross(&residual, width, bits, model, 16, workers);
            transform::cross_colour(&mut residual, width, &chosen, workers);
            cross = Some(chosen);
        }
        if round == 1 && settings.rounds > 1 {
            costs = vec![transform::measured_costs(&residual)];
        } else {
            if round >= settings.rounds {
                drop(px);
                let parsed = image::parse(&residual, width, &settings.coding, workers);
                return Transformed {
                    modes,
                    cross,
                    residual,
                    parsed,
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
