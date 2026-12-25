//! Encoding of whole files: baseline ones without metadata for now.

use crate::encode::{Encoder, Scratch};
use crate::{Error, Image, Metadata, Sample, Samples};

/// How many pixels share a chroma sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChromaSampling {
    /// One for 2x2 pixels, like most files.
    #[default]
    Yuv420,
    /// One for two pixels of a row.
    Yuv422,
    /// One for each pixel, for drawings and texts.
    Yuv444,
}

/// How to write a file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Quality on the scale of libjpeg, 1 to 100. Default: 75.
    pub quality: u8,
    /// Resolution of chroma. Default: [`ChromaSampling::Yuv420`].
    pub sampling: ChromaSampling,
    /// Write a progressive file: smaller, and slower to decode. Default: `false`.
    pub progressive: bool,
    /// Make Huffman tables for the image: a smaller file, in more time. Progressive files always
    /// have them. Default: `true`.
    pub optimize: bool,
    /// What to write besides the pixels.
    pub metadata: Metadata,
    /// Threads to use at most; 0 uses every core. The file does not depend on it.
    pub max_threads: usize,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            quality: 75,
            sampling: ChromaSampling::default(),
            progressive: false,
            optimize: true,
            metadata: Metadata::default(),
            max_threads: 0,
        }
    }
}

/// Encodes an RGBA image of 8 bits per sample. JPEG has no alpha: the colours of transparent
/// pixels are written as they are.
pub fn encode<S: Sample>(image: &Image<S>, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    if image.bit_depth != 8 {
        return Err(Error::InvalidInput("not 8 bits per sample"));
    }
    let pixels = image.data.as_chunks::<4>().0.iter();
    let rgb = pixels.flat_map(|&[r, g, b, _]| [r, g, b].map(|value| value.to_u16() as u8));
    let samples = Samples::new(image.width, image.height, 3, rgb.collect());
    encode_samples(&samples, options)
}

/// Encodes a gray or RGB image.
pub fn encode_samples(samples: &Samples, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    let sides = 1..=65535;
    if !sides.contains(&samples.width) || !sides.contains(&samples.height) {
        return Err(Error::InvalidInput("a side is not 1 to 65535 pixels"));
    }
    if !matches!(samples.channels, 1 | 3) {
        return Err(Error::InvalidInput("not 1 or 3 channels"));
    }
    let count = u64::from(samples.width) * u64::from(samples.height) * u64::from(samples.channels);
    if samples.data.len() as u64 != count {
        return Err(Error::InvalidInput("wrong number of samples"));
    }
    if options.progressive || options.sampling != ChromaSampling::Yuv420 {
        return Err(Error::Unsupported("progressive files and other samplings"));
    }
    let encoder = Encoder::new(samples.channels.into(), options.quality);
    let mut out = encoder.tables();
    let mut image = Vec::new();
    let width = samples.width as usize;
    encoder.encode(&samples.data, width, &mut Scratch::default(), &mut image);
    // One stream of the two: without the end of the first one, nor the start of the other one.
    out.truncate(out.len() - 2);
    out.extend_from_slice(&image[2..]);
    Ok(out)
}
