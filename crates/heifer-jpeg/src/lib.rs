//! Pure-Rust JPEG decoder and encoder for heifer.
//!
//! [`decode`] and [`decode_rgba8`] give RGBA images; [`decode_samples`] gives gray, RGB or CMYK
//! samples. The pixels are those of libjpeg-turbo with its default settings: the accurate integer
//! transform and the interpolation of chroma. [`encode`] and [`encode_samples`] write files.
//!
//! # What the decoder reads
//!
//! Baseline, extended sequential and progressive files with Huffman codes and samples of 8 bits:
//! gray, YCbCr, RGB, CMYK and YCCK, with every sampling ratio, restart intervals and any legal
//! order of scans. Arithmetic, lossless and hierarchical coding, 12-bit samples and other numbers
//! of components are an [`Error::Unsupported`] or an [`Error::UnsupportedPrecision`], from
//! [`read_info`] too.
//!
//! The samples differ from those of libjpeg-turbo in three cases only:
//!
//! - ratios that are not whole, such as 3 to 2, which it refuses, repeat the nearest sample;
//! - progressive files that end before the last bits of their coefficients are decoded as they are,
//!   where it smooths the blocks to guess what is missing;
//! - quantization tables so large that the transform overflows, where its own versions, with and
//!   without SIMD, do not agree either.
//!
//! # Truncated and damaged files
//!
//! A file that ends before all its coefficients is an [`Error::UnexpectedEof`], and one with damaged
//! coefficients or restart markers an [`Error::Corrupt`]. libjpeg-turbo gives a warning and an image
//! whose rest is plain gray, which a program that ignores warnings takes for the real one: half of
//! the rows for half of a baseline file. Here, an image that is returned is the whole image. Only the
//! end marker may be missing, and what follows the last scan does not matter.
//!
//! A progressive file that has an end marker is whole for its writer, even if its scans leave out
//! the last bits: it is decoded with what it has. Without that marker, every bit has to be there.
//!
//! All code is safe Rust (`#![forbid(unsafe_code)]`), damaged files return an [`Error`], and
//! decoded images use [`heifer_core::Image`].

#![forbid(unsafe_code)]

pub mod abbreviated;
mod decode;
mod encode;
mod error;
mod frame;
mod huffman;
mod metadata;
mod output;
mod parallel;
mod read;
mod read_metadata;
mod samples;
mod stream;
mod transform;
mod write;
mod write_blocks;
mod write_huffman;
mod write_md5;
mod write_metadata;
mod write_parallel;
mod write_scans;

pub use error::Error;
pub use heifer_core::{Image, Sample};
pub use metadata::{Density, DensityUnit, Metadata};
pub use samples::Samples;
pub use write::{ChromaSampling, EncodeOptions, encode, encode_samples};

/// Limits of the decoding functions, applied before memory is allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Maximum number of pixels in an image.
    pub max_pixels: u64,
    /// Maximum memory used by the decoded image and its intermediate data, in bytes. The metadata,
    /// which [`read_metadata`] reads, are never larger than the file.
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
#[non_exhaustive]
pub enum ColorType {
    /// One component.
    Gray,
    /// Luma and two chroma components: most files.
    YCbCr,
    /// Red, green and blue.
    Rgb,
    /// Cyan, magenta, yellow and black.
    Cmyk,
    /// The first three components of CMYK as luma and chroma, then black.
    Ycck,
}

/// Description of a JPEG file, read without decoding pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImageInfo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// How the file stores its pixels.
    pub color_type: ColorType,
    /// Horizontal and vertical sampling factors of the components, in their order: (2, 2), (1, 1)
    /// and (1, 1) for 4:2:0. (0, 0) after the last one.
    pub sampling: [(u8, u8); 4],
    /// Whether the file is progressive.
    pub progressive: bool,
    /// How to turn the image to display it, from 1 to 8, as the EXIF data say. The decoding
    /// functions do not turn the pixels.
    pub orientation: Option<u8>,
}

/// Reads the description of a file.
pub fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    read::read_info(data)
}

/// Reads the metadata of a file. Damaged ones are left out.
pub fn read_metadata(data: &[u8]) -> Result<Metadata, Error> {
    read_metadata::read_metadata(data)
}

/// Decodes the image to RGBA samples of 8 bits. CMYK images are converted without a profile.
pub fn decode(data: &[u8]) -> Result<Image, Error> {
    read::decode(data, &Options::default())
}

/// Like [`decode`], with explicit limits, and like [`decode_rgba8`] for an image of `u8`.
pub fn decode_with_options<S: Sample>(data: &[u8], options: &Options) -> Result<Image<S>, Error> {
    read::decode(data, options)
}

/// Decodes the image to RGBA samples, in half the memory of [`decode`].
pub fn decode_rgba8(data: &[u8]) -> Result<Image<u8>, Error> {
    read::decode(data, &Options::default())
}

/// Decodes the image to its channels: gray, RGB or CMYK.
pub fn decode_samples(data: &[u8]) -> Result<Samples, Error> {
    read::decode_samples(data, &Options::default())
}

/// Like [`decode_samples`], with explicit limits.
pub fn decode_samples_with_options(data: &[u8], options: &Options) -> Result<Samples, Error> {
    read::decode_samples(data, options)
}
