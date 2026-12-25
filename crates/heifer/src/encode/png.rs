//! Encoding of PNG and APNG files: always lossless, on 8 or 16 bits per sample.

use std::time::Duration;

use heifer_png::{Cicp, ContentLight, Frame, MasteringDisplay, Speed};

use super::{EncodeOptions, EncodeSpeed};
use crate::format::is_for_pixels;
use crate::metadata::exif_upright;
use crate::{Error, Image, Metadata, Sample};

/// Settings for `metadata`, whose profile is left out if it is not one for the pixels. `neutral`
/// tells whether they are all gray.
fn settings(
    metadata: &Metadata,
    options: &EncodeOptions,
    neutral: impl FnOnce() -> bool,
) -> Result<heifer_png::EncodeOptions, Error> {
    if metadata.iptc.is_some() {
        return Err(Error::Unsupported(
            "PNG files are not written with IPTC metadata outside of EXIF and XMP".into(),
        ));
    }
    let mut png = heifer_png::EncodeOptions::default();
    png.speed = match options.speed {
        EncodeSpeed::Fastest => Speed::Fastest,
        EncodeSpeed::Fast => Speed::Fast,
        EncodeSpeed::Medium => Speed::Medium,
        EncodeSpeed::Thorough | EncodeSpeed::Slow => Speed::Slow,
    };
    png.max_threads = options.threads();
    png.plays = options.loop_count.into();

    // The profile of a CMYK source, for example, is not the one of these pixels.
    let icc = metadata.icc_profile.as_deref();
    let icc = icc.filter(|icc| icc.len() > 128 && is_for_pixels(icc, true));
    let icc = icc.filter(|icc| icc[16..20] != *b"GRAY" || neutral());
    png.metadata.icc = icc.map(<[u8]>::to_vec);
    if icc.is_none()
        && !options.is_srgb()
        && let Some((primaries, transfer, _)) = options.nclx
    {
        let code = |value: u16| {
            u8::try_from(value).map_err(|_| Error::Invalid("nclx code points are over 255"))
        };
        png.metadata.cicp = Some(Cicp {
            primaries: code(primaries)?,
            transfer: code(transfer)?,
            // PNG samples are RGB ones.
            matrix: 0,
            full_range: true,
        });
    }
    // Other formats keep any bytes. PNG only has text without zeros, which often end XMP packets.
    let xmp = metadata.xmp.as_deref();
    let xmp = xmp.and_then(|xmp| std::str::from_utf8(xmp).ok());
    let xmp = xmp.map(|xmp| xmp.trim_end_matches('\0'));
    png.metadata.xmp = xmp.filter(|xmp| !xmp.contains('\0')).map(Into::into);
    // Other formats keep unreadable data, which PNG refuses, and the prefix of JPEG files.
    let exif = metadata.exif.as_deref();
    let exif = exif.map(|exif| exif.strip_prefix(b"Exif\0\0").unwrap_or(exif));
    let exif = exif.filter(|exif| exif.starts_with(b"II*\0") || exif.starts_with(b"MM\0*"));
    png.metadata.exif = exif.map(exif_upright);
    png.metadata.content_light = metadata.content_light_level.map(|light| ContentLight {
        max_content: u32::from(light.max_content_light_level) * 10_000,
        max_frame_average: u32::from(light.max_pic_average_light_level) * 10_000,
    });
    let display = metadata.mastering_display_colour_volume;
    // No display is above the largest integer of PNG files.
    let display = display.filter(|display| {
        let luminance = display.max_display_mastering_luminance;
        luminance.max(display.min_display_mastering_luminance) < 1 << 31
    });
    png.metadata.mastering_display = display.map(|display| {
        // HEIF starts with the green primary, and ends with the red one.
        let [green, blue, red] = display.display_primaries;
        MasteringDisplay {
            primaries: [red, green, blue],
            white: display.white_point,
            max_luminance: display.max_display_mastering_luminance,
            min_luminance: display.min_display_mastering_luminance,
        }
    });
    Ok(png)
}

/// The samples of an image given by a function that fills RGBA pixels from an index on.
fn samples<S: Sample>(pixels: usize, fill: impl Fn(usize, &mut [[u16; 4]])) -> Vec<S> {
    let mut data = Vec::with_capacity(pixels * 4);
    let mut some = [[0; 4]; 256];
    for start in (0..pixels).step_by(some.len()) {
        let some = &mut some[..(pixels - start).min(256)];
        fill(start, some);
        data.extend(some.as_flattened().iter().map(|&value| S::from_u16(value)));
    }
    data
}

fn is_neutral<S: Sample>(data: &[S]) -> bool {
    let mut pixels = data.as_chunks::<4>().0.iter();
    pixels.all(|&[r, g, b, _]| r.to_u16() == g.to_u16() && g.to_u16() == b.to_u16())
}

/// Encodes an image given by a function that fills RGBA pixels, of 8 or 16 bits per sample, from
/// an index on.
pub(super) fn encode_pixels(
    (width, height): (u32, u32),
    bit_depth: u8,
    has_alpha: bool,
    metadata: &Metadata,
    options: &EncodeOptions,
    fill: impl Fn(usize, &mut [[u16; 4]]),
) -> Result<Vec<u8>, Error> {
    let pixels = width as usize * height as usize;
    if bit_depth > 8 {
        let data = samples::<u16>(pixels, fill);
        let settings = settings(metadata, options, || is_neutral(&data))?;
        let image = Image::new(width, height, bit_depth, has_alpha, data);
        return Ok(heifer_png::encode(&image, &settings)?);
    }
    let data = samples::<u8>(pixels, fill);
    let settings = settings(metadata, options, || is_neutral(&data))?;
    let image = Image::new(width, height, 8, has_alpha, data);
    Ok(heifer_png::encode(&image, &settings)?)
}

/// Encodes `frames` as an animation, from their RGBA pixels of 8 or 16 bits by index.
pub(super) fn encode_sequence(
    frames: &[Image],
    durations: &[f64],
    bit_depth: u8,
    metadata: &Metadata,
    options: &EncodeOptions,
    pixel_at: impl Fn(&Image, usize) -> [u16; 4],
) -> Result<Vec<u8>, Error> {
    fn encode<S: Sample>(
        frames: &[Image],
        durations: &[f64],
        bit_depth: u8,
        metadata: &Metadata,
        options: &EncodeOptions,
        pixel_at: impl Fn(&Image, usize) -> [u16; 4],
    ) -> Result<Vec<u8>, Error> {
        let frames = frames.iter().zip(durations).map(|(frame, duration)| {
            let data = samples(frame.data.len() / 4, |start, out| {
                for (index, out) in (start..).zip(out) {
                    *out = pixel_at(frame, index);
                }
            });
            Ok(Frame {
                image: Image::new(frame.width, frame.height, bit_depth, frame.has_alpha, data),
                delay: Duration::try_from_secs_f64(*duration)
                    .ok()
                    .filter(|&delay| delay <= Duration::from_secs(65_535))
                    .ok_or_else(|| {
                        Error::Unsupported("PNG frames shown for more than 18 hours".into())
                    })?,
            })
        });
        let frames: Vec<Frame<S>> = frames.collect::<Result<_, Error>>()?;
        let settings = settings(metadata, options, || {
            frames.iter().all(|frame| is_neutral(&frame.image.data))
        })?;
        Ok(heifer_png::encode_animation(&frames, &settings)?)
    }
    let encode = if bit_depth > 8 {
        encode::<u16>
    } else {
        encode::<u8>
    };
    encode(frames, durations, bit_depth, metadata, options, pixel_at)
}
