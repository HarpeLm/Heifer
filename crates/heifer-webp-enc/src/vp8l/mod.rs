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
const MAX_SIZE: u32 = 1 << 14;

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

/// Writes the transforms and the image.
fn encode_stream(
    w: &mut BitWriter,
    mut px: Vec<u32>,
    width: usize,
    speed: SpeedPreset,
    workers: usize,
) {
    let height = px.len() / width;
    w.put(1, 1);
    w.put(2, 2);
    transform::subtract_green(&mut px);
    let defaults = transform::default_costs();
    let bits = 4;
    let modes: Vec<u8> = (0..transform::MODES as u8).collect();
    let modes =
        transform::choose_predictors(&px, width, bits, &modes, |_, _| &defaults, None, workers);
    w.put(1, 1);
    w.put(0, 2);
    w.put(bits - 2, 3);
    let names: Vec<u32> = modes
        .tiles
        .iter()
        .map(|&m| 0xff00_0000 | u32::from(m) << 8)
        .collect();
    image::write_small(w, &names, modes.cols);
    let mut px = transform::predict(&px, width, &modes, workers);
    let cross = transform::choose_cross(&px, width, bits, |_, _| &defaults, 16, workers);
    w.put(1, 1);
    w.put(1, 2);
    w.put(bits - 2, 3);
    let names: Vec<u32> = cross.tiles.iter().map(|&m| m.pixel()).collect();
    image::write_small(w, &names, cross.cols);
    transform::cross_colour(&mut px, width, &cross, workers);
    w.put(0, 1);
    let _ = (speed, height);
    let coding = Coding {
        max_cache_bits: 10,
        passes: 2,
        search: Search {
            depth: 32,
            nice: 256,
        },
        groups: Some((
            4,
            cluster::Effort {
                start: 64,
                rounds: 3,
            },
        )),
    };
    let parsed = image::parse(&px, width, &coding, workers);
    image::write(w, &px, width, &parsed, true);
}
