//! Reads TIFF files into the types of the HEIF functions.
//!
//! The EXIF orientation is left to the caller, as for WebP.

use std::io::{Cursor, Read, Seek, SeekFrom};

use heifer_isobmff::FourCC;
use heifer_tiff::{Decoder, Photometric, Region};

use crate::format::{is_tiff, peek};
use crate::heif::{DERIVED_PIXEL_MULTIPLIER, OutputColor, convert_icc};
use crate::{
    Error, FileKind, Image, ImageInfo, Metadata, Options, PreviewOptions, Sample, icc, preview,
};

impl From<heifer_tiff::Error> for Error {
    fn from(e: heifer_tiff::Error) -> Self {
        use heifer_tiff::Error as E;
        match e {
            E::Limits => Self::Invalid("image exceeds size limit"),
            E::UnsupportedBigTiff
            | E::UnsupportedCompression(_)
            | E::UnsupportedPhotometric(_)
            | E::UnsupportedBitsPerSample(_)
            | E::UnsupportedSamplesPerPixel(_)
            | E::UnsupportedPlanarConfiguration(_)
            | E::UnsupportedFillOrder(_)
            | E::UnsupportedPredictor(_)
            | E::UnsupportedSampleFormat(_)
            | E::UnsupportedSubSampling(..) => Self::Unsupported(format!("TIFF: {e}")),
            e => Self::Tiff(e),
        }
    }
}

/// The whole file if it is a TIFF one.
// shortcut: also read whole for its size and metadata, until `heifer_tiff::Decoder` takes readers
// that are not `Send`, which the functions of this crate accept.
pub(crate) fn read<R: Read + Seek>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    if !is_tiff(&peek(reader)?) {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn limits<S: Sample>(options: &Options) -> Result<heifer_tiff::Options, Error> {
    let mut limits = heifer_tiff::Options::new();
    limits.max_pixels = match options.max_pixels_for::<S>() {
        0 => return Err(Error::Invalid("image exceeds size limit")),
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
fn usable(icc: Option<Vec<u8>>, photometric: Photometric) -> Option<Vec<u8>> {
    use Photometric::{BlackIsZero, WhiteIsZero};
    let gray = matches!(photometric, WhiteIsZero | BlackIsZero);
    icc.filter(|icc| is_for_pixels(icc, gray))
}

/// Whether the colour space of a profile is the one of RGB pixels, or of gray ones.
pub(crate) fn is_for_pixels(icc: &[u8], gray: bool) -> bool {
    match icc.get(16..20) {
        Some(b"RGB ") => true,
        Some(b"GRAY") => gray,
        _ => false,
    }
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
pub(crate) fn decode<S: Sample>(
    bytes: &[u8],
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    convert(decode_coded(bytes, options)?, options, color, || {
        Ok(read_metadata(bytes)?.icc_profile)
    })
}

fn decode_coded<S: Sample>(bytes: &[u8], options: &Options) -> Result<Image<S>, Error> {
    let limits = limits::<S>(options)?;
    Ok(deepen(heifer_tiff::decode_page_with_options(
        bytes, 0, &limits,
    )?))
}

fn convert<S: Sample>(
    mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
    icc: impl FnOnce() -> Result<Option<Vec<u8>>, Error>,
) -> Result<Image<S>, Error> {
    if matches!(color, OutputColor::Coded) {
        return Ok(image);
    }
    if let Some(icc) = icc()? {
        return convert_icc(&icc, image, options, color);
    }
    // Without a profile, the pixels are taken as sRGB ones.
    match color {
        OutputColor::Coded => {}
        OutputColor::Space(target) => icc::from_primaries_to(&mut image, 1, 13, None, target)?,
        OutputColor::Profile(output, bpc) => {
            icc::from_primaries_to_output_profile(&mut image, 1, 13, None, output, bpc)?;
        }
    }
    Ok(image)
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
            Ok(usable(decoder.metadata()?.icc, photometric))
        })?);
    }
    Ok(images)
}

pub(crate) fn decode_preview(bytes: &[u8], options: &PreviewOptions) -> Result<Image<u8>, Error> {
    let image = preview::shrink(decode_coded(bytes, &options.decode)?, options);
    let color = match options.to_srgb {
        true => OutputColor::SRGB,
        false => OutputColor::Coded,
    };
    convert(image, &options.decode, color, || {
        Ok(read_metadata(bytes)?.icc_profile)
    })
}

/// Describes a page without limits: nothing is decoded.
fn describe(bytes: &[u8]) -> Result<heifer_tiff::ImageInfo, Error> {
    let mut limits = heifer_tiff::Options::new();
    (limits.max_pixels, limits.max_alloc) = (u64::MAX, u64::MAX);
    Ok(heifer_tiff::read_info_with_options(bytes, &limits)?)
}

pub(crate) fn read_info(bytes: &[u8]) -> Result<ImageInfo, Error> {
    let info = describe(bytes)?;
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

pub(crate) fn read_metadata(bytes: &[u8]) -> Result<Metadata, Error> {
    let metadata = heifer_tiff::read_metadata(bytes)?;
    // Pixels that are not supported are no reason to hide the rest.
    let photometric = metadata.icc.as_ref().and_then(|_| describe(bytes).ok());
    let photometric = photometric.map(|info| info.photometric);
    Ok(Metadata {
        exif: metadata.exif,
        xmp: metadata.xmp,
        icc_profile: photometric.and_then(|photometric| usable(metadata.icc, photometric)),
        ..Metadata::default()
    })
}
