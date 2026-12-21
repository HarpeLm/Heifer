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
use image::Coding;
use lz77::Search;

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

/// Transforms and settings to encode with.
#[derive(Clone, Copy)]
struct Plan {
    palette: bool,
    subtract_green: bool,
    /// Tile size of the predictor.
    predictor: Option<u32>,
    /// Tile size of the cross-colour transform.
    cross: Option<u32>,
    coding: Coding,
}

/// Writes the transforms and the image.
fn encode_stream(
    w: &mut BitWriter,
    px: Vec<u32>,
    width: usize,
    speed: SpeedPreset,
    workers: usize,
) {
    let _ = speed;
    let coding = Coding {
        max_cache_bits: 10,
        passes: 2,
        search: Search {
            depth: 32,
            nice: 256,
        },
        groups: Some((
            (3, 7),
            cluster::Effort {
                start: 64,
                rounds: 3,
            },
        )),
    };
    let colours = transform::palette(&px);
    let mut best: Option<(u64, BitWriter)> = None;
    for (palette, subtract_green, predictor, cross) in [
        (false, true, true, true),
        (false, false, true, true),
        (false, true, true, false),
        (false, false, true, false),
        (false, true, false, false),
        (false, false, false, false),
        (true, false, false, false),
        (true, false, true, false),
    ] {
        if palette && colours.is_none() {
            continue;
        }
        let plan = Plan {
            palette,
            subtract_green,
            predictor: predictor.then_some(4),
            cross: cross.then_some(4),
            coding,
        };
        let mut out = BitWriter::default();
        encode_plan(&mut out, &px, width, colours.as_deref(), &plan, workers);
        if best.as_ref().is_none_or(|b| out.bits() < b.0) {
            best = Some((out.bits(), out));
        }
    }
    if let Some(best) = best {
        w.append(&best.1);
    }
}

fn encode_plan(
    w: &mut BitWriter,
    px: &[u32],
    mut width: usize,
    colours: Option<&[u32]>,
    plan: &Plan,
    workers: usize,
) {
    let transform = |w: &mut BitWriter, kind: u32| {
        w.put(1, 1);
        w.put(kind, 2);
    };
    let mut px = std::borrow::Cow::Borrowed(px);
    if let Some(colours) = colours
        && plan.palette
    {
        transform(w, 3);
        w.put(colours.len() as u32 - 1, 8);
        image::write_small(w, &transform::palette_deltas(colours), colours.len());
        px = transform::index_colours(&px, width, colours).into();
        width = transform::tiles(width, transform::bundling(colours.len()));
    }
    if plan.subtract_green {
        transform(w, 2);
        transform::subtract_green(px.to_mut());
    }
    let all_modes: Vec<u8> = (0..transform::MODES as u8).collect();
    let source = px;
    let mut costs = vec![transform::default_costs()];
    let mut groups: Option<cluster::Groups> = None;
    let mut modes = None;
    let mut cross = None;
    let mut parsed = None;
    let mut residual = source.to_vec();
    let measured = 1;
    let refine = 0;
    for round in 0..=measured + refine {
        if let Some(bits) = plan.predictor {
            let model = |x: usize, y: usize| &costs[groups.as_ref().map_or(0, |g| g.at(x, y))];
            let mut prices = [[4 * 256, 256]; 14];
            if let Some(m) = &modes {
                let m: &transform::TileMap<u8> = m;
                let mut counts = [1u32; 14];
                for &t in &m.tiles {
                    counts[usize::from(t)] += 1;
                }
                for (p, n) in prices.iter_mut().zip(counts) {
                    let c = 256.0 * (entropy::log2(m.tiles.len() as f32) - entropy::log2(n as f32));
                    *p = [c as u32, (c as u32).min(256)];
                }
            }
            let m = transform::choose_predictors(
                &source,
                width,
                bits,
                &all_modes,
                &prices,
                model,
                cross.as_ref(),
                workers,
            );
            residual = transform::predict(&source, width, &m, workers);
            modes = Some(m);
        }
        if let Some(bits) = plan.cross {
            if round == 0 {
                costs = vec![transform::measured_costs(&residual)];
            }
            let model = |x: usize, y: usize| &costs[groups.as_ref().map_or(0, |g| g.at(x, y))];
            let c = transform::choose_cross(&residual, width, bits, model, 16, workers);
            transform::cross_colour(&mut residual, width, &c, workers);
            cross = Some(c);
        }
        if round < measured {
            costs = vec![transform::measured_costs(&residual)];
        } else {
            let p = image::parse(&residual, width, &plan.coding, workers);
            costs = p.groups.channel_costs(&residual, width);
            if round < measured + refine {
                groups = Some(p.groups);
            } else {
                parsed = Some(p);
            }
        }
    }
    if let Some(modes) = modes {
        transform(w, 0);
        w.put(modes.bits - 2, 3);
        let names: Vec<u32> = modes
            .tiles
            .iter()
            .map(|&m| 0xff00_0000 | u32::from(m) << 8)
            .collect();
        image::write_small(w, &names, modes.cols);
    }
    if let Some(cross) = cross {
        transform(w, 1);
        w.put(cross.bits - 2, 3);
        let names: Vec<u32> = cross.tiles.iter().map(|&m| m.pixel()).collect();
        image::write_small(w, &names, cross.cols);
    }
    w.put(0, 1);
    if let Some(parsed) = parsed {
        image::write(w, &residual, width, &parsed, true);
    }
}
