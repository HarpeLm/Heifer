//! Lossless bitstream, VP8L (RFC 9649 §3).

mod bits;
mod pixels;
mod prefix;
mod transform;

use crate::Error;
use bits::BitReader;
use pixels::{read_main_image, read_sub_image};
use transform::{Blocks, Palette, Transform, undo_in_place};

/// Red, green, blue, alpha.
type Pixel = [u8; 4];

const SIGNATURE: u8 = 0x2F;
/// Largest width and height that the bitstream can store.
const MAX_SIDE: u32 = 1 << 14;

/// A decoded lossless image.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LosslessImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Whether the header announces transparency. `rgba` holds the decoded alpha either way.
    pub has_alpha: bool,
    /// Pixels in rows, 4 bytes each, alpha not premultiplied.
    pub rgba: Vec<u8>,
}

/// The size and alpha hint at the start of a bitstream.
pub(crate) struct Header {
    pub width: u32,
    pub height: u32,
    pub has_alpha: bool,
}

/// Length of the header, in bytes.
const HEADER: usize = 5;

/// Reads the header of the payload of a `VP8L` chunk.
pub(crate) fn read_header(data: &[u8]) -> Result<Header, Error> {
    let header = data.first_chunk::<HEADER>().ok_or(Error::UnexpectedEof)?;
    if header[0] != SIGNATURE {
        return Err(Error::Invalid("VP8L signature"));
    }
    let bits = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    if bits >> 29 != 0 {
        return Err(Error::Unsupported("VP8L version"));
    }
    Ok(Header {
        width: (bits & 0x3FFF) + 1,
        height: (bits >> 14 & 0x3FFF) + 1,
        has_alpha: bits >> 28 & 1 != 0,
    })
}

/// Decodes the payload of a `VP8L` chunk, unless it has more than `max_pixels` pixels.
pub fn decode(data: &[u8], max_pixels: u64) -> Result<LosslessImage, Error> {
    let Header {
        width,
        height,
        has_alpha,
    } = read_header(data)?;
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(Error::TooLarge);
    }
    let pixels = decode_stream(&data[HEADER..], width as usize, height as usize)?;
    Ok(LosslessImage {
        width,
        height,
        has_alpha,
        rgba: pixels.into_flattened(),
    })
}

/// Decodes the stream without header of an `ALPH` chunk, which starts after the first byte of its
/// payload. Returns one byte per pixel, before the alpha filter is undone.
///
/// The caller bounds the number of pixels; a side of more than 16384 is an error.
pub fn decode_alpha(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Invalid("empty alpha plane"));
    }
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(Error::TooLarge);
    }
    let pixels = decode_stream(data, width as usize, height as usize)?;
    Ok(pixels.iter().map(|pixel| pixel[1]).collect())
}

fn decode_stream(data: &[u8], width: usize, height: usize) -> Result<Vec<Pixel>, Error> {
    let mut reader = BitReader::new(data);
    let mut transforms: Vec<Transform> = Vec::new();
    // A palette packs several pixels in one: what follows it is narrower.
    let mut coded_width = width;
    let mut seen = 0u32;
    while reader.flag() {
        let kind = reader.read(2);
        if seen & 1 << kind != 0 {
            return Err(Error::Invalid("repeated transform"));
        }
        seen |= 1 << kind;
        transforms.push(match kind {
            0 => Transform::Predictor(read_blocks(&mut reader, coded_width, height)?),
            1 => Transform::Color(read_blocks(&mut reader, coded_width, height)?),
            2 => Transform::SubtractGreen,
            _ => {
                let colors = reader.read(8) as usize + 1;
                let stored = read_sub_image(&mut reader, colors, 1)?;
                let palette = Palette::new(&stored, coded_width);
                coded_width = palette.packed_width();
                Transform::Palette(palette)
            }
        });
    }
    let mut pixels = read_main_image(&mut reader, coded_width, height)?;

    let mut rest = &transforms[..];
    while let Some((last, before)) = rest.split_last() {
        if let Transform::Palette(palette) = last {
            pixels = palette.undo(pixels, height);
            coded_width = palette.width;
            rest = before;
        } else {
            // Up to a palette, or to a predictor: that one must be the last to touch the pixels.
            let start = rest
                .iter()
                .rposition(|t| matches!(t, Transform::Palette(_)))
                .map_or(0, |palette| palette + 1);
            let start = rest
                .iter()
                .rposition(|t| matches!(t, Transform::Predictor(_)))
                .map_or(start, |predictor| predictor.max(start));
            undo_in_place(&rest[start..], &mut pixels, coded_width);
            rest = &rest[..start];
        }
    }
    Ok(pixels)
}

fn read_blocks(reader: &mut BitReader, width: usize, height: usize) -> Result<Blocks, Error> {
    let bits = reader.read(3) + 2;
    let pixels = read_sub_image(
        reader,
        width.div_ceil(1 << bits),
        height.div_ceil(1 << bits),
    )?;
    Ok(Blocks { bits, pixels })
}
