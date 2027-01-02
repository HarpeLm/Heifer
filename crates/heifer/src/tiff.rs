//! Reads TIFF files into the types of the HEIF functions.
//!
//! The EXIF orientation is left to the caller, as for WebP.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

#[cfg(any(feature = "color", feature = "metadata"))]
use heifer_tiff::Photometric;
use heifer_tiff::{Decoder, Region};

#[cfg(any(feature = "color", feature = "metadata"))]
use crate::Metadata;
#[cfg(feature = "color")]
use crate::color;
#[cfg(feature = "color")]
use crate::format::convert_icc;
#[cfg(any(feature = "color", feature = "metadata"))]
use crate::format::is_for_pixels;
use crate::format::{self, DERIVED_PIXEL_MULTIPLIER, FourCC, OutputColor, is_tiff, shrink_preview};
use crate::{Error, FileKind, Image, ImageInfo, Options, PreviewOptions, ReadError, Sample};

/// The file if it is a TIFF one. Its size and metadata are found without reading all of it.
pub(crate) fn read<R: Read + Seek>(reader: &mut R) -> io::Result<Option<File<'_, R>>> {
    let known = is_tiff(&format::peek(reader)?);
    Ok(known.then(|| File(RefCell::new(reader))))
}

/// A TIFF file: its bytes, or a [`File`].
pub(crate) trait Source {
    /// Reading may fail too if the file is not in memory.
    type Error: From<Error>;

    fn whole(&self) -> Result<Cow<'_, [u8]>, Self::Error>;

    /// What `parse` gives for the first page, if parts of the file are enough to know it. If not,
    /// whatever the reason, the caller takes the whole file, which also gives the error to report.
    fn read_parts<T>(&self, _parse: impl Fn(&Decoder<Parts<'_>>) -> Option<T>) -> Option<T> {
        None
    }
}

impl Source for [u8] {
    type Error = Error;

    fn whole(&self) -> Result<Cow<'_, [u8]>, Error> {
        Ok(Cow::Borrowed(self))
    }
}

/// A TIFF file that is read when it is needed.
pub(crate) struct File<'a, R>(RefCell<&'a mut R>);

/// An error of a [`File`], which becomes the one it has inside in the functions about readers.
#[derive(Debug)]
pub(crate) struct FileError(ReadError);

impl From<Error> for FileError {
    fn from(error: Error) -> Self {
        Self(error.into())
    }
}

impl From<FileError> for ReadError {
    fn from(error: FileError) -> Self {
        error.0
    }
}

impl<R: Read + Seek> Source for File<'_, R> {
    type Error = FileError;

    fn whole(&self) -> Result<Cow<'_, [u8]>, FileError> {
        let bytes = format::read_all(*self.0.borrow_mut());
        Ok(Cow::Owned(bytes.map_err(|error| FileError(error.into()))?))
    }

    /// `Decoder` wants a reader that is `Send`, which the functions of this crate do not ask for.
    /// So it gets the parts read until now, and starts again each time that one is missing.
    fn read_parts<T>(&self, parse: impl Fn(&Decoder<Parts<'_>>) -> Option<T>) -> Option<T> {
        let reader = &mut **self.0.borrow_mut();
        let size = reader.seek(SeekFrom::End(0)).ok()?;
        if size < SMALL_FILE {
            return None;
        }
        let mut read = BTreeMap::new();
        // Bytes that were read, each time that the decoder starts: with many pages, reading the
        // whole file is less work.
        let (mut total, mut work) = (0, 0);
        loop {
            let mut missing = None;
            let parts = Parts {
                read: &read,
                missing: &mut missing,
                size,
                position: 0,
            };
            let result = Decoder::new(parts).ok().and_then(|decoder| parse(&decoder));
            // The decoder takes some values that it cannot read as absent ones.
            let Some(at) = missing else {
                // Where reading the whole file leaves the reader.
                reader.seek(SeekFrom::End(0)).ok()?;
                return result;
            };
            let (start, part) = read_part(reader, &read, at, size)?;
            total += part.len() as u64;
            work += total;
            if work > size {
                return None;
            }
            read.insert(start, part);
        }
    }
}

/// Smaller files are read whole.
const SMALL_FILE: u64 = 64 << 10;

/// Size and alignment of the smallest parts.
const PART: u64 = 4 << 10;

/// Reads the part of a file with the byte `at`, which is not in those that were `read`.
fn read_part<R: Read + Seek>(
    reader: &mut R,
    read: &BTreeMap<u64, Vec<u8>>,
    at: u64,
    size: u64,
) -> Option<(u64, Vec<u8>)> {
    let start = at - at % PART;
    // Twice as much as just before, so that a large profile takes few parts.
    let previous = read.range(..start).next_back();
    let length = previous
        .map(|(&other, bytes)| (other + bytes.len() as u64, bytes.len() as u64 * 2))
        .filter(|&(end, _)| end == start)
        .map_or(PART, |(_, length)| length);
    let next = read.range(start..).next().map_or(size, |(&next, _)| next);
    let length = length.min(next - start);
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    reader.take(length).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == length).then_some((start, bytes))
}

/// A reader of the parts of a file that are in memory.
pub(crate) struct Parts<'a> {
    /// Each part, after its offset in the file.
    read: &'a BTreeMap<u64, Vec<u8>>,
    /// The first byte that was needed and is in none of them.
    missing: &'a mut Option<u64>,
    size: u64,
    position: u64,
}

impl Read for Parts<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.size || buffer.is_empty() {
            return Ok(0);
        }
        let part = self.read.range(..=self.position).next_back();
        let bytes = part.and_then(|(start, part)| part.get((self.position - start) as usize..));
        match bytes {
            Some(mut bytes) if !bytes.is_empty() => {
                let length = bytes.read(buffer)?;
                self.position += length as u64;
                Ok(length)
            }
            _ => {
                self.missing.get_or_insert(self.position);
                Err(io::ErrorKind::WouldBlock.into())
            }
        }
    }
}

impl Seek for Parts<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let position = match to {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::End(offset) => self.size.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

fn limits<S: Sample>(options: &Options) -> Result<heifer_tiff::Options, Error> {
    let mut limits = heifer_tiff::Options::new();
    limits.max_pixels = match options.max_pixels_for::<S>() {
        0 => return Err(Error::LimitExceeded("image exceeds size limit")),
        max => max,
    };
    limits.max_alloc = match options.max_memory_bytes {
        // Room for the image and its strips, as large as itself if there is a single one; or for a
        // tile, which may be larger than a small image.
        0 => limits.max_pixels.saturating_mul(24).max(64 << 20),
        max => max,
    };
    limits.max_threads = options.threads();
    Ok(limits)
}

/// The profile, if it is one for the decoded pixels: those of CMYK and CIELab files are RGB.
#[cfg(any(feature = "color", feature = "metadata"))]
fn usable(icc: Option<Vec<u8>>, photometric: Photometric) -> Option<Vec<u8>> {
    use Photometric::{BlackIsZero, WhiteIsZero};
    let gray = matches!(photometric, WhiteIsZero | BlackIsZero);
    icc.filter(|icc| is_for_pixels(icc, gray))
}

/// At least 8 bits per sample, as [`read_info`] says.
fn deepen<S: Sample>(mut image: Image<S>) -> Image<S> {
    if image.bit_depth < 8 {
        let max = (1u16 << image.bit_depth) - 1;
        for sample in &mut image.data {
            *sample = S::from_u16((sample.to_u16() * 255 + max / 2) / max);
        }
        image.bit_depth = 8;
    }
    image
}

/// The first page.
pub(crate) fn decode<S: Sample, F: Source + ?Sized>(
    file: &F,
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, F::Error> {
    let bytes = &*file.whole()?;
    let image = decode_coded(bytes, options)?;
    Ok(convert(image, options, color, || {
        #[cfg(any(feature = "color", feature = "metadata"))]
        {
            Ok(read_metadata(bytes)?.icc_profile)
        }
        #[cfg(not(any(feature = "color", feature = "metadata")))]
        {
            Ok(None)
        }
    })?)
}

fn decode_coded<S: Sample>(bytes: &[u8], options: &Options) -> Result<Image<S>, Error> {
    let limits = limits::<S>(options)?;
    Ok(deepen(heifer_tiff::decode_page_with_options(
        bytes, 0, &limits,
    )?))
}

fn convert<S: Sample>(
    #[cfg_attr(not(feature = "color"), allow(unused_mut))] mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
    icc: impl FnOnce() -> Result<Option<Vec<u8>>, Error>,
) -> Result<Image<S>, Error> {
    if matches!(color, OutputColor::Coded) {
        return Ok(image);
    }
    #[cfg(not(feature = "color"))]
    {
        let _ = (options, icc, &mut image);
        Err(format::no_color())
    }
    #[cfg(feature = "color")]
    {
        if let Some(icc) = icc()? {
            return convert_icc(&icc, image, options, color);
        }
        // Without a profile, the pixels are taken as sRGB ones.
        match color {
            OutputColor::Coded => {}
            OutputColor::Space(target) => {
                color::from_primaries_to(&mut image, 1, 13, None, target)?
            }
            OutputColor::Profile(output, bpc) => {
                color::from_primaries_to_output_profile(&mut image, 1, 13, None, output, bpc)?;
            }
        }
        Ok(image)
    }
}

/// Every page.
pub(crate) fn decode_all<S: Sample>(
    bytes: &[u8],
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Vec<Image<S>>, Error> {
    let limits = limits::<S>(options)?;
    let mut decoder = Decoder::with_options(Cursor::new(bytes), &limits)?;
    // All images are held at once.
    let mut left = limits.max_pixels.saturating_mul(DERIVED_PIXEL_MULTIPLIER);
    let mut images = Vec::new();
    // An error if a link between pages is damaged, rather than fewer images.
    for page in 0..heifer_tiff::page_count(bytes)? {
        decoder.set_page(page)?;
        let info = decoder.info();
        let (width, height, photometric) = (info.width, info.height, info.photometric);
        left = left
            .checked_sub(u64::from(width) * u64::from(height))
            .ok_or(Error::Invalid("images too large to decode together"))?;
        let whole = Region {
            x: 0,
            y: 0,
            width,
            height,
        };
        let image = deepen(decoder.decode(whole)?);
        images.push(convert(image, options, color, || {
            #[cfg(any(feature = "color", feature = "metadata"))]
            {
                Ok(usable(decoder.metadata()?.icc, photometric))
            }
            #[cfg(not(any(feature = "color", feature = "metadata")))]
            {
                let _ = (&decoder, photometric);
                Ok(None)
            }
        })?);
    }
    Ok(images)
}

pub(crate) fn decode_preview<F: Source + ?Sized>(
    file: &F,
    options: &PreviewOptions,
) -> Result<Image<u8>, F::Error> {
    let bytes = &*file.whole()?;
    let image = shrink_preview(decode_coded(bytes, &options.decode)?, options);
    let color = match options.to_srgb {
        true => OutputColor::SRGB,
        false => OutputColor::Coded,
    };
    Ok(convert(image, &options.decode, color, || {
        #[cfg(any(feature = "color", feature = "metadata"))]
        {
            Ok(read_metadata(bytes)?.icc_profile)
        }
        #[cfg(not(any(feature = "color", feature = "metadata")))]
        {
            Ok(None)
        }
    })?)
}

/// Describes a page without limits: nothing is decoded.
fn describe(bytes: &[u8]) -> Result<heifer_tiff::ImageInfo, Error> {
    let mut limits = heifer_tiff::Options::new();
    (limits.max_pixels, limits.max_alloc) = (u64::MAX, u64::MAX);
    Ok(heifer_tiff::read_info_with_options(bytes, &limits)?)
}

/// What [`describe`] gives for the page of a decoder, or `None` if it may refuse it: an image that
/// is too large for the address space is an error for it, and not for the decoder.
fn describe_page(decoder: &Decoder<Parts<'_>>) -> Option<heifer_tiff::ImageInfo> {
    let info = decoder.info();
    let (width, height) = decoder.chunk_size();
    let pixels = u64::from(info.width) * u64::from(info.height);
    // More than the image and the buffers of a strip or tile need for each sample.
    let bytes = pixels
        .checked_add(u64::from(width) * u64::from(height))?
        .checked_mul(64 * u64::from(info.samples_per_pixel))?;
    isize::try_from(bytes).ok()?;
    Some(info.clone())
}

pub(crate) fn read_info<F: Source + ?Sized>(file: &F) -> Result<ImageInfo, F::Error> {
    let info = match file.read_parts(describe_page) {
        Some(info) => info,
        None => describe(&file.whole()?)?,
    };
    Ok(ImageInfo {
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth.max(8),
        has_alpha: info.has_alpha,
        kind: FileKind::Tiff,
        major_brand: FourCC(*b"TIFF"),
        item_type: FourCC(*b"TIFF"),
        has_primary_image: true,
        has_sequence: false,
    })
}

#[cfg(any(feature = "color", feature = "metadata"))]
pub(crate) fn read_metadata<F: Source + ?Sized>(file: &F) -> Result<Metadata, F::Error> {
    let parts = file.read_parts(|decoder| {
        let info = describe_page(decoder)?;
        Some((decoder.metadata().ok()?, Some(info.photometric)))
    });
    let (metadata, photometric) = match parts {
        Some(read) => read,
        None => {
            let bytes = file.whole()?;
            let metadata = heifer_tiff::read_metadata(&bytes).map_err(Error::from)?;
            // Pixels that are not supported are no reason to hide the rest.
            let info = metadata.icc.as_ref().and_then(|_| describe(&bytes).ok());
            (metadata, info.map(|info| info.photometric))
        }
    };
    Ok(Metadata {
        exif: metadata.exif,
        xmp: metadata.xmp,
        icc_profile: photometric.and_then(|photometric| usable(metadata.icc, photometric)),
        ..Metadata::default()
    })
}
