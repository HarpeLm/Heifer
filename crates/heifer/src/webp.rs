//! Reads WebP files into the types of the HEIF functions.
//!
//! The EXIF orientation is left to the caller, as `libwebp` does: unlike the `irot` and `imir`
//! properties of HEIF, nothing in the format asks a decoder to apply it.

use std::io::{Read, Seek};
use std::sync::{Mutex, PoisonError};

use heifer_webp_dec::animation::AnimationFrames;
use heifer_webp_dec::container::{Bitstream, WebpFile};

#[cfg(feature = "metadata")]
use crate::Metadata;
#[cfg(feature = "color")]
use crate::color;
#[cfg(feature = "color")]
use crate::format::convert_icc;
use crate::format::{FourCC, OutputColor, is_webp, peek, shrink_preview};
use crate::{
    DecodeControl, Error, FileKind, FrameInfo, Image, ImageInfo, Options, PreviewOptions, Sample,
    SequenceInfo,
};

impl From<heifer_webp_dec::Error> for Error {
    fn from(e: heifer_webp_dec::Error) -> Self {
        match e {
            heifer_webp_dec::Error::Unsupported(what) => Self::Unsupported(format!("WebP {what}")),
            heifer_webp_dec::Error::TooLarge => Self::LimitExceeded("image exceeds size limit"),
            heifer_webp_dec::Error::Cancelled => Self::Cancelled,
            e => Self::WebP(e),
        }
    }
}

/// The whole file if it is a WebP one, without what may follow its RIFF chunk.
pub(crate) fn read<R: Read + Seek>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = peek(reader)?;
    if !is_webp(&bytes) {
        return Ok(None);
    }
    let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    // The size counts from the form type, which is already read.
    let left = u64::from(size).saturating_sub(4);
    reader.by_ref().take(left).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn max_pixels<S: Sample>(options: &Options) -> Result<u64, Error> {
    match options.max_pixels_for::<S>() {
        0 => Err(Error::LimitExceeded("image exceeds size limit")),
        max => Ok(max),
    }
}

/// What the pixels of all the frames of a file have in common.
struct Canvas {
    width: u32,
    height: u32,
    has_alpha: bool,
    /// Whether some pixels may have an alpha that the file says to ignore.
    unused_alpha: bool,
}

impl Canvas {
    fn new(file: &WebpFile<'_>) -> Self {
        let lossless = |bitstream| matches!(bitstream, Bitstream::Lossless(_));
        Self {
            width: file.width,
            height: file.height,
            has_alpha: file.has_alpha,
            unused_alpha: !file.has_alpha && file.frames.iter().any(|f| lossless(f.bitstream)),
        }
    }

    fn image<S: Sample>(&self, mut rgba: Vec<u8>) -> Image<S> {
        if self.unused_alpha {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
        }
        let data = rgba.into_iter().map(|v| S::from_u16(v.into())).collect();
        Image::new(self.width, self.height, 8, self.has_alpha, data)
    }
}

/// The still image, or the first frame of an animation.
pub(crate) fn decode<S: Sample>(
    bytes: &[u8],
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    let file = WebpFile::parse(bytes)?;
    convert(&file, decode_coded(bytes, &file, options)?, options, color)
}

fn decode_coded<S: Sample>(
    bytes: &[u8],
    file: &WebpFile<'_>,
    options: &Options,
) -> Result<Image<S>, Error> {
    let max_pixels = max_pixels::<S>(options)?;
    let image = heifer_webp_dec::decode_with_threads(bytes, max_pixels, options.threads())?;
    Ok(Canvas::new(file).image(image.rgba))
}

fn convert<S: Sample>(
    file: &WebpFile<'_>,
    mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    #[cfg(feature = "color")]
    if let Some(icc) = file.icc {
        return convert_icc(icc, image, options, color);
    }
    // Without a profile, WebP is sRGB (RFC 9649 §2.7.1.4).
    #[cfg(feature = "color")]
    match color {
        OutputColor::Coded => {}
        OutputColor::Space(target) => color::from_primaries_to(&mut image, 1, 13, None, target)?,
        OutputColor::Profile(output, bpc) => {
            color::from_primaries_to_output_profile(&mut image, 1, 13, None, output, bpc)?;
        }
    }
    #[cfg(not(feature = "color"))]
    {
        let _ = (file, options, &mut image);
        if !matches!(color, OutputColor::Coded) {
            return Err(crate::format::no_color());
        }
    }
    Ok(image)
}

pub(crate) fn decode_preview(bytes: &[u8], options: &PreviewOptions) -> Result<Image<u8>, Error> {
    let file = WebpFile::parse(bytes)?;
    let image = shrink_preview(decode_coded(bytes, &file, &options.decode)?, options);
    let color = match options.to_srgb {
        true => OutputColor::SRGB,
        false => OutputColor::Coded,
    };
    convert(&file, image, &options.decode, color)
}

pub(crate) fn read_info(bytes: &[u8]) -> Result<ImageInfo, Error> {
    let file = WebpFile::parse(bytes)?;
    Ok(ImageInfo {
        width: file.width,
        height: file.height,
        bit_depth: 8,
        has_alpha: file.has_alpha,
        kind: FileKind::WebP,
        major_brand: FourCC(*b"WEBP"),
        item_type: match file.frames[0].bitstream {
            Bitstream::Lossy(_) => FourCC(*b"VP8 "),
            Bitstream::Lossless(_) => FourCC(*b"VP8L"),
        },
        has_primary_image: true,
        has_sequence: file.animation.is_some(),
    })
}

#[cfg(feature = "metadata")]
pub(crate) fn read_metadata(bytes: &[u8]) -> Result<Metadata, Error> {
    let file = WebpFile::parse(bytes)?;
    // Some writers keep the prefix that EXIF data have in JPEG files.
    let exif = file.exif.map(|e| e.strip_prefix(b"Exif\0\0").unwrap_or(e));
    let exif = exif.filter(|e| e.starts_with(b"II*\0") || e.starts_with(b"MM\0*"));
    Ok(Metadata {
        exif: exif.map(<[u8]>::to_vec),
        xmp: file.xmp.map(<[u8]>::to_vec),
        icc_profile: file.icc.map(<[u8]>::to_vec),
        ..Metadata::default()
    })
}

/// The animation of a file, or `None` for a still image.
pub(crate) fn read_sequence(bytes: &[u8]) -> Result<Option<SequenceInfo>, Error> {
    let file = WebpFile::parse(bytes)?;
    let Some(animation) = file.animation else {
        return Ok(None);
    };
    let mut frames = Vec::with_capacity(file.frames.len());
    for (index, frame) in file.frames.iter().enumerate() {
        let covers = (frame.width, frame.height) == (file.width, file.height);
        frames.push(FrameInfo {
            duration: f64::from(frame.duration_ms) / 1000.0,
            keyframe: index == 0 || covers && !(frame.blend && frame.has_alpha()?),
        });
    }
    Ok(Some(SequenceInfo {
        track_id: 0,
        width: file.width,
        height: file.height,
        frames,
        start_delay: 0.0,
        repeats_forever: animation.loop_count == 0,
        loop_count: animation.loop_count,
        views: vec![None],
    }))
}

/// The frames of an animation, composed on its canvas.
pub(crate) struct Frames {
    /// The mutex only makes the frames `Sync`, as `SequenceReader` is.
    frames: Box<Mutex<AnimationFrames>>,
    count: usize,
    canvas: Canvas,
}

impl Frames {
    /// `None` for a still image.
    pub(crate) fn new(
        bytes: &[u8],
        options: &Options,
        control: Option<&DecodeControl>,
    ) -> Result<Option<Self>, Error> {
        Self::of(&WebpFile::parse(bytes)?, options, control)
    }

    fn of(
        file: &WebpFile<'_>,
        options: &Options,
        control: Option<&DecodeControl>,
    ) -> Result<Option<Self>, Error> {
        if file.animation.is_none() {
            return Ok(None);
        }
        let max_pixels = max_pixels::<u16>(options)?;
        let control = control.cloned().unwrap_or_default();
        let threads = options.threads();
        let frames = heifer_webp_dec::animation::frames(file, max_pixels, threads, &control)?;
        Ok(Some(Self {
            frames: Box::new(Mutex::new(frames)),
            count: file.frames.len(),
            canvas: Canvas::new(file),
        }))
    }

    pub(crate) fn len(&self) -> usize {
        self.count
    }
}

impl Iterator for Frames {
    type Item = Result<Image, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let frames = self.frames.get_mut();
        let frame = frames.unwrap_or_else(PoisonError::into_inner).next()?;
        Some(match frame {
            Ok(frame) => Ok(self.canvas.image(frame.rgba)),
            Err(e) => Err(e.into()),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let frames = self.frames.lock();
        frames.unwrap_or_else(PoisonError::into_inner).size_hint()
    }
}

/// Frame `index` of an animation, or `None` for a still image.
pub(crate) fn decode_frame(
    bytes: &[u8],
    index: usize,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Option<Image>, Error> {
    let mut file = WebpFile::parse(bytes)?;
    if file.animation.is_some() && index >= file.frames.len() {
        return Err(Error::Invalid("frame index out of range"));
    }
    let canvas = Canvas::new(&file);
    // The frames after it are not decoded, nor counted in the progress.
    file.frames.truncate(index.saturating_add(1));
    let Some(frames) = Frames::of(&file, options, control)? else {
        return Ok(None);
    };
    let frames = frames.frames.into_inner();
    let last = frames.unwrap_or_else(PoisonError::into_inner).last();
    last.map(|frame| Ok(canvas.image(frame?.rgba))).transpose()
}
