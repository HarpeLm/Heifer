//! Files that are not HEIF: recognised by any build, read with the feature of their format.

use std::io::{Read, Seek, SeekFrom};

use heifer_isobmff::HeifFile;

use crate::Error;

pub(crate) fn is_webp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

/// Classic TIFF or BigTIFF, in either byte order.
pub(crate) fn is_tiff(bytes: &[u8]) -> bool {
    matches!(
        bytes.first_chunk(),
        Some(b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+")
    )
}

pub(crate) fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// Why a file that is not HEIF is refused, by the functions that do not read its format.
pub(crate) fn refused(bytes: &[u8]) -> Option<&'static str> {
    if is_webp(bytes) {
        Some(if cfg!(feature = "webp") {
            "this function reads HEIF items, which WebP files do not have"
        } else {
            "WebP decoding requires the `webp` feature"
        })
    } else if is_tiff(bytes) {
        Some(if cfg!(feature = "tiff") {
            "this function reads HEIF items, which TIFF files do not have"
        } else {
            "TIFF decoding requires the `tiff` feature"
        })
    } else if is_png(bytes) {
        Some(if cfg!(feature = "png") {
            "this function reads HEIF items, which PNG files do not have"
        } else {
            "PNG decoding requires the `png` feature"
        })
    } else {
        None
    }
}

/// An error for a file that is not HEIF, clearer than what parsing it as HEIF gives.
pub(crate) fn refuse(bytes: &[u8]) -> Result<(), Error> {
    match refused(bytes) {
        Some(why) => Err(Error::Unsupported(why.into())),
        None => Ok(()),
    }
}

/// Parses a HEIF file, for the functions that read no other format.
pub(crate) fn heif(bytes: &[u8]) -> Result<HeifFile<'_>, Error> {
    refuse(bytes)?;
    match HeifFile::parse(bytes) {
        Ok(file) => Ok(file),
        Err(heifer_isobmff::Error::MissingBox(box_type)) if box_type.0 == *b"meta" => {
            if crate::sequence::has_sequence_track(bytes) {
                return Err(Error::Unsupported(
                    "file holds only an image sequence without a still primary image; \
                     use decode_sequence or decode_sequence_frame"
                        .into(),
                ));
            }
            Err(heifer_isobmff::Error::MissingBox(box_type).into())
        }
        Err(err) => Err(err.into()),
    }
}

/// The first bytes of a file, enough to recognise its format.
pub(crate) fn peek<R: Read + Seek>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(12);
    reader.seek(SeekFrom::Start(0))?;
    reader.by_ref().take(12).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The whole file if `is_format` recognises its first bytes.
#[cfg(feature = "png")]
pub(crate) fn read_whole<R: Read + Seek>(
    reader: &mut R,
    is_format: fn(&[u8]) -> bool,
) -> std::io::Result<Option<Vec<u8>>> {
    if !is_format(&peek(reader)?) {
        return Ok(None);
    }
    read_all(reader).map(Some)
}

/// The whole file.
#[cfg(any(feature = "tiff", feature = "png"))]
pub(crate) fn read_all<R: Read + Seek>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    reader.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Whether the colour space of a profile is the one of RGB pixels, or of gray ones.
#[cfg(any(
    feature = "tiff",
    feature = "png",
    feature = "tiff-encoder",
    feature = "png-encoder"
))]
pub(crate) fn is_for_pixels(icc: &[u8], gray: bool) -> bool {
    match icc.get(16..20) {
        Some(b"RGB ") => true,
        Some(b"GRAY") => gray,
        _ => false,
    }
}
