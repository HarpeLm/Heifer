//! Encoding of images and animations.

use crate::{Error, Frame, Image, Metadata, Sample, Samples};

/// How much time to spend on smaller files. They are all lossless.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Speed {
    /// The fastest, for files that do not stay.
    Fastest,
    /// Fast, with files close to those of usual encoders.
    Fast,
    /// The default: smaller files than usual encoders, in less time.
    #[default]
    Medium,
    /// The smallest files, for those that are written once and read often.
    Slow,
}

/// How to write a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Time spent on smaller files.
    pub speed: Speed,
    /// What to write besides the pixels.
    pub metadata: Metadata,
    /// Threads to use at most; 0 uses every core. The file does not depend on it.
    pub max_threads: usize,
    /// How many times an animation plays; 0, the default, is for ever.
    pub plays: u32,
}

/// Encodes an RGBA image of up to 16 bits per sample.
pub fn encode<S: Sample>(_image: &Image<S>, _options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    Err(Error::InvalidInput("not written yet"))
}

/// Encodes an image of 1 to 4 channels.
pub fn encode_samples(_samples: &Samples, _options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    Err(Error::InvalidInput("not written yet"))
}

/// Encodes frames of the same size as an animated PNG file, whose first frame is the image that
/// viewers without support for animations show.
pub fn encode_animation<S: Sample>(
    _frames: &[Frame<S>],
    _options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    Err(Error::InvalidInput("not written yet"))
}
