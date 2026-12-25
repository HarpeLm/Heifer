//! Reads PNG and APNG files into the types of the HEIF functions.
//!
//! The EXIF orientation is left to the caller, as for WebP.

use std::io::{Read, Seek};
use std::ops::RangeInclusive;
use std::sync::{Mutex, PoisonError};

use heifer_isobmff::{ContentLightLevel, FourCC, MasteringDisplayColourVolume};
use heifer_png::{Animation, Chromaticities, ColorType};

use crate::control::ControlExt as _;
use crate::format::{self, is_for_pixels, is_png};
use crate::heif::{OutputColor, convert_icc};
use crate::{
    DecodeControl, Error, FileKind, FrameInfo, Image, ImageInfo, Metadata, Options, PreviewOptions,
    Sample, SequenceInfo, icc, preview,
};

impl From<heifer_png::Error> for Error {
    fn from(e: heifer_png::Error) -> Self {
        match e {
            heifer_png::Error::Limits => Self::Invalid("image exceeds size limit"),
            e => Self::Png(e),
        }
    }
}

/// The whole file if it is a PNG one.
pub(crate) fn read<R: Read + Seek>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    format::read_whole(reader, is_png)
}

fn limits<S: Sample>(options: &Options) -> Result<heifer_png::Options, Error> {
    let mut limits = heifer_png::Options::new();
    limits.max_pixels = match options.max_pixels_for::<S>() {
        0 => return Err(Error::Invalid("image exceeds size limit")),
        max => max,
    };
    limits.max_alloc = match options.max_memory_bytes {
        // The memory follows the number of pixels and the size of the file.
        0 => u64::MAX,
        max => max,
    };
    limits.max_threads = options.threads();
    Ok(limits)
}

/// The still image.
pub(crate) fn decode<S: Sample>(
    bytes: &[u8],
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    let image = heifer_png::decode_with_options(bytes, &limits::<S>(options)?)?;
    convert(bytes, image, options, color)
}

fn convert<S: Sample>(
    bytes: &[u8],
    mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    if matches!(color, OutputColor::Coded) {
        return Ok(image);
    }
    let metadata = heifer_png::read_metadata(bytes)?;
    let icc = usable(bytes, metadata.icc);
    // The matrix of RGB samples is always 0, and unspecified code points say nothing.
    let cicp = metadata.cicp.filter(|c| c.matrix == 0);
    let cicp = cicp.filter(|c| (c.primaries, c.transfer) != (2, 2));
    // The order of PNG: code points, profile, sRGB chunk, then gamma with primaries. Without any,
    // the pixels are taken as sRGB ones.
    if cicp.is_none() {
        if let Some(icc) = &icc {
            return convert_icc(icc, image, options, color);
        }
        if metadata.srgb.is_none()
            && let Some(gamma) = metadata.gamma
            && let Some(source) = power_law(bytes, gamma, metadata.chromaticities)
        {
            match color {
                OutputColor::Coded => {}
                OutputColor::Space(target) => source.to_target(&mut image, target),
                OutputColor::Profile(output, bpc) => {
                    source.to_output_profile(&mut image, output, bpc);
                }
            }
            return Ok(image);
        }
    }
    let (primaries, transfer) = cicp.map_or((1, 13), |c| (c.primaries, c.transfer));
    let unspecified = |value: u8, default| if value == 2 { default } else { value.into() };
    let (primaries, transfer) = (unspecified(primaries, 1), unspecified(transfer, 13));
    let peak = [
        metadata.content_light.map(|light| light.max_content),
        metadata.mastering_display.map(|m| m.max_luminance),
    ];
    let peak = peak.into_iter().flatten().find(|&value| value > 0);
    let peak = peak.map(|value| value as f32 / 10_000.0);
    let converted = match color {
        OutputColor::Coded => Ok(()),
        _ if cicp.is_some_and(|c| !c.full_range) => Err(Error::Unsupported(
            "PNG samples that do not use their whole range".into(),
        )),
        OutputColor::Space(target) => {
            icc::from_primaries_to(&mut image, primaries, transfer, peak, target)
        }
        OutputColor::Profile(output, bpc) => icc::from_primaries_to_output_profile(
            &mut image, primaries, transfer, peak, output, bpc,
        ),
    };
    match (converted, icc) {
        // Nothing is converted yet.
        (Err(Error::Unsupported(_)), Some(icc)) => convert_icc(&icc, image, options, color),
        (Err(Error::Unsupported(_)), None) if options.fallback_to_coded_color => Ok(image),
        (converted, _) => converted.map(|()| image),
    }
}

/// What `gAMA` and `cHRM` say about the pixels, or `None` if they are to be taken as sRGB ones.
///
/// `cHRM` without `gAMA` never comes here: how the samples are coded would be a guess, and
/// browsers ignore it too.
fn power_law(
    bytes: &[u8],
    gamma: u32,
    chromaticities: Option<Chromaticities>,
) -> Option<icc::PowerLaw> {
    /// Beyond these limits, which are those of libpng, nearly every sample is black or white.
    const USABLE: RangeInclusive<u32> = 1_000..=10_000_000;
    /// 5% around 1/2.2, where libpng and Chromium do not correct the gamma either. Files of sRGB
    /// pixels have 45,455, which is not their exact curve: they must keep their samples.
    const LIKE_SRGB: RangeInclusive<u32> = 43_182..=47_727;
    if !USABLE.contains(&gamma) {
        return None;
    }
    let primaries = chromaticities.filter(|c| !are_srgb(c)).and_then(|c| {
        let xy = |(x, y): (u32, u32)| [x as f32 / 1e5, y as f32 / 1e5];
        icc::chromaticities_to_xyz(xy(c.white), [c.red, c.green, c.blue].map(xy))
    });
    // They do not change gray samples.
    let primaries = primaries.filter(|_| {
        let info = heifer_png::read_info(bytes);
        info.is_ok_and(|info| !matches!(info.color_type, ColorType::Gray | ColorType::GrayAlpha))
    });
    if primaries.is_none() && LIKE_SRGB.contains(&gamma) {
        return None;
    }
    Some(icc::PowerLaw::new(1e5 / gamma as f32, primaries))
}

/// Whether primaries and a white point are those of sRGB, up to a rounding to two decimals.
/// The primaries of the other usual spaces (SMPTE 170M, EBU) differ by more.
fn are_srgb(c: &Chromaticities) -> bool {
    let points = [
        (c.white, (31_270, 32_900)),
        (c.red, (64_000, 33_000)),
        (c.green, (30_000, 60_000)),
        (c.blue, (15_000, 6_000)),
    ];
    let mut points = points.into_iter();
    points.all(|((x, y), (a, b))| x.abs_diff(a) <= 500 && y.abs_diff(b) <= 500)
}

/// The profile, if it is one for the pixels. A damaged image is no reason to hide other metadata.
fn usable(bytes: &[u8], icc: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let icc = icc?;
    let color = heifer_png::read_info(bytes).ok()?.color_type;
    let gray = matches!(color, ColorType::Gray | ColorType::GrayAlpha);
    Some(icc).filter(|icc| is_for_pixels(icc, gray))
}

pub(crate) fn decode_preview(bytes: &[u8], options: &PreviewOptions) -> Result<Image<u8>, Error> {
    let image = preview::shrink(
        decode::<u8>(bytes, &options.decode, OutputColor::Coded)?,
        options,
    );
    let color = match options.to_srgb {
        true => OutputColor::SRGB,
        false => OutputColor::Coded,
    };
    convert(bytes, image, &options.decode, color)
}

pub(crate) fn read_info(bytes: &[u8]) -> Result<ImageInfo, Error> {
    let info = heifer_png::read_info(bytes)?;
    Ok(ImageInfo {
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth.max(8),
        has_alpha: info.has_alpha,
        kind: FileKind::Png,
        major_brand: FourCC(*b"PNG "),
        item_type: FourCC(*b"PNG "),
        has_primary_image: true,
        has_sequence: info.animation.is_some(),
    })
}

pub(crate) fn read_metadata(bytes: &[u8]) -> Result<Metadata, Error> {
    let metadata = heifer_png::read_metadata(bytes)?;
    // Whole candelas per square metre, as HEIF has them.
    let nits = |value: u32| (value.saturating_add(5000) / 10_000).min(65535) as u16;
    Ok(Metadata {
        exif: metadata.exif,
        xmp: metadata.xmp,
        icc_profile: usable(bytes, metadata.icc),
        content_light_level: metadata.content_light.map(|light| {
            ContentLightLevel::new(nits(light.max_content), nits(light.max_frame_average))
        }),
        mastering_display_colour_volume: metadata.mastering_display.map(|display| {
            // HEIF starts with the green primary, and ends with the red one.
            let [red, green, blue] = display.primaries;
            MasteringDisplayColourVolume::new(
                [green, blue, red],
                display.white,
                display.max_luminance,
                display.min_luminance,
            )
        }),
        ..Metadata::default()
    })
}

/// The animation of a file, or `None` for a still image.
pub(crate) fn read_sequence(bytes: &[u8]) -> Result<Option<SequenceInfo>, Error> {
    let info = heifer_png::read_info(bytes)?;
    let Some(animation) = info.animation else {
        return Ok(None);
    };
    let frames = heifer_png::read_frames(bytes)?.into_iter();
    Ok(Some(SequenceInfo {
        track_id: 0,
        width: info.width,
        height: info.height,
        frames: frames
            .map(|frame| FrameInfo {
                duration: frame.delay.as_secs_f64(),
                keyframe: frame.keyframe,
            })
            .collect(),
        start_delay: 0.0,
        repeats_forever: animation.plays == 0,
        loop_count: animation.plays.try_into().unwrap_or(u16::MAX),
    }))
}

/// The frames of an animation, composed.
pub(crate) struct Frames<'a> {
    /// The mutex only makes the frames `Sync`, as `SequenceReader` is.
    frames: Box<Mutex<Animation<'a, u16>>>,
    count: usize,
    done: usize,
    control: Option<DecodeControl>,
}

impl<'a> Frames<'a> {
    /// `None` for a still image.
    pub(crate) fn new(
        bytes: impl Into<std::borrow::Cow<'a, [u8]>>,
        options: &Options,
        control: Option<&DecodeControl>,
    ) -> Result<Option<Self>, Error> {
        let bytes = bytes.into();
        // The file may announce billions of frames, but each one takes 50 bytes at least: callers
        // that make room for `len` frames must not run out of memory.
        let most = bytes.len() / 50;
        let animation = Animation::new(bytes, &limits::<u16>(options)?)?;
        Ok(animation.map(|animation| Self {
            count: most.min(animation.info().frames as usize),
            frames: Box::new(Mutex::new(animation)),
            done: 0,
            control: control.cloned(),
        }))
    }

    pub(crate) fn len(&self) -> usize {
        self.count
    }

    fn next_frame(&mut self) -> Option<Result<Image, Error>> {
        if self.done == self.count {
            return None;
        }
        if let Some(Err(e)) = self.control.as_ref().map(|control| control.check()) {
            return Some(Err(e));
        }
        let frames = self.frames.get_mut();
        let frame = frames.unwrap_or_else(PoisonError::into_inner).next()?;
        self.done += 1;
        if let Some(control) = &self.control {
            control.report(self.done, self.count);
        }
        Some(frame.map(|frame| frame.image).map_err(Error::from))
    }
}

impl Iterator for Frames<'_> {
    type Item = Result<Image, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let frame = self.next_frame();
        // Nothing follows an error.
        if !matches!(frame, Some(Ok(_))) {
            self.done = self.count;
        }
        frame
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.count - self.done))
    }
}

/// Frame `index` of an animation, or `None` for a still image.
pub(crate) fn decode_frame(
    bytes: &[u8],
    index: usize,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Option<Image>, Error> {
    let Some(mut frames) = Frames::new(bytes, options, control)? else {
        return Ok(None);
    };
    if index >= frames.count {
        return Err(Error::Invalid("frame index out of range"));
    }
    // The frames after it are not decoded, nor counted in the progress.
    frames.count = index + 1;
    let last = frames.try_fold(None, |_, frame| frame.map(Some))?;
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutputColorSpace;
    use heifer_png::{Cicp, EncodeOptions, Frame, SampleData, Samples};

    const SRGB: Chromaticities = Chromaticities {
        white: (31270, 32900),
        red: (64000, 33000),
        green: (30000, 60000),
        blue: (15000, 6000),
    };
    const DISPLAY_P3: Chromaticities = Chromaticities {
        red: (68000, 32000),
        green: (26500, 69000),
        ..SRGB
    };

    /// The colour chunks of a file.
    fn colours(
        gamma: Option<u32>,
        chromaticities: Option<Chromaticities>,
        cicp: Option<(u8, u8)>,
    ) -> EncodeOptions {
        let mut options = EncodeOptions::default();
        options.metadata.gamma = gamma;
        options.metadata.chromaticities = chromaticities;
        options.metadata.cicp = cicp.map(|(primaries, transfer)| Cicp {
            primaries,
            transfer,
            matrix: 0,
            full_range: true,
        });
        options
    }

    /// Pixels of 8 or 16 bits, from 1 to 4 channels, with every value of 8 bits in each.
    fn picture(channels: u8, deep: bool) -> Samples {
        let sample = |i: usize| ((i / usize::from(channels)) * (2 * (i % 4) + 1) % 256) as u8;
        let samples = (0..32 * 16 * usize::from(channels)).map(sample);
        let data = match deep {
            true => SampleData::U16(samples.map(|v| (u16::from(v) * 257) ^ 0x35).collect()),
            false => SampleData::U8(samples.collect()),
        };
        Samples::new(32, 16, channels, data)
    }

    /// RGB, gray, both with alpha, at both depths, then a palette.
    fn pictures() -> Vec<Samples> {
        let mut all: Vec<_> = (1..=4)
            .flat_map(|channels| [false, true].map(|deep| picture(channels, deep)))
            .collect();
        let colours = [[128u8, 64, 32], [3, 200, 90], [255, 0, 18]];
        let data = (0..32 * 16).flat_map(|i| colours[i * i % 3]).collect();
        all.push(Samples::new(32, 16, 3, SampleData::U8(data)));
        all
    }

    fn file(samples: &Samples, options: &EncodeOptions) -> Vec<u8> {
        heifer_png::encode_samples(samples, options).unwrap()
    }

    /// The first pixel of a file with these colours, whose samples are 128, 64 and 32.
    fn rgb(options: &EncodeOptions) -> [u8; 3] {
        let image = Image::filled_samples(3, 2, 8, [128u8, 64, 32, 255]);
        let file = heifer_png::encode(&image, options).unwrap();
        let image = crate::decode_srgb_rgba8(&file, &Options::default()).unwrap();
        [image.data[0], image.data[1], image.data[2]]
    }

    /// An RGB profile with the primaries of sRGB and a power law.
    fn profile(gamma: f32) -> Vec<u8> {
        let mut out = vec![0; 128];
        out[12..24].copy_from_slice(b"mntrRGB XYZ ");
        out[36..40].copy_from_slice(b"acsp");
        out.extend_from_slice(&6u32.to_be_bytes());
        let columns = [
            [28578, 14581, 912],
            [25241, 46981, 6362],
            [9376, 3974, 46799],
        ];
        let names = [b"rXYZ", b"gXYZ", b"bXYZ", b"rTRC", b"gTRC", b"bTRC"];
        for (index, name) in names.into_iter().enumerate() {
            let (at, len) = match index {
                0..3 => (204 + 20 * index as u32, 20u32),
                _ => (264, 14),
            };
            out.extend_from_slice(name);
            out.extend_from_slice(&at.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
        }
        for column in columns {
            out.extend_from_slice(b"XYZ \0\0\0\0");
            for value in column {
                out.extend_from_slice(&i32::to_be_bytes(value));
            }
        }
        out.extend_from_slice(b"curv\0\0\0\0\0\0\0\x01");
        out.extend_from_slice(&((gamma * 256.0) as u16).to_be_bytes());
        out
    }

    /// The file with other data in its first chunk of a name.
    fn with_chunk(mut file: Vec<u8>, name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let at = file.windows(4).position(|window| window == name).unwrap();
        let end = at + 4 + data.len();
        file[at + 4..end].copy_from_slice(data);
        let crc = !file[at..end].iter().fold(!0u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
            })
        });
        file[end..end + 4].copy_from_slice(&crc.to_be_bytes());
        file
    }

    #[test]
    fn linear_samples_become_srgb() {
        assert_eq!(rgb(&colours(None, None, Some((1, 8)))), [188, 137, 99]);
        assert_eq!(rgb(&colours(Some(100_000), None, None)), [188, 137, 99]);
        let options = colours(Some(100_000), Some(SRGB), None);
        assert_eq!(rgb(&options), [188, 137, 99]);
    }

    #[test]
    fn gamma_gives_what_code_points_give_for_every_kind_of_pixels() {
        let output = profile(1.8);
        for (index, samples) in pictures().iter().enumerate() {
            let known = file(samples, &colours(None, None, Some((1, 8))));
            assert_eq!(known.windows(4).any(|name| name == b"PLTE"), index == 8);
            for chromaticities in [None, Some(SRGB)] {
                let gamma = file(samples, &colours(Some(100_000), chromaticities, None));
                let same = crate::decode_srgb(&gamma).unwrap();
                assert!(same == crate::decode_srgb(&known).unwrap(), "{index}");
                assert_ne!(same.data, crate::decode(&gamma).unwrap().data, "{index}");
                let alpha = |image: &Image| -> Vec<u16> {
                    image.data.iter().skip(3).step_by(4).copied().collect()
                };
                assert_eq!(alpha(&same), alpha(&crate::decode(&gamma).unwrap()));
                for target in [
                    OutputColorSpace::DisplayP3,
                    OutputColorSpace::Rec2020,
                    OutputColorSpace::AdobeRgb,
                ] {
                    assert_eq!(
                        crate::decode_color_space(&gamma, target).unwrap(),
                        crate::decode_color_space(&known, target).unwrap()
                    );
                }
                for bpc in [false, true] {
                    let convert = |file: &[u8]| {
                        let intent = crate::RenderingIntent::RelativeColorimetric;
                        crate::decode_to_icc(file, &output, intent, bpc, &Options::default())
                    };
                    let (same, known) = (convert(&gamma).unwrap(), convert(&known).unwrap());
                    let mut pairs = same.data.iter().zip(&known.data);
                    assert!(pairs.all(|(a, b)| a.abs_diff(*b) <= 1), "{index}");
                }
                let options = PreviewOptions::new(8, 8);
                let preview = crate::decode_preview_rgba8(&gamma, &options).unwrap();
                assert_eq!(preview.width, 8);
                assert_eq!(
                    preview,
                    crate::decode_preview_rgba8(&known, &options).unwrap()
                );
                let coded = options.with_to_srgb(false);
                assert_ne!(
                    preview.data,
                    crate::decode_preview_rgba8(&gamma, &coded).unwrap().data
                );
            }
        }
    }

    #[test]
    fn ordinary_files_keep_their_pixels() {
        // What Photoshop and others write, off by one.
        let close = Chromaticities {
            white: (31269, 32899),
            red: (63999, 33001),
            green: (30000, 60000),
            blue: (15000, 5999),
        };
        let mut ordinary = vec![
            // Nothing says how the samples of these primaries are coded.
            colours(None, Some(DISPLAY_P3), None),
            colours(None, Some(SRGB), None),
        ];
        // 5% around 1/2.2, as in libpng.
        for gamma in [45455, 45454, 45470, 45000, 43182, 47727] {
            for chromaticities in [None, Some(SRGB), Some(close)] {
                ordinary.push(colours(Some(gamma), chromaticities, None));
            }
        }
        // The chunk of sRGB pixels wins, whatever the others say.
        for chromaticities in [None, Some(DISPLAY_P3)] {
            let mut options = colours(Some(100_000), chromaticities, None);
            options.metadata.srgb = Some(0);
            ordinary.push(options);
        }
        for options in &ordinary {
            for samples in pictures() {
                let file = file(&samples, options);
                let coded = crate::decode(&file).unwrap();
                assert_eq!(crate::decode_srgb(&file).unwrap(), coded, "{options:?}");
                let plain = heifer_png::encode_samples(&samples, &EncodeOptions::default());
                let plain = crate::decode_display_p3(&plain.unwrap()).unwrap();
                assert_eq!(crate::decode_display_p3(&file).unwrap(), plain);
            }
        }
    }

    #[test]
    fn other_gammas_are_converted() {
        // (128 / 255)^exponent, coded as sRGB.
        for (gamma, expected) in [
            (43181, 124),
            (47728, 132),
            (50_000, 137),
            (55_556, 147),
            (22_727, 61),
        ] {
            for chromaticities in [None, Some(SRGB)] {
                let red = rgb(&colours(Some(gamma), chromaticities, None))[0];
                assert!(red.abs_diff(expected) <= 1, "{gamma}: {red}");
            }
        }
    }

    #[test]
    fn primaries_are_converted_with_a_gamma() {
        for (gamma, transfer) in [(100_000, 8), (45_455, 4)] {
            for samples in pictures() {
                let gamma = file(&samples, &colours(Some(gamma), Some(DISPLAY_P3), None));
                let image = crate::decode_srgb(&gamma).unwrap();
                if samples.channels < 3 {
                    // Primaries mean nothing for them, and the usual gamma changes nothing.
                    let coded = crate::decode(&gamma).unwrap();
                    assert_eq!(image == coded, transfer == 4);
                    let gray = |p: &[u16]| p[0] == p[1] && p[1] == p[2];
                    assert!(image.data.chunks(4).all(gray));
                    continue;
                }
                let known = file(&samples, &colours(None, None, Some((12, transfer))));
                let known = crate::decode_srgb(&known).unwrap();
                let most = if image.bit_depth == 8 { 1 } else { 40 };
                let mut pairs = image.data.iter().zip(&known.data);
                assert!(pairs.all(|(a, b)| a.abs_diff(*b) <= most), "{transfer}");
            }
        }
        // White stays white, whatever the white point.
        let white = Chromaticities {
            white: (34570, 35850),
            ..DISPLAY_P3
        };
        let image = Image::filled_samples(1, 1, 8, [255u8; 4]);
        let file = heifer_png::encode(&image, &colours(Some(100_000), Some(white), None)).unwrap();
        assert_eq!(crate::decode_srgb(&file).unwrap().data, [255; 4]);
    }

    #[test]
    fn the_order_is_cicp_then_profile_then_srgb_then_gamma() {
        let mut options = colours(Some(100_000), Some(DISPLAY_P3), None);
        let gamma = rgb(&options);
        options.metadata.srgb = Some(1);
        assert_eq!(rgb(&options), [128, 64, 32]);
        options.metadata.icc = Some(profile(1.8));
        let icc = rgb(&options);
        assert_eq!(icc[0], 147);
        options.metadata.cicp = colours(None, None, Some((1, 8))).metadata.cicp;
        assert_eq!(rgb(&options), [188, 137, 99]);
        // Code points that say nothing leave the colours to what follows.
        options.metadata.cicp = colours(None, None, Some((2, 2))).metadata.cicp;
        assert_eq!(rgb(&options), icc);
        options.metadata.icc = None;
        assert_eq!(rgb(&options), [128, 64, 32]);
        options.metadata.srgb = None;
        assert_eq!(rgb(&options), gamma);
    }

    #[test]
    fn frames_keep_the_samples_of_the_file() {
        let frames = [[128u8, 64, 32, 255], [32, 128, 64, 9]].map(|pixel| {
            let mut image = Image::filled_samples(4, 4, 8, pixel);
            image.has_alpha = true;
            let delay = std::time::Duration::from_millis(40);
            Frame { image, delay }
        });
        let read = |options: &EncodeOptions| {
            let file = heifer_png::encode_animation(&frames, options).unwrap();
            let all = crate::decode_sequence(&file).unwrap();
            let all: Vec<_> = all.map(|frame| frame.unwrap().data).collect();
            for (index, data) in all.iter().enumerate() {
                let frame = crate::decode_sequence_frame(&file, index).unwrap();
                assert_eq!(&frame.data, data);
            }
            (all, crate::decode_srgb(&file).unwrap())
        };
        let gamma = read(&colours(Some(100_000), Some(SRGB), None));
        // Functions of sequences do not convert, with code points either.
        assert_eq!(gamma, read(&colours(None, None, Some((1, 8)))));
        assert_eq!(gamma.0[0][..4], [128, 64, 32, 255]);
        assert_eq!(gamma.0[1][..4], [32, 128, 64, 9]);
        // The still image is converted.
        assert_eq!(gamma.1.data[..4], [188, 137, 99, 255]);
    }

    #[test]
    fn absurd_values_are_left_out() {
        let samples = [picture(3, false), picture(4, true)];
        for samples in &samples {
            let base = file(samples, &colours(Some(100_000), Some(SRGB), None));
            let wide = file(samples, &colours(Some(100_000), Some(DISPLAY_P3), None));
            let coded = crate::decode(&base).unwrap();
            let linear = crate::decode_srgb(&base).unwrap();
            assert!(linear != coded);
            // Gammas that turn every pixel black or white, whatever the primaries.
            for gamma in [0, 1, 999, 10_000_001, i32::MAX as u32, 1 << 31, u32::MAX] {
                for file in [&base, &wide] {
                    let file = with_chunk(file.clone(), b"gAMA", &gamma.to_be_bytes());
                    assert_eq!(crate::decode_srgb(&file).unwrap(), coded, "{gamma}");
                }
            }
            for gamma in [1000u32, 10_000_000] {
                let file = with_chunk(base.clone(), b"gAMA", &gamma.to_be_bytes());
                assert!(crate::decode_srgb(&file).is_ok());
            }
            // Primaries of no colour space: only the gamma is used.
            let [w, r, g, b] = [SRGB.white, SRGB.red, SRGB.green, SRGB.blue];
            const MAX: u32 = u32::MAX;
            for (index, points) in [
                [(0, 0); 4],
                [(MAX, MAX); 4],
                [(i32::MAX as u32, i32::MAX as u32); 4],
                [w; 4],
                [w, r, r, r],
                [w, r, g, g],
                // On a line.
                [w, (10_000, 10_000), (30_000, 30_000), (50_000, 50_000)],
                [w, (64_000, 33_000), (30_000, 33_000), (15_000, 33_000)],
                [(31_270, 0), r, g, b],
                [(0, 0), r, g, b],
                // White outside of the primaries.
                [(70_000, 20_000), r, g, b],
                [(1, 1), r, g, b],
                [w, (640_000, 330_000), g, b],
                [w, r, (30_000, 100_001), b],
                [w, r, g, (MAX, 6000)],
                [(90_000, 90_000), r, g, b],
            ]
            .into_iter()
            .enumerate()
            {
                let data: Vec<u8> = points
                    .into_iter()
                    .flat_map(|(x, y): (u32, u32)| [x.to_be_bytes(), y.to_be_bytes()])
                    .flatten()
                    .collect();
                let file = with_chunk(base.clone(), b"cHRM", &data);
                assert_eq!(crate::decode_srgb(&file).unwrap(), linear, "{index}");
            }
        }
    }
}
