//! Encoding of TIFF files: always lossless, on 8 or 16 bits per sample. Their only description of
//! colours is an ICC profile: without one, they are taken as sRGB.

use heifer_tiff::{Orientation, SampleData, Samples};

use super::EncodeOptions;
use crate::format::is_for_pixels;
use crate::metadata::exif_upright;
use crate::{Error, Metadata};

/// Refuses what other codecs keep and TIFF cannot.
fn check(metadata: &Metadata, options: &EncodeOptions) -> Result<(), Error> {
    let refused = if metadata.icc_profile.is_none() && !options.is_srgb() {
        "colours other than sRGB without an ICC profile"
    } else if metadata.iptc.is_some() {
        "IPTC metadata outside of EXIF and XMP"
    } else if metadata.content_light_level.is_some()
        || metadata.mastering_display_colour_volume.is_some()
    {
        "HDR light levels"
    } else {
        return Ok(());
    };
    Err(Error::Unsupported(format!(
        "TIFF files are not written with {refused}"
    )))
}

/// Encodes an image given by a function returning its RGBA pixels by index, of 8 or 16 bits per
/// sample. Gray pixels are stored as such.
pub(super) fn encode_pixels(
    (width, height): (u32, u32),
    bit_depth: u8,
    has_alpha: bool,
    metadata: &Metadata,
    options: &EncodeOptions,
    pixel: impl Fn(usize) -> [u16; 4],
) -> Result<Vec<u8>, Error> {
    check(metadata, options)?;
    let pixels = width as usize * height as usize;
    let neutral = (0..pixels).all(|i| {
        let [r, g, b, _] = pixel(i);
        r == g && g == b
    });
    // The profile of a CMYK source, for example, is not the one of these pixels.
    let icc = metadata.icc_profile.as_deref();
    let icc = icc.filter(|icc| is_for_pixels(icc, neutral));
    // An RGB profile needs RGB samples.
    let gray = neutral && icc.is_none_or(|icc| icc[16..20] == *b"GRAY");
    let wanted: &[usize] = match (gray, has_alpha) {
        (true, false) => &[0],
        (true, true) => &[0, 3],
        (false, false) => &[0, 1, 2],
        (false, true) => &[0, 1, 2, 3],
    };
    let length = pixels * wanted.len();
    let samples = (0..pixels).flat_map(|i| {
        let pixel = pixel(i);
        wanted.iter().map(move |&channel| pixel[channel])
    });
    // The iterator does not know its length.
    let data = if bit_depth > 8 {
        let mut data = Vec::with_capacity(length);
        data.extend(samples);
        SampleData::U16(data)
    } else {
        let mut data = Vec::with_capacity(length);
        data.extend(samples.map(|sample| sample as u8));
        SampleData::U8(data)
    };
    let mut tiff = heifer_tiff::EncodeOptions::default();
    tiff.max_threads = options.threads();
    tiff.metadata.icc = icc.map(<[u8]>::to_vec);
    tiff.metadata.xmp = metadata.xmp.clone();
    // Its tags become those of the file: other formats keep unreadable data, which has none.
    tiff.metadata.exif = metadata.exif.as_deref().map(exif_upright);
    tiff.metadata.exif.take_if(|exif| {
        let exif = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
        heifer_tiff::read_metadata(exif).is_err()
    });
    // Also with EXIF data that `exif_upright` does not read, those with the prefix of JPEG files.
    tiff.metadata.orientation = Some(Orientation::TopLeft);
    let samples = Samples::new(width, height, wanted.len() as u16, data);
    Ok(heifer_tiff::encode_samples(&samples, &tiff)?)
}
