//! Top-level multi-format public dispatch functions.

use std::borrow::Cow;
use std::io::{Read, Seek};

use crate::control::ControlExt as _;
use crate::format::{self, OutputColor};
#[cfg(feature = "png")]
use crate::png;
#[cfg(feature = "tiff")]
use crate::tiff;
#[cfg(feature = "webp")]
use crate::webp;
use crate::{
    APPLE_MAX_HEADROOM, DecodeControl, Error, GainMap, HdrImage, Image, ImageInfo, Metadata,
    Options, OutputColorSpace, PreviewOptions, ReadError, Region, RenderingIntent, Sample,
    SequenceInfo,
};

#[cfg(any(feature = "webp", feature = "png"))]
const NO_SEQUENCE: Error = Error::Invalid("file has no image sequence");

#[cfg(any(feature = "webp", feature = "png"))]
fn no_sequence_unsupported() -> Error {
    Error::Unsupported("no image sequence in this file".into())
}

#[cfg(feature = "color")]
fn target_output(target: OutputColorSpace) -> OutputColor<'static> {
    OutputColor::Space(target.into())
}

#[cfg(not(feature = "color"))]
fn target_output(_target: OutputColorSpace) -> OutputColor<'static> {
    OutputColor::SRGB
}

/// Reads container dimensions, bit depth, alpha presence and format kind without decoding
/// pixel data (supports still images and sequence-only `.heics` / MP4 files).
///
/// Because this inspects container headers only (caching shared `hvcC` parameter sets and
/// deduplicating derived-image inputs), it completes quickly and does not take a [`DecodeControl`].
pub fn read_info(bytes: &[u8]) -> Result<ImageInfo, Error> {
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::read_info(bytes);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return tiff::read_info(bytes);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::read_info(bytes);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::read_info_heif(bytes)
    }
    #[cfg(not(feature = "_heif"))]
    Err(format::no_heif(bytes))
}

/// Like [`read_info`], requiring a still primary image item (skipping sequence track lookup).
#[cfg(feature = "image")]
pub(crate) fn read_still_info(bytes: &[u8]) -> Result<ImageInfo, Error> {
    #[cfg(feature = "_heif")]
    {
        crate::heif::read_still_info(bytes)
    }
    #[cfg(not(feature = "_heif"))]
    Err(format::no_heif(bytes))
}

/// Decodes the primary image of a HEIF file, a WebP or PNG file, or the first page of a TIFF file.
fn decode_primary<S: Sample>(
    bytes: &[u8],
    options: &Options,
    control: Option<&DecodeControl>,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    #[cfg(not(feature = "color"))]
    if matches!(color, OutputColor::ColorRequired(_)) {
        let _ = (bytes, options);
        return Err(format::no_color());
    }
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::decode(bytes, options, color);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return tiff::decode(bytes, options, color);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::decode(bytes, options, color);
    }
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_item_to(&file, file.primary_id, options, control, color)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (options, color);
        Err(format::no_heif(bytes))
    }
}

/// Decodes the primary image of a HEIF/HEIC file, with its alpha channel if any, and applies
/// the crop, rotation and mirror transforms stored in the file. Grid tiles are decoded in
/// parallel on all available cores.
///
/// Samples are 16-bit whatever the bit depth. For 8-bit pictures, [`decode_rgba8`] writes
/// half the bytes and is about 10% faster.
///
/// Files that contain only an image sequence track (without a `meta` box) return
/// [`Error::Unsupported`] pointing to [`decode_sequence`] / [`decode_sequence_frame`].
pub fn decode(bytes: &[u8]) -> Result<Image, Error> {
    decode_with_options(bytes, &Options::default())
}

/// Like [`decode`], with options.
pub fn decode_with_options(bytes: &[u8], options: &Options) -> Result<Image, Error> {
    decode_primary(bytes, options, None, OutputColor::Coded)
}

/// Like [`decode_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_with_control(
    bytes: &[u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, Error> {
    decode_primary(bytes, options, Some(control), OutputColor::Coded)
}

/// Like [`decode_with_options`], at 8 bits per sample whatever the coded depth: half the memory,
/// which counts on large photos.
///
/// On files coded at 8 bits the result is identical to [`Image::to_rgba8`] on the wide image. On
/// 10- and 12-bit files the conversion happens at 8 bits rather than after it, so samples can
/// differ by one.
pub fn decode_rgba8(bytes: &[u8], options: &Options) -> Result<Image<u8>, Error> {
    decode_primary(bytes, options, None, OutputColor::Coded)
}

/// Like [`decode_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_rgba8_with_control(
    bytes: &[u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    decode_primary(bytes, options, Some(control), OutputColor::Coded)
}

/// Like [`decode`], with the samples converted to sRGB: from the image's embedded ICC profile
/// when it has one (as iPhone and many camera photos do, in `Display P3`), otherwise from its
/// `nclx` colour information. Without either, the samples are returned as coded (as [`decode`]
/// does).
///
/// This is what a viewer without colour management expects. ICC profiles are read whether they
/// are matrix/TRC or LUT-based (`A2B0`/`A2B1`, of type `lut8`, `lut16` or `lutAtoB`), as long as
/// they describe an RGB input, and grey profiles by their tone curve. PQ and HLG (HDR) images are
/// tone-mapped for an SDR display: the highlights are compressed so that the peak luminance the
/// file gives, or else 1,000 cd/m², reaches white, while values up to half the reference white
/// keep their level; use [`decode_hdr`](crate::decode_hdr) for the full range. Files in a colour
/// space heifer cannot convert (another ICC input space) are refused with [`Error::Unsupported`].
pub fn decode_srgb(bytes: &[u8]) -> Result<Image, Error> {
    decode_srgb_with_options(bytes, &Options::default())
}

/// Like [`decode_srgb`], with options.
pub fn decode_srgb_with_options(bytes: &[u8], options: &Options) -> Result<Image, Error> {
    decode_primary(bytes, options, None, OutputColor::SRGB)
}

/// Like [`decode_srgb_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_srgb_with_control(
    bytes: &[u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, Error> {
    decode_primary(bytes, options, Some(control), OutputColor::SRGB)
}

/// Like [`decode_srgb`], at 8 bits per sample whatever the coded depth: half the memory, which
/// counts on large photos (see [`decode_rgba8`] for the caveat on 10- and 12-bit files).
pub fn decode_srgb_rgba8(bytes: &[u8], options: &Options) -> Result<Image<u8>, Error> {
    decode_primary(bytes, options, None, OutputColor::SRGB)
}

/// Like [`decode_srgb_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_srgb_rgba8_with_control(
    bytes: &[u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    decode_primary(bytes, options, Some(control), OutputColor::SRGB)
}

/// Like [`decode_srgb`], converting samples to Display P3 instead of sRGB.
pub fn decode_display_p3(bytes: &[u8]) -> Result<Image, Error> {
    decode_display_p3_with_options(bytes, &Options::default())
}

/// Like [`decode_display_p3`], with options.
pub fn decode_display_p3_with_options(bytes: &[u8], options: &Options) -> Result<Image, Error> {
    decode_primary(
        bytes,
        options,
        None,
        target_output(OutputColorSpace::DisplayP3),
    )
}

/// Like [`decode_display_p3`], at 8 bits per sample.
pub fn decode_display_p3_rgba8(bytes: &[u8], options: &Options) -> Result<Image<u8>, Error> {
    decode_primary(
        bytes,
        options,
        None,
        target_output(OutputColorSpace::DisplayP3),
    )
}

/// Decodes the primary image into the requested [`OutputColorSpace`] (`Srgb`, `DisplayP3`,
/// `Rec2020`, or `AdobeRgb`).
pub fn decode_color_space(bytes: &[u8], target: OutputColorSpace) -> Result<Image, Error> {
    decode_color_space_with_options(bytes, target, &Options::default())
}

/// Like [`decode_color_space`], with decoding options.
pub fn decode_color_space_with_options(
    bytes: &[u8],
    target: OutputColorSpace,
    options: &Options,
) -> Result<Image, Error> {
    decode_primary(bytes, options, None, target_output(target))
}

/// Like [`decode_color_space`], at 8 bits per sample.
pub fn decode_color_space_rgba8(
    bytes: &[u8],
    target: OutputColorSpace,
    options: &Options,
) -> Result<Image<u8>, Error> {
    decode_primary(bytes, options, None, target_output(target))
}

/// Decodes the primary image into a custom output ICC profile (`B2A` LUT or Matrix/TRC RGB),
/// using `intent` and optional `black_point_compensation`.
pub fn decode_to_icc(
    bytes: &[u8],
    output_icc: &[u8],
    intent: RenderingIntent,
    black_point_compensation: bool,
    options: &Options,
) -> Result<Image, Error> {
    #[cfg(feature = "color")]
    {
        let output = crate::color::OutputProfile::parse(output_icc, intent)?;
        decode_primary(
            bytes,
            options,
            None,
            OutputColor::Profile(&output, black_point_compensation),
        )
    }
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, output_icc, intent, black_point_compensation, options);
        Err(format::no_color())
    }
}

/// Like [`decode_to_icc`], at 8 bits per sample.
pub fn decode_to_icc_rgba8(
    bytes: &[u8],
    output_icc: &[u8],
    intent: RenderingIntent,
    black_point_compensation: bool,
    options: &Options,
) -> Result<Image<u8>, Error> {
    #[cfg(feature = "color")]
    {
        let output = crate::color::OutputProfile::parse(output_icc, intent)?;
        decode_primary(
            bytes,
            options,
            None,
            OutputColor::Profile(&output, black_point_compensation),
        )
    }
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, output_icc, intent, black_point_compensation, options);
        Err(format::no_color())
    }
}

/// Decodes a rectangular region of interest (`region`) of the primary image in post-transform
/// display coordinates.
///
/// For tiled grids (`grid`), only the tiles intersecting `region` are decoded, so cropping a small
/// region from a 48–200 MP grid avoids decoding (and allocating) the full image. Non-grid and
/// alpha-attached images fall back to decoding and cropping `region`.
///
/// [`Image::has_alpha`] describes whether the image as a whole carries an alpha channel (matching
/// [`decode`] and [`Image::crop`]), even when `region` intersects only opaque tiles of a grid. An
/// out-of-bounds `region` on a valid image clamps to its bounds and returns an empty `0 × 0` image;
/// a file whose own `clap` clean aperture leaves zero pixels fails with [`Error::Invalid`].
pub fn decode_region(bytes: &[u8], region: Region) -> Result<Image, Error> {
    decode_region_with_options(bytes, region, &Options::default())
}

/// Like [`decode_region`], with decoding options.
pub fn decode_region_with_options(
    bytes: &[u8],
    region: Region,
    options: &Options,
) -> Result<Image, Error> {
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_region_item(&file, file.primary_id, region, options, None)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_region_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_region_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, Error> {
    control.check()?;
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_region_item(&file, file.primary_id, region, options, Some(control))
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_region_with_options`], at 8 bits per sample.
pub fn decode_region_rgba8(
    bytes: &[u8],
    region: Region,
    options: &Options,
) -> Result<Image<u8>, Error> {
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_region_item(&file, file.primary_id, region, options, None)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_region_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_region_rgba8_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    control.check()?;
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_region_item(&file, file.primary_id, region, options, Some(control))
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_region`], with samples converted to sRGB.
pub fn decode_region_srgb(bytes: &[u8], region: Region) -> Result<Image, Error> {
    decode_region_srgb_with_options(bytes, region, &Options::default())
}

/// Like [`decode_region_srgb`], with decoding options.
pub fn decode_region_srgb_with_options(
    bytes: &[u8],
    region: Region,
    options: &Options,
) -> Result<Image, Error> {
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, region, options);
        Err(format::no_color())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_srgb_item_controlled(
            &file,
            file.primary_id,
            Some(region),
            options,
            None,
        )
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_region_srgb`], at 8 bits per sample.
pub fn decode_region_srgb_rgba8(
    bytes: &[u8],
    region: Region,
    options: &Options,
) -> Result<Image<u8>, Error> {
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, region, options);
        Err(format::no_color())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_srgb_item_controlled(
            &file,
            file.primary_id,
            Some(region),
            options,
            None,
        )
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_region_srgb_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_region_srgb_rgba8_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    control.check()?;
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, region, options);
        Err(format::no_color())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_srgb_item_controlled(
            &file,
            file.primary_id,
            Some(region),
            options,
            Some(control),
        )
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let _ = (region, options);
        Err(format::no_heif(bytes))
    }
}

/// Decodes every top-level image of a HEIF/HEIC file, not just the primary one.
///
/// Most files hold a single image, so the result has one entry, equal to [`decode`]. Files that
/// hold several (bursts, "collections", Apple dynamic HEIF) yield one image per picture, skipping
/// their thumbnails, tiles and auxiliary planes.
///
/// The images are held together: past about three times [`Options::max_pixels`], this is an error,
/// and with the HEIF features `decode_item` decodes them one by one.
pub fn decode_all(bytes: &[u8]) -> Result<Vec<Image>, Error> {
    decode_all_with_options(bytes, &Options::default())
}

/// Like [`decode_all`], with options.
pub fn decode_all_with_options(bytes: &[u8], options: &Options) -> Result<Vec<Image>, Error> {
    decode_all_images(bytes, options, OutputColor::Coded)
}

/// Like [`decode_all`], at 8 bits per sample and with the samples converted to sRGB, as
/// [`decode_srgb_rgba8`] does for the primary image. A file in a colour space heifer cannot
/// convert (an ICC profile that is neither an RGB nor a grey input profile) is refused with
/// [`Error::Unsupported`].
pub fn decode_all_srgb_rgba8(bytes: &[u8], options: &Options) -> Result<Vec<Image<u8>>, Error> {
    decode_all_images(bytes, options, OutputColor::SRGB)
}

fn decode_all_images<S: Sample>(
    bytes: &[u8],
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Vec<Image<S>>, Error> {
    #[cfg(not(feature = "color"))]
    if matches!(color, OutputColor::ColorRequired(_)) {
        let _ = (bytes, options);
        return Err(format::no_color());
    }
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return Ok(vec![webp::decode(bytes, options, color)?]);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return tiff::decode_all(bytes, options, color);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return Ok(vec![png::decode(bytes, options, color)?]);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::decode_all_heif(bytes, options, color)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (options, color);
        Err(format::no_heif(bytes))
    }
}

/// Decodes the embedded thumbnail (`thmb`) of the primary image, or returns `None` if the file
/// has none.
///
/// JPEG thumbnails are used only without others, as in the files of Fujifilm cameras: the smallest
/// one with the shape of the photo, since the others may have black bars. They are turned as the
/// photo is, unless they tell their own rotation. Without the `jpeg` feature, or if no thumbnail
/// has a supported type, this returns [`Error::Unsupported`].
pub fn decode_thumbnail(bytes: &[u8]) -> Result<Option<Image>, Error> {
    decode_thumbnail_with_options(bytes, &Options::default())
}

/// Like [`decode_thumbnail`], with decoding options (such as [`Options::with_max_pixels`],
/// [`Options::with_max_memory_bytes`], and [`Options::with_max_threads`]).
pub fn decode_thumbnail_with_options(
    bytes: &[u8],
    options: &Options,
) -> Result<Option<Image>, Error> {
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_thumbnail_item(&file, options, false)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = options;
        Err(format::no_heif(bytes))
    }
}

/// Like [`decode_thumbnail`], converting the thumbnail to 8-bit sRGB (half the memory on 10-bit
/// photos, ready for [`Image::into_rgb8`]).
pub fn decode_thumbnail_srgb_rgba8(
    bytes: &[u8],
    options: &Options,
) -> Result<Option<Image<u8>>, Error> {
    #[cfg(not(feature = "color"))]
    {
        let _ = (bytes, options);
        Err(format::no_color())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        let file = format::heif(bytes)?;
        crate::heif::decode_thumbnail_item(&file, options, true)
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let _ = options;
        Err(format::no_heif(bytes))
    }
}

/// Decodes the primary image of a HEIF/HEIC file into an 8-bit RGBA preview fitting within
/// `options.max_width × options.max_height` (preserving aspect ratio, never upscaling).
///
/// For grids (iPhone 12 MP / 48 MP, Galaxy 200 MP, etc.), tiles are decoded into the preview
/// accumulator directly — skipping out-of-crop tiles and never allocating the full-resolution
/// canvas — and so are those of an alpha plane of the same size. So is a single HEVC picture
/// without an alpha plane. Other images are decoded under `options.decode` and downscaled.
pub fn decode_preview_rgba8(bytes: &[u8], options: &PreviewOptions) -> Result<Image<u8>, Error> {
    decode_preview_impl(bytes, options, None)
}

/// Like [`decode_preview_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_preview_rgba8_with_control(
    bytes: &[u8],
    options: &PreviewOptions,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    decode_preview_impl(bytes, options, Some(control))
}

fn decode_preview_impl(
    bytes: &[u8],
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if options.to_srgb && !cfg!(feature = "color") {
        return Err(format::no_color());
    }
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::decode_preview(bytes, options);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return tiff::decode_preview(bytes, options);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::decode_preview(bytes, options);
    }
    #[cfg(feature = "_heif")]
    {
        let file = format::heif(bytes)?;
        crate::heif::preview::decode_preview_from_file_controlled(
            &file,
            file.primary_id,
            options,
            control,
        )
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = options;
        Err(format::no_heif(bytes))
    }
}

/// The main image sequence of a HEIF file, or `None` if it has none. With the `webp` feature,
/// also the animation of a WebP file, and with `png`, of a PNG file. TIFF files have none.
pub fn read_sequence(bytes: &[u8]) -> Result<Option<SequenceInfo>, Error> {
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::read_sequence(bytes);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return Ok(None);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::read_sequence(bytes);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::sequence::read_sequence_heif(bytes)
    }
    #[cfg(not(feature = "_heif"))]
    Err(format::no_heif(bytes))
}

/// The frames of an image sequence, decoded one by one (see [`decode_sequence`]).
pub struct SequenceFrames<'a>(Frames<'a>);

enum Frames<'a> {
    #[cfg(feature = "_heif")]
    Track(Box<crate::heif::sequence::TrackFrames<'a>>),
    #[cfg(feature = "webp")]
    WebP(webp::Frames),
    #[cfg(feature = "png")]
    Png(png::Frames<'a>),
    #[cfg(not(any(feature = "_heif", feature = "png")))]
    _Empty(std::convert::Infallible, std::marker::PhantomData<&'a ()>),
}

impl<'a> SequenceFrames<'a> {
    fn open(
        bytes: impl Into<Cow<'a, [u8]>>,
        options: &Options,
        control: Option<&DecodeControl>,
        views: bool,
    ) -> Result<Self, Error> {
        let bytes = bytes.into();
        #[cfg(feature = "webp")]
        if format::is_webp(&bytes) {
            let frames = webp::Frames::new(&bytes, options, control)?.ok_or(NO_SEQUENCE)?;
            return Ok(Self(Frames::WebP(frames)));
        }
        #[cfg(feature = "png")]
        if format::is_png(&bytes) {
            let frames = png::Frames::new(bytes, options, control)?.ok_or(NO_SEQUENCE)?;
            return Ok(Self(Frames::Png(frames)));
        }
        #[cfg(feature = "_heif")]
        {
            let frames = crate::heif::sequence::open_track_frames(bytes, options, control, views)?;
            Ok(Self(Frames::Track(Box::new(frames))))
        }
        #[cfg(not(feature = "_heif"))]
        {
            let _ = (options, control, views);
            Err(format::no_heif(&bytes))
        }
    }

    /// Number of frames of the sequence.
    pub fn len(&self) -> usize {
        match &self.0 {
            #[cfg(feature = "_heif")]
            Frames::Track(frames) => frames.len(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.len(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.len(),
            #[cfg(not(any(feature = "_heif", feature = "png")))]
            Frames::_Empty(never, _) => match *never {},
        }
    }

    /// Whether the sequence has no frame.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for SequenceFrames<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(not(any(feature = "_heif", feature = "webp", feature = "png")))]
        {
            let _ = f;
            match self.0 {
                Frames::_Empty(never, _) => match never {},
            }
        }
        #[cfg(any(feature = "_heif", feature = "webp", feature = "png"))]
        {
            let mut debug = f.debug_struct("SequenceFrames");
            match &self.0 {
                #[cfg(feature = "_heif")]
                Frames::Track(frames) => {
                    let (track_id, next) = frames.debug_fields();
                    debug.field("track_id", &track_id).field("next", &next)
                }
                #[cfg(feature = "webp")]
                Frames::WebP(frames) => debug.field("len", &frames.len()),
                #[cfg(feature = "png")]
                Frames::Png(frames) => debug.field("len", &frames.len()),
                #[cfg(not(any(feature = "_heif", feature = "png")))]
                Frames::_Empty(never, _) => match *never {},
            };
            debug.finish_non_exhaustive()
        }
    }
}

/// The frames of an image sequence, decoded one by one with all their views (see
/// [`decode_sequence_views`]).
pub struct SequenceViews<'a>(SequenceFrames<'a>);

impl SequenceViews<'_> {
    /// Number of frames of the sequence.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the sequence has no frame.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SequenceViews<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SequenceViews").field(&self.0).finish()
    }
}

impl Iterator for SequenceViews<'_> {
    type Item = Result<Vec<Image>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0.0 {
            #[cfg(feature = "_heif")]
            Frames::Track(frames) => frames.next(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.next().map(|image| image.map(|i| vec![i])),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.next().map(|image| image.map(|i| vec![i])),
            #[cfg(not(any(feature = "_heif", feature = "png")))]
            Frames::_Empty(never, _) => match *never {},
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl Iterator for SequenceFrames<'_> {
    type Item = Result<Image, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            #[cfg(feature = "_heif")]
            Frames::Track(frames) => frames.next().map(|images| images.map(first_image)),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.next(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.next(),
            #[cfg(not(any(feature = "_heif", feature = "png")))]
            Frames::_Empty(never, _) => match *never {},
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.0 {
            #[cfg(feature = "_heif")]
            Frames::Track(frames) => frames.size_hint(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.size_hint(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.size_hint(),
            #[cfg(not(any(feature = "_heif", feature = "png")))]
            Frames::_Empty(never, _) => match *never {},
        }
    }
}

#[cfg(feature = "_heif")]
fn first_image(images: Vec<Image>) -> Image {
    images
        .into_iter()
        .next()
        .expect("a frame has at least one view")
}

/// Decodes every frame of the main sequence, in display order.
///
/// When the sequence is made of closed groups of pictures (no RASL picture), several groups are
/// decoded at once, on up to [`Options::max_threads`] threads. Their frames wait, as decoded
/// pictures, until the groups before them are shown: the number of groups decoded at once is
/// limited so that this stays under 1 GiB. The frames are the same as with one thread.
pub fn decode_sequence(bytes: &[u8]) -> Result<SequenceFrames<'_>, Error> {
    decode_sequence_with_options(bytes, &Options::default())
}

/// Like [`decode_sequence`], with decoding options.
pub fn decode_sequence_with_options<'a>(
    bytes: &'a [u8],
    options: &Options,
) -> Result<SequenceFrames<'a>, Error> {
    SequenceFrames::open(bytes, options, None, false)
}

/// Decodes every frame of the main sequence, in display order, with all its views: the images of a
/// frame are in the order of [`SequenceInfo::views`]. A stereo video has two, other files one.
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let bytes = std::fs::read("spatial.mov")?;
/// if let Some(info) = heifer::read_sequence(&bytes)?
///     && let Some(left) = info.views.iter().position(|eye| *eye == Some(heifer::Eye::Left))
/// {
///     for images in heifer::decode_sequence_views(&bytes)? {
///         println!("{} pixels wide", images?[left].width);
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub fn decode_sequence_views(bytes: &[u8]) -> Result<SequenceViews<'_>, Error> {
    decode_sequence_views_with_options(bytes, &Options::default())
}

/// Like [`decode_sequence_views`], with decoding options.
pub fn decode_sequence_views_with_options<'a>(
    bytes: &'a [u8],
    options: &Options,
) -> Result<SequenceViews<'a>, Error> {
    SequenceFrames::open(bytes, options, None, true).map(SequenceViews)
}

/// Like [`decode_sequence_views_with_options`], with a [`DecodeControl`] for cancellation and
/// progress.
pub fn decode_sequence_views_with_control<'a>(
    bytes: &'a [u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceViews<'a>, Error> {
    control.check()?;
    SequenceFrames::open(bytes, options, Some(control), true).map(SequenceViews)
}

/// Like [`decode_sequence_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_sequence_with_control<'a>(
    bytes: &'a [u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceFrames<'a>, Error> {
    control.check()?;
    SequenceFrames::open(bytes, options, Some(control), false)
}

/// Like [`decode_sequence_with_options`], taking ownership of the file.
#[cfg(feature = "image")]
pub(crate) fn decode_sequence_owned(
    bytes: Vec<u8>,
    options: &Options,
) -> Result<SequenceFrames<'static>, Error> {
    SequenceFrames::open(bytes, options, None, false)
}

/// Decodes frame `index` (in display order) of the main sequence, from the keyframe before
/// it in decoding order.
pub fn decode_sequence_frame(bytes: &[u8], index: usize) -> Result<Image, Error> {
    decode_sequence_frame_with_options(bytes, index, &Options::default())
}

/// Like [`decode_sequence_frame`], with decoding options.
pub fn decode_sequence_frame_with_options(
    bytes: &[u8],
    index: usize,
    options: &Options,
) -> Result<Image, Error> {
    decode_sequence_frame_impl(bytes, index, options, None)
}

/// Like [`decode_sequence_frame_with_options`], with a [`DecodeControl`] for cancellation and
/// progress.
pub fn decode_sequence_frame_with_control(
    bytes: &[u8],
    index: usize,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, Error> {
    control.check()?;
    decode_sequence_frame_impl(bytes, index, options, Some(control.clone()))
}

fn decode_sequence_frame_impl(
    bytes: &[u8],
    index: usize,
    options: &Options,
    control: Option<DecodeControl>,
) -> Result<Image, Error> {
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::decode_frame(bytes, index, options, control.as_ref())?.ok_or(NO_SEQUENCE);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::decode_frame(bytes, index, options, control.as_ref())?.ok_or(NO_SEQUENCE);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::sequence::decode_sequence_frame_heif(bytes, index, options, control)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = (index, options, control);
        Err(format::no_heif(bytes))
    }
}

/// Decodes the primary image of a file from a reader (`Read + Seek`).
fn decode_reader_primary<R: Read + Seek, S: Sample>(
    #[cfg_attr(
        not(any(feature = "webp", feature = "tiff", feature = "png")),
        allow(unused_mut)
    )]
    mut reader: R,
    options: &Options,
    control: Option<&DecodeControl>,
    color: OutputColor<'_>,
) -> Result<Image<S>, ReadError> {
    if let Some(c) = control {
        c.check()?;
    }
    #[cfg(not(feature = "color"))]
    if matches!(color, OutputColor::ColorRequired(_)) {
        let _ = (&mut reader, options);
        return Err(format::no_color().into());
    }
    #[cfg(feature = "webp")]
    if let Some(bytes) = webp::read(&mut reader)? {
        return Ok(webp::decode(&bytes, options, color)?);
    }
    #[cfg(feature = "tiff")]
    if let Some(bytes) = tiff::read(&mut reader)? {
        return Ok(tiff::decode(&bytes, options, color)?);
    }
    #[cfg(feature = "png")]
    if let Some(bytes) = png::read(&mut reader)? {
        return Ok(png::decode(&bytes, options, color)?);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_primary_heif(reader, options, control, color)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let lead = format::peek(&mut reader)?;
        let _ = (options, color);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode`], reading the file from `reader` (`Read + Seek`).
///
/// Files that contain only an image sequence track (without a `meta` box) return
/// [`ReadError::Heif`] wrapping [`Error::Unsupported`] pointing to [`decode_sequence_reader`] /
/// [`decode_sequence_reader_frame`].
pub fn decode_reader<R: Read + Seek>(reader: R) -> Result<Image, ReadError> {
    decode_reader_with_options(reader, &Options::default())
}

/// Like [`decode_with_options`], reading the file from `reader`.
pub fn decode_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image, ReadError> {
    decode_reader_primary(reader, options, None, OutputColor::Coded)
}

/// Like [`decode_with_control`], reading the file from `reader`.
pub fn decode_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    decode_reader_primary(reader, options, Some(control), OutputColor::Coded)
}

/// Like [`decode_rgba8`], reading the file from `reader`.
pub fn decode_reader_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    decode_reader_primary(reader, options, None, OutputColor::Coded)
}

/// Like [`decode_rgba8_with_control`], reading from `reader`.
pub fn decode_reader_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    decode_reader_primary(reader, options, Some(control), OutputColor::Coded)
}

/// Like [`decode_srgb_rgba8`], reading only the container and primary image items from `reader`
/// and converting the result to sRGB (honouring [`Options::fallback_to_coded_color`]).
pub fn decode_reader_srgb_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    decode_reader_primary(reader, options, None, OutputColor::SRGB)
}

/// Like [`decode_srgb_with_control`], reading from `reader`.
pub fn decode_reader_srgb_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    decode_reader_primary(reader, options, Some(control), OutputColor::SRGB)
}

/// Like [`decode_srgb_rgba8_with_control`], reading from `reader`.
pub fn decode_reader_srgb_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    decode_reader_primary(reader, options, Some(control), OutputColor::SRGB)
}

/// Like [`decode_region`], reading only the container and intersecting grid tiles from `reader`.
pub fn decode_reader_region<R: Read + Seek>(reader: R, region: Region) -> Result<Image, ReadError> {
    decode_reader_region_with_options(reader, region, &Options::default())
}

/// Like [`decode_region_with_options`], reading only the container and intersecting grid tiles
/// from `reader`.
pub fn decode_reader_region_with_options<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image, ReadError> {
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_region_heif(reader, region, options, None)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_region_with_control`], reading only the container and intersecting grid tiles
/// from `reader`.
pub fn decode_reader_region_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    control.check()?;
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_region_heif(reader, region, options, Some(control))
    }
    #[cfg(not(feature = "_heif"))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_region_rgba8`], reading only the container and intersecting grid tiles from
/// `reader`.
pub fn decode_reader_region_rgba8<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_region_heif(reader, region, options, None)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_region_rgba8_with_control`], reading only the container and intersecting grid
/// tiles from `reader`.
pub fn decode_reader_region_rgba8_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_region_heif(reader, region, options, Some(control))
    }
    #[cfg(not(feature = "_heif"))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_region_srgb`], reading only the container and intersecting grid tiles from
/// `reader`.
pub fn decode_reader_region_srgb<R: Read + Seek>(
    reader: R,
    region: Region,
) -> Result<Image, ReadError> {
    decode_reader_region_srgb_with_options(reader, region, &Options::default())
}

/// Like [`decode_reader_region_srgb_with_options`], reading only the container and intersecting
/// grid tiles from `reader`.
pub fn decode_reader_region_srgb_with_options<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image, ReadError> {
    #[cfg(not(feature = "color"))]
    {
        let _ = (reader, region, options);
        Err(format::no_color().into())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        crate::heif::reader::decode_region_srgb_heif(reader, region, options, None)
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_region_srgb_rgba8`], reading only the container and intersecting grid tiles from
/// `reader`.
pub fn decode_reader_region_srgb_rgba8<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    #[cfg(not(feature = "color"))]
    {
        let _ = (reader, region, options);
        Err(format::no_color().into())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        crate::heif::reader::decode_region_srgb_heif(reader, region, options, None)
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_region_srgb_rgba8_with_control`], reading only the container and intersecting
/// grid tiles from `reader`.
pub fn decode_reader_region_srgb_rgba8_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    #[cfg(not(feature = "color"))]
    {
        let _ = (reader, region, options);
        Err(format::no_color().into())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        crate::heif::reader::decode_region_srgb_heif(reader, region, options, Some(control))
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options);
        Err(format::no_heif(&lead).into())
    }
}

fn decode_reader_preview_impl<R: Read + Seek>(
    #[cfg_attr(
        not(any(feature = "webp", feature = "tiff", feature = "png")),
        allow(unused_mut)
    )]
    mut reader: R,
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, ReadError> {
    if let Some(c) = control {
        c.check()?;
    }
    if options.to_srgb && !cfg!(feature = "color") {
        return Err(format::no_color().into());
    }
    #[cfg(feature = "webp")]
    if let Some(bytes) = webp::read(&mut reader)? {
        return Ok(webp::decode_preview(&bytes, options)?);
    }
    #[cfg(feature = "tiff")]
    if let Some(bytes) = tiff::read(&mut reader)? {
        return Ok(tiff::decode_preview(&bytes, options)?);
    }
    #[cfg(feature = "png")]
    if let Some(bytes) = png::read(&mut reader)? {
        return Ok(png::decode_preview(&bytes, options)?);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_preview_heif(reader, options, control)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let lead = format::peek(&mut reader)?;
        let _ = options;
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_preview_rgba8`], reading only the container and primary image items from
/// `reader`.
pub fn decode_reader_preview_rgba8<R: Read + Seek>(
    reader: R,
    options: &PreviewOptions,
) -> Result<Image<u8>, ReadError> {
    decode_reader_preview_impl(reader, options, None)
}

/// Like [`decode_reader_preview_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_reader_preview_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &PreviewOptions,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    decode_reader_preview_impl(reader, options, Some(control))
}

/// Like [`decode_thumbnail`], reading only the container and the smallest supported embedded
/// thumbnail (`thmb`) item from `reader`, or returning `None` without reading the primary image
/// bitstream when the file has no thumbnail.
///
/// JPEG thumbnails are used only without others, as there.
pub fn decode_thumbnail_reader<R: Read + Seek>(reader: R) -> Result<Option<Image>, ReadError> {
    decode_thumbnail_reader_with_options(reader, &Options::default())
}

/// Like [`decode_thumbnail_reader`], with decoding [`Options`].
pub fn decode_thumbnail_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Option<Image>, ReadError> {
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_thumbnail_heif(reader, options, false)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = options;
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_thumbnail_reader_with_options`], converting the thumbnail to 8-bit sRGB.
pub fn decode_thumbnail_reader_srgb_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Option<Image<u8>>, ReadError> {
    #[cfg(not(feature = "color"))]
    {
        let _ = (reader, options);
        Err(format::no_color().into())
    }
    #[cfg(all(feature = "color", feature = "_heif"))]
    {
        crate::heif::reader::decode_thumbnail_heif(reader, options, true)
    }
    #[cfg(all(feature = "color", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = options;
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`read_metadata`](crate::read_metadata), reading only the container and the metadata
/// items from `reader`.
pub fn read_metadata_reader<R: Read + Seek>(
    #[cfg_attr(
        not(any(feature = "webp", feature = "tiff", feature = "png")),
        allow(unused_mut)
    )]
    mut reader: R,
) -> Result<Metadata, ReadError> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = &mut reader;
        Err(format::no_metadata().into())
    }
    #[cfg(feature = "metadata")]
    {
        #[cfg(feature = "webp")]
        if let Some(bytes) = webp::read(&mut reader)? {
            return Ok(webp::read_metadata(&bytes)?);
        }
        #[cfg(feature = "tiff")]
        if let Some(bytes) = tiff::read(&mut reader)? {
            return Ok(tiff::read_metadata(&bytes)?);
        }
        #[cfg(feature = "png")]
        if let Some(bytes) = png::read(&mut reader)? {
            return Ok(png::read_metadata(&bytes)?);
        }
        #[cfg(feature = "_heif")]
        {
            crate::heif::reader::read_metadata_heif(reader)
        }
        #[cfg(not(feature = "_heif"))]
        {
            let lead = format::peek(&mut reader)?;
            Err(format::no_heif(&lead).into())
        }
    }
}

/// Like [`read_gain_map_with_options`](crate::read_gain_map_with_options), reading only the
/// container, HDR gain map item (`tmap` or Apple `hdrgainmap`), and its metadata from `reader`,
/// without reading the primary image bitstream.
pub fn read_gain_map_reader<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Option<GainMap>, ReadError> {
    #[cfg(not(feature = "hdr"))]
    {
        let _ = (reader, options);
        Err(format::no_hdr().into())
    }
    #[cfg(all(feature = "hdr", feature = "_heif"))]
    {
        crate::heif::reader::read_gain_map_heif(reader, options)
    }
    #[cfg(all(feature = "hdr", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = options;
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`read_info`], reading only the container headers and small derived-item descriptors from
/// `reader`, without reading image bitstreams or thumbnails (but the first bytes of AV1 ones,
/// when only they describe the image).
pub fn read_info_reader<R: Read + Seek>(reader: R) -> Result<ImageInfo, ReadError> {
    read_info_reader_inner(reader, false)
}

/// Like [`read_info_reader`], requiring a primary still image item and skipping `moov`.
#[cfg(feature = "image")]
pub(crate) fn read_still_info_reader<R: Read + Seek>(reader: R) -> Result<ImageInfo, ReadError> {
    read_info_reader_inner(reader, true)
}

fn read_info_reader_inner<R: Read + Seek>(
    #[cfg_attr(
        not(any(feature = "webp", feature = "tiff", feature = "png")),
        allow(unused_mut)
    )]
    mut reader: R,
    require_primary: bool,
) -> Result<ImageInfo, ReadError> {
    #[cfg(feature = "webp")]
    if !require_primary && let Some(bytes) = webp::read(&mut reader)? {
        return Ok(webp::read_info(&bytes)?);
    }
    #[cfg(feature = "tiff")]
    if !require_primary && let Some(bytes) = tiff::read(&mut reader)? {
        return Ok(tiff::read_info(&bytes)?);
    }
    #[cfg(feature = "png")]
    if !require_primary && let Some(bytes) = png::read(&mut reader)? {
        return Ok(png::read_info(&bytes)?);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::read_info_heif(reader, require_primary)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let _ = require_primary;
        let lead = format::peek(&mut reader)?;
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_hdr`](crate::decode_hdr), reading only the container headers, primary image,
/// and gain map items from `reader`.
pub fn decode_hdr_reader<R: Read + Seek>(reader: R) -> Result<HdrImage, ReadError> {
    decode_hdr_reader_with_options(reader, &Options::default(), APPLE_MAX_HEADROOM)
}

/// Like [`decode_hdr_with_options`](crate::decode_hdr_with_options), reading from `reader`.
pub fn decode_hdr_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
    max_headroom: f32,
) -> Result<HdrImage, ReadError> {
    #[cfg(not(feature = "hdr"))]
    {
        let _ = (reader, options, max_headroom);
        Err(format::no_hdr().into())
    }
    #[cfg(all(feature = "hdr", feature = "_heif"))]
    {
        crate::heif::reader::decode_hdr_heif(reader, options, max_headroom, None, None)
    }
    #[cfg(all(feature = "hdr", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (options, max_headroom);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_hdr_with_control`](crate::decode_hdr_with_control), reading from `reader`.
pub fn decode_hdr_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    max_headroom: f32,
    control: &DecodeControl,
) -> Result<HdrImage, ReadError> {
    control.check()?;
    #[cfg(not(feature = "hdr"))]
    {
        let _ = (reader, options, max_headroom);
        Err(format::no_hdr().into())
    }
    #[cfg(all(feature = "hdr", feature = "_heif"))]
    {
        crate::heif::reader::decode_hdr_heif(reader, options, max_headroom, None, Some(control))
    }
    #[cfg(all(feature = "hdr", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (options, max_headroom);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_hdr_region`](crate::decode_hdr_region), reading only the intersecting base grid
/// tiles and gain map from `reader`.
pub fn decode_hdr_reader_region<R: Read + Seek>(
    reader: R,
    region: Region,
) -> Result<HdrImage, ReadError> {
    decode_hdr_reader_region_with_options(reader, region, &Options::default(), APPLE_MAX_HEADROOM)
}

/// Like [`decode_hdr_region_with_options`](crate::decode_hdr_region_with_options), reading from
/// `reader`.
pub fn decode_hdr_reader_region_with_options<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    max_headroom: f32,
) -> Result<HdrImage, ReadError> {
    #[cfg(not(feature = "hdr"))]
    {
        let _ = (reader, region, options, max_headroom);
        Err(format::no_hdr().into())
    }
    #[cfg(all(feature = "hdr", feature = "_heif"))]
    {
        crate::heif::reader::decode_hdr_heif(reader, options, max_headroom, Some(region), None)
    }
    #[cfg(all(feature = "hdr", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options, max_headroom);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`decode_hdr_region_with_control`](crate::decode_hdr_region_with_control), reading from
/// `reader`.
pub fn decode_hdr_reader_region_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    max_headroom: f32,
    control: &DecodeControl,
) -> Result<HdrImage, ReadError> {
    control.check()?;
    #[cfg(not(feature = "hdr"))]
    {
        let _ = (reader, region, options, max_headroom);
        Err(format::no_hdr().into())
    }
    #[cfg(all(feature = "hdr", feature = "_heif"))]
    {
        crate::heif::reader::decode_hdr_heif(
            reader,
            options,
            max_headroom,
            Some(region),
            Some(control),
        )
    }
    #[cfg(all(feature = "hdr", not(feature = "_heif")))]
    {
        let mut reader = reader;
        let lead = format::peek(&mut reader)?;
        let _ = (region, options, max_headroom);
        Err(format::no_heif(&lead).into())
    }
}

/// Like [`read_sequence`], reading only `ftyp` and `moov` from `reader` without buffering `mdat`.
pub fn read_sequence_reader<R: Read + Seek>(
    #[cfg_attr(
        not(any(feature = "webp", feature = "tiff", feature = "png")),
        allow(unused_mut)
    )]
    mut reader: R,
) -> Result<Option<SequenceInfo>, ReadError> {
    #[cfg(feature = "webp")]
    if let Some(bytes) = webp::read(&mut reader)? {
        return Ok(webp::read_sequence(&bytes)?);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(&format::peek(&mut reader)?) {
        return Ok(None);
    }
    #[cfg(feature = "png")]
    if let Some(bytes) = png::read(&mut reader)? {
        return Ok(png::read_sequence(&bytes)?);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::read_sequence_heif(reader)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let lead = format::peek(&mut reader)?;
        Err(format::no_heif(&lead).into())
    }
}

/// Streaming decoder for an image sequence (`.heics` / `.avis`) reading sample payloads lazily
/// from a `Read + Seek` source without buffering the entire file. WebP and PNG files,
/// whose animations are much smaller, are read whole at first.
pub struct SequenceReader<R>(ReaderFrames<R>);

enum ReaderFrames<R> {
    #[cfg(feature = "_heif")]
    Track(Box<crate::heif::reader::TrackReader<R>>),
    #[cfg(feature = "webp")]
    WebP(webp::Frames),
    #[cfg(feature = "png")]
    Png(png::Frames<'static>),
    #[cfg(not(feature = "_heif"))]
    _Empty(std::convert::Infallible, std::marker::PhantomData<R>),
}

impl<R> std::fmt::Debug for SequenceReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(not(any(feature = "_heif", feature = "webp", feature = "png")))]
        {
            let _ = f;
            match self.0 {
                ReaderFrames::_Empty(never, _) => match never {},
            }
        }
        #[cfg(any(feature = "_heif", feature = "webp", feature = "png"))]
        {
            let mut debug = f.debug_struct("SequenceReader");
            match &self.0 {
                #[cfg(feature = "_heif")]
                ReaderFrames::Track(frames) => {
                    let (track_id, next) = frames.debug_fields();
                    debug.field("track_id", &track_id).field("next", &next)
                }
                #[cfg(feature = "webp")]
                ReaderFrames::WebP(frames) => debug.field("len", &frames.len()),
                #[cfg(feature = "png")]
                ReaderFrames::Png(frames) => debug.field("len", &frames.len()),
                #[cfg(not(feature = "_heif"))]
                ReaderFrames::_Empty(never, _) => match *never {},
            };
            debug.finish_non_exhaustive()
        }
    }
}

impl<R: Read + Seek> SequenceReader<R> {
    fn open(
        #[cfg_attr(not(any(feature = "webp", feature = "png")), allow(unused_mut))] mut reader: R,
        options: &Options,
        control: Option<&DecodeControl>,
    ) -> Result<Self, ReadError> {
        if let Some(c) = control {
            c.check()?;
        }
        #[cfg(feature = "webp")]
        if let Some(bytes) = webp::read(&mut reader)? {
            let frames = webp::Frames::new(&bytes, options, control)?;
            return Ok(Self(ReaderFrames::WebP(
                frames.ok_or_else(no_sequence_unsupported)?,
            )));
        }
        #[cfg(feature = "png")]
        if let Some(bytes) = png::read(&mut reader)? {
            let frames = png::Frames::new(bytes, options, control)?;
            return Ok(Self(ReaderFrames::Png(
                frames.ok_or_else(no_sequence_unsupported)?,
            )));
        }
        #[cfg(feature = "_heif")]
        {
            let frames = crate::heif::reader::open_track_reader(reader, options, control.cloned())?;
            Ok(Self(ReaderFrames::Track(Box::new(frames))))
        }
        #[cfg(not(feature = "_heif"))]
        {
            let lead = format::peek(&mut reader)?;
            let _ = options;
            Err(format::no_heif(&lead).into())
        }
    }

    /// Total number of frames in display order.
    pub fn len(&self) -> usize {
        match &self.0 {
            #[cfg(feature = "_heif")]
            ReaderFrames::Track(frames) => frames.len(),
            #[cfg(feature = "webp")]
            ReaderFrames::WebP(frames) => frames.len(),
            #[cfg(feature = "png")]
            ReaderFrames::Png(frames) => frames.len(),
            #[cfg(not(feature = "_heif"))]
            ReaderFrames::_Empty(never, _) => match *never {},
        }
    }

    /// Whether the sequence has no frames.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<R: Read + Seek> Iterator for SequenceReader<R> {
    type Item = Result<Image, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            #[cfg(feature = "_heif")]
            ReaderFrames::Track(frames) => frames.next(),
            #[cfg(feature = "webp")]
            ReaderFrames::WebP(frames) => frames.next().map(|frame| Ok(frame?)),
            #[cfg(feature = "png")]
            ReaderFrames::Png(frames) => frames.next().map(|frame| Ok(frame?)),
            #[cfg(not(feature = "_heif"))]
            ReaderFrames::_Empty(never, _) => match *never {},
        }
    }
}

/// Like [`decode_sequence`], streaming samples lazily from `reader`.
pub fn decode_sequence_reader<R: Read + Seek>(reader: R) -> Result<SequenceReader<R>, ReadError> {
    decode_sequence_reader_with_options(reader, &Options::default())
}

/// Like [`decode_sequence_with_options`], streaming samples lazily from `reader`.
pub fn decode_sequence_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<SequenceReader<R>, ReadError> {
    SequenceReader::open(reader, options, None)
}

/// Like [`decode_sequence_with_control`], streaming samples lazily from `reader`.
pub fn decode_sequence_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceReader<R>, ReadError> {
    SequenceReader::open(reader, options, Some(control))
}

/// Like [`decode_sequence_frame`], reading only the keyframe-to-target samples from `reader`.
pub fn decode_sequence_reader_frame<R: Read + Seek>(
    reader: R,
    index: usize,
) -> Result<Image, ReadError> {
    decode_sequence_reader_frame_with_options(reader, index, &Options::default())
}

/// Like [`decode_sequence_frame_with_options`], reading from `reader`.
pub fn decode_sequence_reader_frame_with_options<R: Read + Seek>(
    reader: R,
    index: usize,
    options: &Options,
) -> Result<Image, ReadError> {
    decode_sequence_reader_frame_inner(reader, index, options, None)
}

/// Like [`decode_sequence_frame_with_control`], reading from `reader`.
pub fn decode_sequence_reader_frame_with_control<R: Read + Seek>(
    reader: R,
    index: usize,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    control.check()?;
    decode_sequence_reader_frame_inner(reader, index, options, Some(control.clone()))
}

fn decode_sequence_reader_frame_inner<R: Read + Seek>(
    #[cfg_attr(not(any(feature = "webp", feature = "png")), allow(unused_mut))] mut reader: R,
    index: usize,
    options: &Options,
    control: Option<DecodeControl>,
) -> Result<Image, ReadError> {
    #[cfg(feature = "webp")]
    if let Some(bytes) = webp::read(&mut reader)? {
        let frame = webp::decode_frame(&bytes, index, options, control.as_ref())?;
        return Ok(frame.ok_or_else(no_sequence_unsupported)?);
    }
    #[cfg(feature = "png")]
    if let Some(bytes) = png::read(&mut reader)? {
        let frame = png::decode_frame(&bytes, index, options, control.as_ref())?;
        return Ok(frame.ok_or_else(no_sequence_unsupported)?);
    }
    #[cfg(feature = "_heif")]
    {
        crate::heif::reader::decode_sequence_frame_heif(reader, index, options, control)
    }
    #[cfg(not(feature = "_heif"))]
    {
        let lead = format::peek(&mut reader)?;
        let _ = (index, options, control);
        Err(format::no_heif(&lead).into())
    }
}
