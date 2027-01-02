//! Reads PNG and APNG files into the types of the HEIF functions.
//!
//! The EXIF orientation is left to the caller, as for WebP.

use std::io::{Read, Seek};
use std::sync::{Mutex, PoisonError};

use heifer_png::Animation;
#[cfg(any(feature = "color", feature = "metadata"))]
use heifer_png::ColorType;

#[cfg(feature = "metadata")]
use crate::Metadata;
#[cfg(feature = "color")]
use crate::color;
use crate::control::ControlExt as _;
#[cfg(feature = "color")]
use crate::format::convert_icc;
#[cfg(any(feature = "color", feature = "metadata"))]
use crate::format::is_for_pixels;
use crate::format::{self, FourCC, OutputColor, is_png, shrink_preview};
#[cfg(feature = "metadata")]
use crate::format::{ContentLightLevel, MasteringDisplayColourVolume};
use crate::{
    DecodeControl, Error, FileKind, FrameInfo, Image, ImageInfo, Options, PreviewOptions, Sample,
    SequenceInfo,
};

/// The whole file if it is a PNG one.
pub(crate) fn read<R: Read + Seek>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    format::read_whole(reader, is_png)
}

fn limits<S: Sample>(options: &Options) -> Result<heifer_png::Options, Error> {
    let mut limits = heifer_png::Options::new();
    limits.max_pixels = match options.max_pixels_for::<S>() {
        0 => return Err(Error::LimitExceeded("image exceeds size limit")),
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
    #[cfg_attr(not(feature = "color"), allow(unused_mut))] mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    if matches!(color, OutputColor::Coded) {
        return Ok(image);
    }
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, options, &mut image);
        Err(format::no_color())
    }
    #[cfg(feature = "color")]
    {
        let metadata = heifer_png::read_metadata(bytes)?;
        let icc = usable(bytes, metadata.icc);
        // The matrix of RGB samples is always 0, and unspecified code points say nothing.
        let cicp = metadata.cicp.filter(|c| c.matrix == 0);
        let cicp = cicp.filter(|c| (c.primaries, c.transfer) != (2, 2));
        // The code points win over a profile. Without both, the pixels are taken as sRGB ones.
        // shortcut: gAMA and cHRM alone are not used, until a file that needs them shows up.
        if let (None, Some(icc)) = (cicp, &icc) {
            return convert_icc(icc, image, options, color);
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
                color::from_primaries_to(&mut image, primaries, transfer, peak, target)
            }
            OutputColor::Profile(output, bpc) => color::from_primaries_to_output_profile(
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
}

/// The profile, if it is one for the pixels. A damaged image is no reason to hide other metadata.
#[cfg(any(feature = "color", feature = "metadata"))]
fn usable(bytes: &[u8], icc: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let icc = icc?;
    let color = heifer_png::read_info(bytes).ok()?.color_type;
    let gray = matches!(color, ColorType::Gray | ColorType::GrayAlpha);
    Some(icc).filter(|icc| is_for_pixels(icc, gray))
}

pub(crate) fn decode_preview(bytes: &[u8], options: &PreviewOptions) -> Result<Image<u8>, Error> {
    let image = shrink_preview(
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

#[cfg(feature = "metadata")]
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
        views: vec![None],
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
