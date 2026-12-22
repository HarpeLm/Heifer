//! Pure-Rust TIFF decoder and encoder for heifer.
//!
//! The decoder reads classic TIFF 6.0 and BigTIFF: uncompressed, PackBits, LZW and Deflate strips
//! and tiles, horizontal prediction, 1/2/4/8/16-bit grayscale and palette images, 8/16-bit RGB,
//! RGBA, CMYK and 4:4:4 YCbCr. The encoder writes classic TIFF in little- or big-endian byte
//! order with uncompressed, PackBits, LZW or Deflate strips.
//!
//! All code is safe Rust (`#![forbid(unsafe_code)]`), malformed files return an [`Error`], and
//! decoded images use [`heifer_core::Image`].

#![forbid(unsafe_code)]

mod compression;
mod decode;
mod encode;
mod error;
mod ifd;
mod tags;
mod writer;

pub use encode::{ByteOrder, EncodeOptions, encode, encode_pages};
pub use error::Error;
pub use heifer_core::{Image, Sample};
pub use tags::{Compression, Orientation, Photometric};

/// Limits applied before pixel buffers are allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Maximum number of pixels in a page.
    pub max_pixels: u64,
    /// Maximum memory used by the decoded image and its intermediate planes, in bytes.
    pub max_alloc: u64,
}

impl Options {
    /// Default limits: 268 million pixels and 2 GiB of working memory.
    pub const fn new() -> Self {
        Self {
            max_pixels: 1 << 28,
            max_alloc: 2 * 1024 * 1024 * 1024,
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::new()
    }
}

/// Metadata of a TIFF page, read without decoding pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bit depth of the decoded samples (8 or 16 for RGB/CMYK, the coded depth for grayscale).
    pub bit_depth: u8,
    /// Samples per pixel, including any alpha sample.
    pub samples_per_pixel: u8,
    /// Whether the page has an alpha sample.
    pub has_alpha: bool,
    /// How the samples map to colours.
    pub photometric: Photometric,
    /// How the samples are compressed.
    pub compression: Compression,
    /// Orientation tag of the page.
    pub orientation: Orientation,
    /// Number of pages in the file.
    pub page_count: usize,
}

/// Reads the metadata of the first page.
pub fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    read_info_with_options(data, &Options::default())
}

/// Like [`read_info`], with explicit limits.
pub fn read_info_with_options(data: &[u8], options: &Options) -> Result<ImageInfo, Error> {
    let tiff = ifd::Tiff::parse(data)?;
    let page = tiff.ifd(tiff.first_ifd)?;
    let layout = decode::parse_layout(&tiff, &page, options)?;
    let page_count = tiff.page_count()?;
    Ok(ImageInfo {
        width: layout.width,
        height: layout.height,
        bit_depth: layout.output_bits,
        samples_per_pixel: layout.spp,
        has_alpha: layout.has_alpha,
        photometric: layout.photometric,
        compression: layout.compression,
        orientation: layout.orientation,
        page_count,
    })
}

/// Decodes the first page to 16-bit RGBA samples, preserving 8-bit data as 8-bit depth.
pub fn decode(data: &[u8]) -> Result<Image, Error> {
    decode::decode(data, &Options::default())
}

/// Like [`decode`], with explicit limits.
pub fn decode_with_options(data: &[u8], options: &Options) -> Result<Image, Error> {
    decode::decode(data, options)
}

/// Decodes the first page to 8-bit RGBA samples.
pub fn decode_rgba8(data: &[u8]) -> Result<Image<u8>, Error> {
    decode_rgba8_with_options(data, &Options::default())
}

/// Like [`decode_rgba8`], with explicit limits.
pub fn decode_rgba8_with_options(data: &[u8], options: &Options) -> Result<Image<u8>, Error> {
    Ok(to_rgba8(decode::decode(data, options)?))
}

/// The number of pages (IFDs) in the file.
pub fn page_count(data: &[u8]) -> Result<usize, Error> {
    ifd::Tiff::parse(data)?.page_count()
}

/// Decodes one page, counting from zero.
pub fn decode_page(data: &[u8], page: usize) -> Result<Image, Error> {
    decode_page_with_options(data, page, &Options::default())
}

/// Like [`decode_page`], with explicit limits.
pub fn decode_page_with_options(
    data: &[u8],
    page: usize,
    options: &Options,
) -> Result<Image, Error> {
    decode::decode_page(data, page, options)
}

/// Decodes every page of a multi-page TIFF.
pub fn decode_all(data: &[u8]) -> Result<Vec<Image>, Error> {
    decode_all_with_options(data, &Options::default())
}

/// Like [`decode_all`], with explicit limits shared by the decoded pages.
pub fn decode_all_with_options(data: &[u8], options: &Options) -> Result<Vec<Image>, Error> {
    decode::decode_all(data, options)
}

fn to_rgba8(image: Image) -> Image<u8> {
    let width = image.width;
    let height = image.height;
    let has_alpha = image.has_alpha;
    let data = image.to_rgba8();
    Image::new(width, height, 8, has_alpha, data)
}

/// Applies a TIFF [`Orientation`] to a decoded image, returning the displayed image.
///
/// Orientations 5 to 8 swap width and height. This function never panics: an image whose data
/// length does not match its dimensions is returned unchanged.
pub fn orient<S: Sample>(image: &Image<S>, orientation: Orientation) -> Image<S> {
    let width = image.width;
    let height = image.height;
    let (out_width, out_height) = match orientation {
        Orientation::LeftTop
        | Orientation::RightTop
        | Orientation::RightBottom
        | Orientation::LeftBottom => (height, width),
        _ => (width, height),
    };
    let Some(source_pixels) = pixel_count(width, height) else {
        return image.clone();
    };
    let Some(source_len) = source_pixels.checked_mul(4) else {
        return image.clone();
    };
    if image.data.len() != source_len {
        return image.clone();
    }
    let Some(out_pixels) = pixel_count(out_width, out_height) else {
        return image.clone();
    };
    let Some(out_len) = out_pixels.checked_mul(4) else {
        return image.clone();
    };
    if out_len == 0 {
        return image.clone();
    }
    let width_usize = width as usize;
    let out_width_usize = out_width as usize;
    let mut data = vec![S::default(); out_len];
    for y in 0..out_height {
        for x in 0..out_width {
            let (sx, sy) = match orientation {
                Orientation::TopLeft | Orientation::Other(_) => (x, y),
                Orientation::TopRight => (width - 1 - x, y),
                Orientation::BottomRight => (width - 1 - x, height - 1 - y),
                Orientation::BottomLeft => (x, height - 1 - y),
                Orientation::LeftTop => (y, x),
                Orientation::RightTop => (y, height - 1 - x),
                Orientation::RightBottom => (width - 1 - y, height - 1 - x),
                Orientation::LeftBottom => (width - 1 - y, x),
            };
            let source = (sy as usize * width_usize + sx as usize) * 4;
            let destination = (y as usize * out_width_usize + x as usize) * 4;
            let Some(source_slice) = image.data.get(source..source + 4) else {
                return image.clone();
            };
            let Some(destination_slice) = data.get_mut(destination..destination + 4) else {
                return image.clone();
            };
            destination_slice.copy_from_slice(source_slice);
        }
    }
    Image::new(
        out_width,
        out_height,
        image.bit_depth,
        image.has_alpha,
        data,
    )
}

fn pixel_count(width: u32, height: u32) -> Option<usize> {
    let width = usize::try_from(width).ok()?;
    let height = usize::try_from(height).ok()?;
    width.checked_mul(height)
}
