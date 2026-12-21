//! Lossless bitstream, VP8L (RFC 9649 §3).

mod bits;
mod cluster;
mod entropy;
mod image;
mod lz77;
mod prefix;
mod threads;
mod transform;

use crate::{Error, SpeedPreset};
use bits::BitWriter;
use cluster::{Effort, Groups};
use image::{Coding, Parsed};
use lz77::{Chains, Search};
use std::borrow::Cow;
use transform::{Cross, SKIP, TileMap};

/// Largest width and height of an image.
const MAX_SIZE: u32 = (1 << 14) - 1;

/// Encodes an RGBA image as the payload of a `VP8L` chunk. All four channels are kept exactly, even
/// colours under a zero alpha.
///
/// The output does not depend on the number of threads of the machine.
pub fn encode(width: u32, height: u32, rgba: &[u8], speed: SpeedPreset) -> Result<Vec<u8>, Error> {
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
    encode_stream(&mut w, px, width as usize, speed, threads::available());
    Ok(w.finish())
}

/// Encodes an alpha plane as the headerless stream of an `ALPH` chunk with lossless compression.
pub fn encode_alpha(
    width: u32,
    height: u32,
    alpha: &[u8],
    speed: SpeedPreset,
) -> Result<Vec<u8>, Error> {
    let pixels = checked_size(width, height)?;
    if alpha.len() != pixels {
        return Err(Error::InvalidInput("wrong number of alpha bytes"));
    }
    // Decoders read the green channel only.
    let px = alpha
        .iter()
        .map(|&a| 0xff00_0000 | u32::from(a) << 8)
        .collect();
    let mut w = BitWriter::default();
    encode_stream(&mut w, px, width as usize, speed, threads::available());
    Ok(w.finish())
}

fn checked_size(width: u32, height: u32) -> Result<usize, Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidInput("empty image"));
    }
    if width > MAX_SIZE || height > MAX_SIZE {
        return Err(Error::Unsupported("sides over 16384 pixels"));
    }
    Ok(width as usize * height as usize)
}

/// The transforms that suit an image. The palette replaces the other two on the colours, but its
/// indices can be predicted.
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
    coding: Coding,
}

/// `Coding::far_min` without and with a predictor.
const FAR_MIN: (usize, usize) = (8, 12);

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
            coding: Coding {
                max_cache_bits: 10,
                cache_sampling: sampling(pixels, 17),
                passes: 0,
                fresh: 0,
                far_min: if predicted { FAR_MIN.1 } else { FAR_MIN.0 },
                search: Search {
                    near: 0,
                    depth: 0,
                    long_depth: usize::from(!predicted),
                    nice: 0,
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

    /// One pass with everything in moderation.
    fn medium(family: Family, pixels: usize) -> Self {
        let predicted = family.predictor;
        Self {
            predictor_bits: if pixels < 40_000 { 2 } else { 3 },
            cross_bits: Some(5),
            modes: &ALL_MODES,
            rounds: 2,
            coding: Coding {
                max_cache_bits: 10,
                cache_sampling: sampling(pixels, 18),
                passes: 1,
                fresh: 0,
                far_min: if predicted { FAR_MIN.1 } else { FAR_MIN.0 },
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
            coding: Coding {
                max_cache_bits: 11,
                cache_sampling: 1,
                passes: 10,
                fresh: 2,
                far_min: if family.predictor {
                    FAR_MIN.1
                } else {
                    FAR_MIN.0
                },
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

/// Writes the transforms and the image.
fn encode_stream(
    w: &mut BitWriter,
    px: Vec<u32>,
    width: usize,
    speed: SpeedPreset,
    workers: usize,
) {
    let colours = transform::palette(&px);
    let colours = colours.as_deref();
    let encode = |family, settings: &Settings, workers| {
        encode_with(&px, width, colours, family, settings, workers)
    };
    // Large images are judged on bands of rows.
    let step = match speed {
        SpeedPreset::Slow | SpeedPreset::Thorough => 1,
        SpeedPreset::Fast => sampling(px.len(), 18),
        SpeedPreset::Medium => sampling(px.len(), 18),
    };
    let families = if step == 1 {
        rank_families(&px, width, colours)
    } else {
        let bands = px.chunks(width * RANKED_ROWS).step_by(step);
        rank_families(
            &bands.flatten().copied().collect::<Vec<_>>(),
            width,
            colours,
        )
    };
    let family = families[0].1;
    let single = match speed {
        SpeedPreset::Fast => Some(Settings::fast(family, px.len())),
        SpeedPreset::Medium => Some(Settings::medium(family, px.len())),
        SpeedPreset::Thorough => Some(Settings::thorough(family, px.len())),
        SpeedPreset::Slow => None,
    };
    if let Some(settings) = single {
        w.append(&encode(family, &settings, workers));
        return;
    }
    // Try the promising transforms quickly, then work on the best.
    let mut trials = Vec::new();
    for &(cost, family) in &families {
        if trials.is_empty() || cost <= families[0].0 * RATIO {
            let sizes = if family.predictor { 2..=5 } else { 3..=3 };
            trials.extend(sizes.map(|predictor_bits| {
                let settings = Settings::medium(family, px.len());
                (
                    family,
                    Settings {
                        predictor_bits,
                        ..settings
                    },
                )
            }));
        }
    }
    let results = threads::map(trials.len(), workers, |i| {
        encode(trials[i].0, &trials[i].1, workers.div_ceil(trials.len()))
    });
    let Some((quick, &(family, settings))) = results.iter().zip(&trials).min_by_key(|r| r.0.bits())
    else {
        return;
    };
    let slow = encode(
        family,
        &Settings::slow(family, settings.predictor_bits),
        workers,
    );
    w.append(if slow.bits() < quick.bits() {
        &slow
    } else {
        quick
    });
}

/// How much larger than the best an estimate may be for its transforms to be tried.
const RATIO: f32 = 1.5;

/// One in how many pixels to look at, for about `1 << bits` of them.
fn sampling(pixels: usize, bits: usize) -> usize {
    (pixels >> bits).max(1)
}

/// Rows in each band of large images that decides the transforms.
const RANKED_ROWS: usize = 32;

/// Transforms that may suit an image, the best first, with the size of the result of a quick parse.
fn rank_families(px: &[u32], width: usize, colours: Option<&[u32]>) -> Vec<(f32, Family)> {
    // Without a predictor.
    let indexed = colours.map(|c| transform::index_colours(px, width, c));
    let raw = indexed.as_deref().unwrap_or(px);
    let packed_width = colours.map_or(width, |c| {
        transform::tiles(width, transform::bundling(c.len()))
    });
    let tokens = lz77::greedy(raw, packed_width, Some(&Chains::new(raw)), FAR_MIN.0);
    let plain = Family {
        palette: colours.is_some(),
        subtract_green: false,
        predictor: false,
    };
    let mut ranking = vec![(image::estimate(raw, &tokens), plain)];
    let mut green = px.to_vec();
    transform::subtract_green(&mut green);
    if colours.is_none() {
        // The same pixels are equal, so that the parse is the same.
        let subtracted = Family {
            subtract_green: true,
            ..plain
        };
        ranking.push((image::estimate(&green, &tokens), subtracted));
    }
    // With the same predictor everywhere.
    for (px, subtract_green) in [(px, false), (&green, true)] {
        let modes = TileMap::new(width, px.len() / width, 9, 11);
        let residual = transform::predict(px, width, &modes, 1);
        let tokens = lz77::greedy(&residual, width, Some(&Chains::new(&residual)), FAR_MIN.1);
        let family = Family {
            palette: false,
            subtract_green,
            predictor: true,
        };
        ranking.push((image::estimate(&residual, &tokens), family));
    }
    ranking.sort_by(|a, b| a.0.total_cmp(&b.0));
    ranking
}

/// Encodes with the given transforms.
fn encode_with(
    px: &[u32],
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
    let mut px = Cow::Borrowed(px);
    if let Some(colours) = colours
        && family.palette
    {
        transform(&mut w, 3);
        w.put(colours.len() as u32 - 1, 8);
        image::write_small(&mut w, &transform::palette_deltas(colours), colours.len());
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
    let chosen = choose_transforms(&px, width, settings, workers);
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

fn choose_transforms(px: &[u32], width: usize, settings: &Settings, workers: usize) -> Transformed {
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
            px,
            width,
            settings.predictor_bits,
            &prices,
            model,
            cross.as_ref(),
            workers,
        );
        prices = transform::mode_prices(&modes);
        let mut residual = transform::predict(px, width, &modes, workers);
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
