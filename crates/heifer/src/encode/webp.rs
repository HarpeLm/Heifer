//! Encoding of WebP files. Their only description of colours is an ICC profile: without one, they
//! are sRGB.

use heifer_isobmff::is_image_profile;
use heifer_webp_enc::{AnimationEncoder, Config, SpeedPreset};

use super::{EncodeFormat, EncodeOptions, EncodeSpeed, SEQUENCE_TIMESCALE};
use crate::metadata::exif_upright;
use crate::{Error, Image, Metadata};

/// Refuses what other codecs keep and WebP cannot.
fn check(metadata: &Metadata, options: &EncodeOptions) -> Result<(), Error> {
    let refused = if matches!(
        options.format,
        EncodeFormat::Ycbcr422 | EncodeFormat::Ycbcr444
    ) {
        "4:2:2 and 4:4:4 pictures: use 4:2:0 or lossless"
    } else if options.bit_depth.is_some_and(|depth| depth > 8) {
        "more than 8 bits per sample"
    } else if metadata.icc_profile.is_none() && !options.is_srgb() {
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
    Err(Error::Unsupported(format!("WebP does not hold {refused}")))
}

/// Settings for `metadata`, whose EXIF data are replaced by `exif`.
fn config<'a>(
    metadata: &'a Metadata,
    exif: Option<&'a [u8]>,
    options: &EncodeOptions,
) -> Config<'a> {
    Config::default()
        .with_lossless(options.format == EncodeFormat::Lossless)
        .with_quality(f32::from(options.quality.min(100)))
        .with_speed(match options.speed {
            EncodeSpeed::Fast | EncodeSpeed::Fastest => SpeedPreset::Fast,
            EncodeSpeed::Medium => SpeedPreset::Medium,
            EncodeSpeed::Thorough => SpeedPreset::Thorough,
            EncodeSpeed::Slow => SpeedPreset::Slow,
        })
        .with_threads(options.threads())
        .with_sharp_yuv(options.sharp_yuv)
        .with_near_lossless(options.near_lossless.min(100))
        .with_icc(
            metadata
                .icc_profile
                .as_deref()
                .filter(|icc| is_image_profile(icc)),
        )
        .with_exif(exif)
        .with_xmp(metadata.xmp.as_deref())
}

/// The RGBA bytes of an image given by a function returning its 8-bit pixels by index.
fn rgba8(width: u32, height: u32, has_alpha: bool, pixel: impl Fn(usize) -> [u16; 4]) -> Vec<u8> {
    let mut rgba = vec![255; width as usize * height as usize * 4];
    for (i, out) in rgba.chunks_exact_mut(4).enumerate() {
        let channels = if has_alpha { 4 } else { 3 };
        for (out, value) in out.iter_mut().zip(pixel(i)).take(channels) {
            *out = value as u8;
        }
    }
    rgba
}

/// Encodes an image given by a function returning its 8-bit RGBA pixels by index.
pub(super) fn encode_pixels(
    width: u32,
    height: u32,
    has_alpha: bool,
    metadata: &Metadata,
    options: &EncodeOptions,
    pixel: impl Fn(usize) -> [u16; 4],
) -> Result<Vec<u8>, Error> {
    check(metadata, options)?;
    let exif = metadata.exif.as_deref().map(exif_upright);
    let config = config(metadata, exif.as_deref(), options);
    let rgba = rgba8(width, height, has_alpha, pixel);
    Ok(heifer_webp_enc::encode(width, height, &rgba, &config)?)
}

/// Encodes `frames` as an animation, from their 8-bit RGBA pixels by index.
pub(super) fn encode_sequence(
    frames: &[Image],
    durations: &[f64],
    metadata: &Metadata,
    options: &EncodeOptions,
    pixel_at: impl Fn(&Image, usize) -> [u16; 4],
) -> Result<Vec<u8>, Error> {
    check(metadata, options)?;
    let exif = metadata.exif.as_deref().map(exif_upright);
    let config = config(metadata, exif.as_deref(), options);
    let (width, height) = (frames[0].width, frames[0].height);
    let mut animation =
        AnimationEncoder::new(width, height, &config)?.with_loop_count(options.loop_count);
    for (frame, duration) in frames.iter().zip(durations) {
        let duration = (duration * f64::from(SEQUENCE_TIMESCALE)).round();
        if duration >= f64::from(1 << 24) {
            return Err(Error::Unsupported(
                "WebP frames shown for more than 4.6 hours".into(),
            ));
        }
        let rgba = rgba8(width, height, frame.has_alpha, |i| pixel_at(frame, i));
        animation.push(&rgba, duration as u32)?;
    }
    Ok(animation.finish()?)
}
