//! Pure-Rust TIFF decoder and encoder for heifer.
//!
//! The decoder reads classic TIFF 6.0 and BigTIFF, in strips and tiles: uncompressed, PackBits,
//! LZW, Deflate, Zstandard, LZMA, WebP, CCITT fax and JPEG data, integer samples of 1 to 64 bits
//! and floating-point ones, as gray, palette, RGB, CMYK, CIELab or YCbCr, with any number of other
//! channels. The encoder writes classic TIFF and BigTIFF, in strips and tiles: uncompressed,
//! PackBits, LZW or Deflate data of gray or RGB samples of any of these types, JPEG, and CCITT fax.
//!
//! [`decode`] and [`decode_rgba8`] give RGBA images; [`decode_samples`] keeps the channels and the
//! sample type of the file. [`Decoder`] and [`Encoder`] read and write images piece by piece, for
//! files that are larger than the memory.
//!
//! All code is safe Rust (`#![forbid(unsafe_code)]`), malformed files return an [`Error`], and
//! decoded images use [`heifer_core::Image`].

#![forbid(unsafe_code)]

use std::io::{Read, Seek};

mod compression;
mod decode;
mod deflate;
mod encode;
mod error;
mod fax;
mod ifd;
mod jpeg;
mod jpeg_encode;
mod lzma;
mod lzw;
mod metadata;
mod old_jpeg;
mod parallel;
mod samples;
mod source;
mod tags;
mod writer;
mod zstd;

use decode::{Area, Layout};
use source::Stream;

pub use encode::{ByteOrder, EncodeOptions, Encoder, encode, encode_pages, encode_samples};
pub use error::Error;
pub use heifer_core::{Image, Sample};
pub use metadata::{Metadata, Resolution, ResolutionUnit};
pub use samples::{SampleData, Samples};
pub use tags::{Compression, Orientation, Photometric};

/// Limits of the decoding functions, applied before pixel buffers are allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Maximum number of pixels in a page.
    pub max_pixels: u64,
    /// Maximum memory used by the decoded image and its intermediate planes, in bytes.
    pub max_alloc: u64,
    /// Threads to use at most; 0 uses every core. The pixels do not depend on it.
    pub max_threads: usize,
}

impl Options {
    /// Default limits: 268 million pixels and 2 GiB of working memory, on every core.
    pub const fn new() -> Self {
        Self {
            max_pixels: 1 << 28,
            max_alloc: 2 * 1024 * 1024 * 1024,
            max_threads: 0,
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
    /// Bit depth of the image [`decode`] gives: the depth of the file, but 8 for a palette and 16
    /// for floating-point samples and integers of more than 16 bits.
    pub bit_depth: u8,
    /// Whether the samples are floating-point ones: [`decode_samples`] keeps their range.
    pub is_float: bool,
    /// Whether the samples are signed integers.
    pub is_signed: bool,
    /// Samples per pixel, including alpha and any other extra sample.
    pub samples_per_pixel: u16,
    /// Whether the page has an alpha sample.
    pub has_alpha: bool,
    /// How the samples map to colours.
    pub photometric: Photometric,
    /// How the samples are compressed.
    pub compression: Compression,
    /// Orientation tag of the page.
    pub orientation: Orientation,
    /// Number of pages in the file, or of those before a damaged link between them.
    pub page_count: usize,
}

/// Reads the metadata of the first page.
pub fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    read_info_with_options(data, &Options::default())
}

/// Like [`read_info`], with explicit limits.
pub fn read_info_with_options(data: &[u8], options: &Options) -> Result<ImageInfo, Error> {
    let tiff = ifd::Tiff::parse(&data)?;
    let layout = Layout::parse(&tiff, &tiff.ifd(tiff.first_ifd)?)?;
    layout.check_limits(options, layout.whole())?;
    Ok(describe(&layout, readable_pages(&tiff).len()))
}

/// The offsets of the pages before a damaged link, which is no reason to refuse them.
fn readable_pages(tiff: &ifd::Tiff<'_>) -> Vec<u64> {
    let mut pages: Vec<_> = tiff.pages().map_while(Result::ok).collect();
    if pages.is_empty() {
        pages.push(tiff.first_ifd);
    }
    pages
}

fn describe(layout: &Layout, page_count: usize) -> ImageInfo {
    ImageInfo {
        width: layout.width,
        height: layout.height,
        bit_depth: layout.output_bits,
        is_float: layout.float,
        is_signed: layout.signed,
        samples_per_pixel: layout.samples_per_pixel,
        has_alpha: layout.alpha.is_some(),
        photometric: layout.photometric,
        compression: layout.compression,
        orientation: layout.orientation,
        page_count,
    }
}

/// Reads the metadata of the first page: colour profile, XMP, EXIF, orientation, resolution and
/// texts.
pub fn read_metadata(data: &[u8]) -> Result<Metadata, Error> {
    let tiff = ifd::Tiff::parse(&data)?;
    metadata::read(&tiff, &tiff.ifd(tiff.first_ifd)?)
}

/// Like [`read_metadata`], for one page, counting from zero.
pub fn read_page_metadata(data: &[u8], page: usize) -> Result<Metadata, Error> {
    let tiff = ifd::Tiff::parse(&data)?;
    metadata::read(&tiff, &tiff.page(page)?)
}

/// Decodes the first page to RGBA samples at the depth of the file, or at 16 bits if it has more.
/// Alpha is straight: colours that the file stores multiplied by it are divided.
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
    decode::decode(data, options)
}

/// Decodes the first page to the channels and the sample type of the file.
pub fn decode_samples(data: &[u8]) -> Result<Samples, Error> {
    decode_samples_with_options(data, &Options::default())
}

/// Like [`decode_samples`], with explicit limits.
pub fn decode_samples_with_options(data: &[u8], options: &Options) -> Result<Samples, Error> {
    decode::decode_samples(data, options)
}

/// The number of pages (IFDs) in the file.
pub fn page_count(data: &[u8]) -> Result<usize, Error> {
    let tiff = ifd::Tiff::parse(&data)?;
    tiff.pages()
        .try_fold(0, |count, page| page.map(|_| count + 1))
}

/// Decodes one page, counting from zero.
pub fn decode_page(data: &[u8], page: usize) -> Result<Image, Error> {
    decode_page_with_options(data, page, &Options::default())
}

/// Like [`decode_page`], with explicit limits, and like [`decode_rgba8`] for an image of `u8`.
pub fn decode_page_with_options<S: Sample>(
    data: &[u8],
    page: usize,
    options: &Options,
) -> Result<Image<S>, Error> {
    decode::decode_page(data, page, options)
}

/// A rectangle of a page, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// Decodes parts of the pages of a file, and reads only the strips or tiles they need: neither the
/// file nor its images have to fit in memory. For a file in memory, use [`std::io::Cursor`].
///
/// Compressed strips and tiles are read whole, and decoded from their start: those that a region
/// touches have to fit in memory. A page may be a single strip: see
/// [`chunk_size`](Self::chunk_size).
///
/// ```
/// # let samples = heifer_tiff::SampleData::U8(vec![7; 100 * 80]);
/// # let samples = heifer_tiff::Samples::new(100, 80, 1, samples);
/// # let options = heifer_tiff::EncodeOptions::default();
/// # let file = heifer_tiff::encode_samples(&samples, &options)?;
/// # let file = std::io::Cursor::new(file);
/// use heifer_tiff::{Decoder, Region};
///
/// // `file` is a `std::fs::File`, for example.
/// let decoder = Decoder::new(file)?;
/// let (width, height) = (decoder.info().width, decoder.info().height);
/// // One row of tiles, or one strip, at a time.
/// let (_, rows) = decoder.chunk_size();
/// for y in (0..height).step_by(rows as usize) {
///     let height = rows.min(height - y);
///     let part = decoder.decode_samples(Region { x: 0, y, width, height })?;
/// }
/// # Ok::<(), heifer_tiff::Error>(())
/// ```
pub struct Decoder<R> {
    source: Stream<R>,
    options: Options,
    /// The offsets of the pages.
    pages: Vec<u64>,
    page: ifd::Ifd,
    layout: Layout,
    info: ImageInfo,
}

impl<R: Read + Seek + Send> Decoder<R> {
    /// Opens the first page.
    pub fn new(reader: R) -> Result<Self, Error> {
        Self::with_options(reader, &Options::default())
    }

    /// Like [`new`](Self::new), with explicit limits for each part that is decoded.
    pub fn with_options(reader: R, options: &Options) -> Result<Self, Error> {
        let source = Stream::new(reader)?;
        let tiff = ifd::Tiff::parse(&source)?;
        let page = tiff.ifd(tiff.first_ifd)?;
        let layout = Layout::parse_streamed(&tiff, &page)?;
        let pages = readable_pages(&tiff);
        let info = describe(&layout, pages.len());
        Ok(Self {
            source,
            options: *options,
            pages,
            page,
            layout,
            info,
        })
    }

    /// Goes to another page, counting from zero.
    pub fn set_page(&mut self, page: usize) -> Result<(), Error> {
        let offset = self.pages.get(page);
        let offset = offset.ok_or(Error::Corrupt("page index out of range"))?;
        let tiff = ifd::Tiff::parse(&self.source)?;
        let page = tiff.ifd(*offset)?;
        let layout = Layout::parse_streamed(&tiff, &page)?;
        self.info = describe(&layout, self.info.page_count);
        (self.page, self.layout) = (page, layout);
        Ok(())
    }

    /// Describes the page.
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    /// Reads the metadata of the page.
    pub fn metadata(&self) -> Result<Metadata, Error> {
        metadata::read(&ifd::Tiff::parse(&self.source)?, &self.page)
    }

    /// The width and height of the tiles, or of the strips. A region that starts and ends on
    /// multiples of them is the fastest: any other one decodes more pixels than it gives.
    pub fn chunk_size(&self) -> (u32, u32) {
        let (width, height) = self.layout.chunk_size();
        (width as u32, height as u32)
    }

    /// Decodes a region to RGBA, like [`decode`] or [`decode_rgba8`].
    pub fn decode<S: Sample>(&self, region: Region) -> Result<Image<S>, Error> {
        let tiff = ifd::Tiff::parse(&self.source)?;
        self.layout.image(&tiff, &self.options, self.area(region)?)
    }

    /// Decodes a region to the channels and the sample type of the file, like
    /// [`decode_samples`].
    pub fn decode_samples(&self, region: Region) -> Result<Samples, Error> {
        let tiff = ifd::Tiff::parse(&self.source)?;
        self.layout
            .samples(&tiff, &self.options, self.area(region)?)
    }

    fn area(&self, region: Region) -> Result<Area, Error> {
        let inside = |start: u32, length: u32, size: u32| {
            length > 0 && start.checked_add(length).is_some_and(|end| end <= size)
        };
        if !inside(region.x, region.width, self.info.width)
            || !inside(region.y, region.height, self.info.height)
        {
            return Err(Error::InvalidRegion);
        }
        Ok(Area {
            x: region.x as usize,
            y: region.y as usize,
            width: region.width as usize,
            height: region.height as usize,
        })
    }
}

/// Decodes every page of a multi-page TIFF.
pub fn decode_all(data: &[u8]) -> Result<Vec<Image>, Error> {
    decode_all_with_options(data, &Options::default())
}

/// Like [`decode_all`], with explicit limits shared by the decoded pages.
pub fn decode_all_with_options(data: &[u8], options: &Options) -> Result<Vec<Image>, Error> {
    decode::decode_all(data, options)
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
