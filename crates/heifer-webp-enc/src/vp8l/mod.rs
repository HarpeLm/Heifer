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
use transform::{Cross, TileMap};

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
    cross: bool,
}

/// How to look for the parameters of the transforms, and to code the result.
#[derive(Clone, Copy)]
struct Settings {
    /// Tile sizes of the predictor and of the cross-colour transform.
    predictor_bits: u32,
    cross_bits: u32,
    /// Rounds of choosing the transforms again, given the prefix codes that they led to.
    refinements: usize,
    coding: Coding,
}

impl Settings {
    /// One pass with everything in moderation.
    fn medium(family: Family) -> Self {
        let predicted = family.predictor;
        Self {
            predictor_bits: 3,
            cross_bits: 5,
            refinements: 0,
            coding: Coding {
                max_cache_bits: 10,
                cache_sampling: if predicted { 4 } else { 1 },
                passes: 1,
                search: Search {
                    near: 12,
                    depth: if predicted { 2 } else { 8 },
                    nice: 128,
                },
                groups: Some((
                    if predicted { (3, 3) } else { (4, 4) },
                    Effort {
                        start: 32,
                        rounds: 2,
                    },
                )),
            },
        }
    }

    /// Little is left to gain by looking harder.
    fn slow(predictor_bits: u32) -> Self {
        Self {
            predictor_bits,
            cross_bits: 5,
            refinements: 1,
            coding: Coding {
                max_cache_bits: 11,
                cache_sampling: 1,
                passes: 4,
                search: Search {
                    near: 120,
                    depth: 128,
                    nice: 1024,
                },
                groups: Some((
                    (2, 7),
                    Effort {
                        start: 128,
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
    let family = best_family(&px, width, colours);
    if speed != SpeedPreset::Slow {
        w.append(&encode(family, &Settings::medium(family), workers));
        return;
    }
    let mut families = Vec::new();
    for bits in 0..8 {
        let family = Family {
            palette: false,
            subtract_green: bits & 1 == 0,
            predictor: bits & 2 == 0,
            cross: bits & 4 == 0,
        };
        if family.predictor || !family.cross {
            families.push(family);
        }
        if colours.is_some() && !family.subtract_green && !family.cross {
            families.push(Family {
                palette: true,
                ..family
            });
        }
    }
    let quick = threads::map(families.len(), workers, |i| {
        encode(families[i], &Settings::medium(families[i]), 1)
    });
    let mut order: Vec<usize> = (0..families.len()).collect();
    order.sort_by_key(|&i| quick[i].bits());
    order.truncate(2);
    let mut trials = Vec::new();
    for i in order {
        let sizes = if families[i].predictor { 2..=4 } else { 4..=4 };
        trials.extend(sizes.map(|bits| (families[i], Settings::slow(bits))));
    }
    let thorough = threads::map(trials.len(), workers, |i| {
        encode(trials[i].0, &trials[i].1, 1)
    });
    if let Some(best) = quick.iter().chain(&thorough).min_by_key(|w| w.bits()) {
        w.append(best);
    }
}

/// Guesses which transforms suit an image from the result of quick parses.
fn best_family(px: &[u32], width: usize, colours: Option<&[u32]>) -> Family {
    let plain = Family {
        palette: false,
        subtract_green: false,
        predictor: false,
        cross: false,
    };
    // Without a predictor.
    let indexed = colours.map(|c| transform::index_colours(px, width, c));
    let raw = indexed.as_deref().unwrap_or(px);
    let packed_width = colours.map_or(width, |c| {
        transform::tiles(width, transform::bundling(c.len()))
    });
    let chains = Chains::new(raw);
    let tokens = lz77::greedy(raw, packed_width, Some(&chains));
    let mut best = (
        image::estimate(raw, &tokens),
        Family {
            palette: colours.is_some(),
            ..plain
        },
    );
    let mut green = px.to_vec();
    transform::subtract_green(&mut green);
    if colours.is_none() {
        // The same pixels are equal, so that the parse is the same.
        let cost = image::estimate(&green, &tokens);
        if cost < best.0 {
            best = (
                cost,
                Family {
                    subtract_green: true,
                    ..plain
                },
            );
        }
    }
    // With the same predictor everywhere.
    for (px, subtract_green) in [(px, false), (&green, true)] {
        let modes = transform::TileMap::new(width, px.len() / width, 9, 11);
        let residual = transform::predict(px, width, &modes, 1);
        let chains = Chains::new(&residual);
        let tokens = lz77::greedy(&residual, width, Some(&chains));
        let cost = image::estimate(&residual, &tokens);
        if cost < best.0 {
            best = (
                cost,
                Family {
                    subtract_green,
                    predictor: true,
                    cross: true,
                    palette: false,
                },
            );
        }
    }
    best.1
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
    let chosen = choose_transforms(&px, width, family.cross, settings, workers);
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
    px: &[u32],
    width: usize,
    with_cross: bool,
    settings: &Settings,
    workers: usize,
) -> Transformed {
    // First with a model of residuals in general, then with that of these residuals.
    let mut costs = vec![transform::default_costs()];
    let mut groups: Option<Groups> = None;
    let mut prices = [4 * 256; transform::MODES];
    let mut cross = None;
    let mut round = 0;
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
        if with_cross {
            let measured = transform::measured_costs(&residual);
            let model = |x: usize, y: usize| match &groups {
                Some(g) => &costs[g.at(x, y)],
                None => &measured,
            };
            let chosen =
                transform::choose_cross(&residual, width, settings.cross_bits, model, 16, workers);
            transform::cross_colour(&mut residual, width, &chosen, workers);
            cross = Some(chosen);
        }
        if round == 0 {
            costs = vec![transform::measured_costs(&residual)];
        } else {
            let parsed = image::parse(&residual, width, &settings.coding, workers);
            if round > settings.refinements {
                return Transformed {
                    modes,
                    cross,
                    residual,
                    parsed,
                };
            }
            costs = parsed.groups.channel_costs(&residual, width);
            groups = Some(parsed.groups);
        }
        round += 1;
    }
}
