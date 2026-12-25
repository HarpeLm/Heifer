//! Pure-Rust PNG and APNG decoder and encoder for heifer.
//!
//! The decoder reads every PNG file of the third edition of the specification: gray, RGB and
//! palette images of 1 to 16 bits, with or without alpha, interlaced or not, and animations. The
//! encoder writes them too, in the smallest of the colour types that keep every sample.
//!
//! [`decode`] and [`decode_rgba8`] give RGBA images; [`decode_samples`] keeps the channels of the
//! file. [`Animation`] gives the frames of an animated file, composed.
//!
//! All code is safe Rust (`#![forbid(unsafe_code)]`), damaged files return an [`Error`], and
//! decoded images use [`heifer_core::Image`].

#![forbid(unsafe_code)]

mod animation;
mod chunks;
mod crc;
mod decode;
mod encode;
mod encode_animation;
mod error;
mod expand;
mod filter;
mod metadata;
mod parallel;
mod read_metadata;
mod reduce;
mod rows;
mod samples;
mod unfilter;
mod wave;
mod write_metadata;

pub use animation::Animation;
pub use encode::{EncodeOptions, Speed, encode, encode_samples};
pub use encode_animation::encode_animation;
pub use error::Error;
pub use heifer_core::{Image, Sample};
pub use metadata::{
    Chromaticities, Cicp, ContentLight, MasteringDisplay, Metadata, Resolution, Text,
};
pub use samples::{SampleData, Samples};

use std::time::Duration;

/// Limits of the decoding functions, applied before memory is allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Maximum number of pixels in an image.
    pub max_pixels: u64,
    /// Maximum memory used by the decoded image and its intermediate data, in bytes. The metadata,
    /// which [`read_metadata`] reads, have their own limit.
    pub max_alloc: u64,
    /// Threads to use at most; 0 uses every core. The pixels do not depend on it.
    pub max_threads: usize,
}

impl Options {
    /// Default limits: 268 million pixels and 4 GiB of working memory, on every core.
    pub const fn new() -> Self {
        Self {
            max_pixels: 1 << 28,
            max_alloc: 1 << 32,
            max_threads: 0,
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::new()
    }
}

/// How the file stores its pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorType {
    /// Gray samples of 1, 2, 4, 8 or 16 bits.
    Gray,
    /// Red, green and blue samples of 8 or 16 bits.
    Rgb,
    /// Indices of 1, 2, 4 or 8 bits in a palette.
    Palette,
    /// Gray and alpha samples of 8 or 16 bits.
    GrayAlpha,
    /// Red, green, blue and alpha samples of 8 or 16 bits.
    Rgba,
}

/// Description of a PNG file, read without decoding pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImageInfo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bits per sample, or per index in the palette, in the file. Images are decoded to 8 bits, or
    /// to 16 if the file has 16.
    pub bit_depth: u8,
    /// How the file stores its pixels.
    pub color_type: ColorType,
    /// Whether the file has an alpha channel or transparent colours.
    pub has_alpha: bool,
    /// Whether the image is interlaced.
    pub interlaced: bool,
    /// The animation, if the file has one.
    pub animation: Option<AnimationInfo>,
}

/// Description of an animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AnimationInfo {
    /// Number of frames, as the file announces it: a damaged one may have less.
    pub frames: u32,
    /// How many times to play them; 0 is for ever.
    pub plays: u32,
}

/// A frame of an animation, of the size of the whole image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame<S = u8> {
    /// The pixels to show, with the earlier frames under them.
    pub image: Image<S>,
    /// How long to show them.
    pub delay: Duration,
}

/// Description of a frame of an animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameInfo {
    /// How long to show the frame.
    pub delay: Duration,
    /// Whether nothing of the frames before it can be seen.
    pub keyframe: bool,
}

/// Reads the description of a file.
pub fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    decode::read_info(data)
}

/// Reads the description of the frames of an animation, without decoding them. A file without
/// animation has none.
pub fn read_frames(data: &[u8]) -> Result<Vec<FrameInfo>, Error> {
    animation::read_frames(data)
}

/// Reads the metadata of a file, of at most 256 MiB. Damaged ones are left out.
pub fn read_metadata(data: &[u8]) -> Result<Metadata, Error> {
    read_metadata::read_metadata(data)
}

/// Decodes the image to RGBA samples of 8 bits, or of 16 if the file has 16. For an animation, it
/// is the image that viewers without support for them show.
pub fn decode(data: &[u8]) -> Result<Image, Error> {
    decode::decode(data, &Options::default())
}

/// Like [`decode`], with explicit limits, and like [`decode_rgba8`] for an image of `u8`.
pub fn decode_with_options<S: Sample>(data: &[u8], options: &Options) -> Result<Image<S>, Error> {
    decode::decode(data, options)
}

/// Decodes the image to 8-bit RGBA samples.
pub fn decode_rgba8(data: &[u8]) -> Result<Image<u8>, Error> {
    decode::decode(data, &Options::default())
}

/// Decodes the image to its channels, with palettes as RGB or RGBA, and samples of 8 or 16 bits.
pub fn decode_samples(data: &[u8]) -> Result<Samples, Error> {
    decode::decode_samples(data, &Options::default())
}

/// Like [`decode_samples`], with explicit limits.
pub fn decode_samples_with_options(data: &[u8], options: &Options) -> Result<Samples, Error> {
    decode::decode_samples(data, options)
}
