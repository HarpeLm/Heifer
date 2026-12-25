//! Encoding of whole files.

use crate::encode::{quantization, write_frame, write_quantization};
use crate::parallel::{for_each, threads};
use crate::write_blocks::picture;
use crate::write_metadata::{gray_profile, write_metadata};
use crate::write_scans::{scans, write as write_scan};
use crate::{Error, Image, Metadata, Sample, Samples};

/// How many pixels share a chroma sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChromaSampling {
    /// One for 2x2 pixels, like most files.
    #[default]
    Yuv420,
    /// One for two pixels of a row.
    Yuv422,
    /// One for each pixel, for drawings and texts.
    Yuv444,
}

/// How to write a file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Quality on the scale of libjpeg, 1 to 100. Default: 75.
    pub quality: u8,
    /// Resolution of chroma. Default: [`ChromaSampling::Yuv420`].
    pub sampling: ChromaSampling,
    /// Write a progressive file, which shows a rough image first: often a little smaller, and slower
    /// to decode. Default: `false`.
    pub progressive: bool,
    /// Make Huffman tables for the image: a smaller file, in more time. Progressive files always
    /// have them. Default: `true`.
    pub optimize: bool,
    /// What to write besides the pixels.
    pub metadata: Metadata,
    /// Threads to use at most; 0 uses every core. The file does not depend on it.
    pub max_threads: usize,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            quality: 75,
            sampling: ChromaSampling::default(),
            progressive: false,
            optimize: true,
            metadata: Metadata::default(),
            max_threads: 0,
        }
    }
}

/// Encodes an RGBA image of 8 bits per sample. JPEG has no alpha: the colours of transparent
/// pixels are written as they are, without a background. Draw the image on one before
/// ([`Image::draw`]) if it needs it.
///
/// The file has colours, even for a gray image, except when `metadata.icc` is a profile of gray
/// images.
pub fn encode<S: Sample>(image: &Image<S>, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    if image.bit_depth != 8 {
        return Err(Error::InvalidInput("not 8 bits per sample"));
    }
    let gray = gray_profile(&options.metadata)? == Some(true);
    let sample = |value: S| value.to_u16().min(255) as u8;
    let pixels = image.data.as_chunks::<4>().0;
    if gray && pixels.iter().any(|[r, g, b, _]| [g, b] != [r, r]) {
        return Err(Error::InvalidInput("colours with a gray ICC profile"));
    }
    let width = image.width as usize;
    write(
        [image.width, image.height],
        if gray { 1 } else { 3 },
        (image.data.len() as u64, 4),
        options,
        |y, out| {
            let pixels = &pixels[y * width..][..width];
            if gray {
                for (out, pixel) in out.iter_mut().zip(pixels) {
                    *out = sample(pixel[0]);
                }
            } else {
                for (out, &[r, g, b, _]) in out.as_chunks_mut().0.iter_mut().zip(pixels) {
                    *out = [sample(r), sample(g), sample(b)];
                }
            }
        },
    )
}

/// Encodes a gray or RGB image. [`EncodeOptions::sampling`] has no effect on gray ones.
pub fn encode_samples(samples: &Samples, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    if !matches!(samples.channels, 1 | 3) {
        return Err(Error::InvalidInput("not 1 or 3 channels"));
    }
    let channels = usize::from(samples.channels);
    if gray_profile(&options.metadata)?.is_some_and(|gray| gray != (channels == 1)) {
        return Err(Error::InvalidInput(
            "the ICC profile is not of the colours of the image",
        ));
    }
    write(
        [samples.width, samples.height],
        channels,
        (samples.data.len() as u64, channels as u64),
        options,
        |y, out| out.copy_from_slice(&samples.data[y * out.len()..][..out.len()]),
    )
}

/// Writes a file. `length` is the number of samples given, and how many each pixel has; `read`
/// gives a row of `channels` samples per pixel.
fn write(
    [width, height]: [u32; 2],
    channels: usize,
    length: (u64, u64),
    options: &EncodeOptions,
    read: impl Fn(usize, &mut [u8]) + Sync,
) -> Result<Vec<u8>, Error> {
    let side = |side: u32| u16::try_from(side).ok().filter(|&side| side > 0);
    let (Some(columns), Some(rows)) = (side(width), side(height)) else {
        return Err(Error::InvalidInput("a side is not 1 to 65535 pixels"));
    };
    if length.0 != u64::from(width) * u64::from(height) * length.1 {
        return Err(Error::InvalidInput("wrong number of samples"));
    }
    if !(1..=100).contains(&options.quality) {
        return Err(Error::InvalidInput("the quality is not 1 to 100"));
    }
    let mut out = vec![0xFF, 0xD8];
    write_metadata(&mut out, &options.metadata)?;

    let size = [columns, rows].map(usize::from);
    let picture = picture(size, channels, options, read)?;
    let kinds = channels.min(2);
    for (index, table) in (0..).zip(&quantization(options.quality)[..kinds]) {
        write_quantization(&mut out, index, table);
    }
    let sampling = picture.components.iter();
    let sampling: Vec<_> = sampling.map(|c| (c.across << 4 | c.down) as u8).collect();
    let marker = if options.progressive { 0xC2 } else { 0xC0 };
    write_frame(&mut out, marker, [columns, rows], &sampling);

    // The scans do not depend on each other, only their order does.
    let scans = scans(channels == 3, options.progressive);
    let mut parts = vec![Vec::new(); scans.len()];
    let several = threads(options.max_threads, size[0] * size[1]).min(scans.len());
    let inside = if several > 1 { 1 } else { options.max_threads };
    let optimize = options.optimize || options.progressive;
    let mut items = scans.iter().zip(&mut parts);
    for_each(
        several,
        || (),
        |()| items.next(),
        |(), (scan, part)| write_scan(&picture, scan, optimize, inside, part),
    )?;
    for part in parts {
        out.extend(part);
    }
    out.extend([0xFF, 0xD9]);
    Ok(out)
}
