//! WebP files: recognised by any build, read with the `webp` feature.

use std::io::{Read, Seek, SeekFrom};

use heifer_isobmff::HeifFile;

use crate::Error;

#[cfg(feature = "webp")]
mod file;
#[cfg(feature = "webp")]
pub(crate) use file::*;

/// Why a WebP file is refused, by the functions that call [`refuse`].
pub(crate) const REFUSED: &str = if cfg!(feature = "webp") {
    "this function reads HEIF items, which WebP files do not have"
} else {
    "WebP decoding requires the `webp` feature"
};

pub(crate) fn is_webp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

/// An error for a WebP file, clearer than what parsing it as HEIF gives.
pub(crate) fn refuse(bytes: &[u8]) -> Result<(), Error> {
    if is_webp(bytes) {
        return Err(Error::Unsupported(REFUSED.into()));
    }
    Ok(())
}

/// Parses a HEIF file, for the functions that do not read WebP.
pub(crate) fn heif(bytes: &[u8]) -> Result<HeifFile<'_>, Error> {
    refuse(bytes)?;
    Ok(HeifFile::parse(bytes)?)
}

/// The first bytes of a file, enough to recognise WebP.
pub(crate) fn peek<R: Read + Seek>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(12);
    reader.seek(SeekFrom::Start(0))?;
    reader.by_ref().take(12).read_to_end(&mut bytes)?;
    Ok(bytes)
}
