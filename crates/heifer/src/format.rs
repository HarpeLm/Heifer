//! Format-agnostic types, sniffing, colour dispatch and helpers shared across image formats.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
#[cfg(not(feature = "color"))]
use std::marker::PhantomData;

#[cfg(feature = "_heif")]
use heifer_isobmff::HeifFile;

#[cfg(all(
    feature = "color",
    any(feature = "_heif", feature = "tiff", feature = "webp", feature = "png")
))]
use crate::DecodeControl;
use crate::Error;
#[cfg(any(
    feature = "webp",
    feature = "tiff",
    feature = "png",
    all(feature = "color", feature = "_heif")
))]
use crate::Image;
#[cfg(any(
    feature = "_heif",
    feature = "image",
    feature = "tiff",
    feature = "webp",
    feature = "png"
))]
use crate::Sample;

/// Limits protecting against malicious files.
#[cfg(any(
    feature = "_heif",
    feature = "image",
    feature = "tiff",
    feature = "webp",
    feature = "png"
))]
pub(crate) const MAX_PIXELS: u64 = 1 << 28;
#[cfg(feature = "_heif")]
pub(crate) const MAX_DEPTH: u32 = 4;
/// Derived images (`grid`, `iovl`, `iden`) may decode at most this multiple of `max_pixels`
/// across their walk (overlay canvases and inputs count together).
#[cfg(any(feature = "_heif", feature = "tiff"))]
pub(crate) const DERIVED_PIXEL_MULTIPLIER: u64 = 3;

/// Error when colour management is requested without the `color` feature.
pub(crate) fn no_color() -> Error {
    Error::Unsupported("colour conversion requires the `color` feature".into())
}

/// Error when metadata access or editing is requested without the `metadata` feature.
#[cfg(any(
    not(feature = "metadata"),
    all(feature = "_heif", not(feature = "metadata"))
))]
pub(crate) fn no_metadata() -> Error {
    Error::Unsupported("metadata support requires the `metadata` feature".into())
}

/// Error when HDR decoding or encoding is requested without the `hdr` feature.
#[cfg(not(feature = "hdr"))]
pub(crate) fn no_hdr() -> Error {
    Error::Unsupported("HDR support requires the `hdr` feature".into())
}

/// A four-character box or format type, e.g. `ftyp`, `meta`, `WEBP`, `TIFF`, `PNG `.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCC(pub [u8; 4]);

impl fmt::Display for FourCC {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &b in &self.0 {
            if b.is_ascii_graphic() || b == b' ' {
                write!(f, "{}", b as char)?;
            } else {
                write!(f, "\\x{b:02x}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for FourCC {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FourCC(\"{self}\")")
    }
}

#[cfg(feature = "_heif")]
impl From<heifer_isobmff::FourCC> for FourCC {
    fn from(value: heifer_isobmff::FourCC) -> Self {
        Self(value.0)
    }
}

#[cfg(feature = "_heif")]
impl From<FourCC> for heifer_isobmff::FourCC {
    fn from(value: FourCC) -> Self {
        Self(value.0)
    }
}

/// Content light level information (`clli`, ISO/IEC 14496-12 / CTA-861.3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContentLightLevel {
    /// Maximum light level of any single pixel (`max_content_light_level`), in cd/m².
    pub max_content_light_level: u16,
    /// Maximum frame-average light level (`max_pic_average_light_level`), in cd/m².
    pub max_pic_average_light_level: u16,
}

impl ContentLightLevel {
    /// Creates a `clli` payload from `max_content_light_level` and `max_pic_average_light_level`.
    pub const fn new(max_content_light_level: u16, max_pic_average_light_level: u16) -> Self {
        Self {
            max_content_light_level,
            max_pic_average_light_level,
        }
    }
}

#[cfg(feature = "_heif")]
impl From<heifer_isobmff::ContentLightLevel> for ContentLightLevel {
    fn from(value: heifer_isobmff::ContentLightLevel) -> Self {
        Self::new(
            value.max_content_light_level,
            value.max_pic_average_light_level,
        )
    }
}

#[cfg(feature = "_heif")]
impl From<ContentLightLevel> for heifer_isobmff::ContentLightLevel {
    fn from(value: ContentLightLevel) -> Self {
        Self::new(
            value.max_content_light_level,
            value.max_pic_average_light_level,
        )
    }
}

/// Mastering display colour volume (`mdcv`, SMPTE ST 2086 / ISO/IEC 14496-12).
///
/// Chromaticities are encoded in units of 0.00002 (multiplied by 50 000); luminances are encoded
/// in units of 0.0001 cd/m² (multiplied by 10 000).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MasteringDisplayColourVolume {
    /// Display primaries `(x, y)` as coded in the box.
    pub display_primaries: [(u16, u16); 3],
    /// White point chromaticity `(x, y)`.
    pub white_point: (u16, u16),
    /// Maximum display mastering luminance, in units of 0.0001 cd/m².
    pub max_display_mastering_luminance: u32,
    /// Minimum display mastering luminance, in units of 0.0001 cd/m².
    pub min_display_mastering_luminance: u32,
}

impl MasteringDisplayColourVolume {
    /// Creates an `mdcv` payload.
    pub const fn new(
        display_primaries: [(u16, u16); 3],
        white_point: (u16, u16),
        max_display_mastering_luminance: u32,
        min_display_mastering_luminance: u32,
    ) -> Self {
        Self {
            display_primaries,
            white_point,
            max_display_mastering_luminance,
            min_display_mastering_luminance,
        }
    }
}

#[cfg(feature = "_heif")]
impl From<heifer_isobmff::MasteringDisplayColourVolume> for MasteringDisplayColourVolume {
    fn from(value: heifer_isobmff::MasteringDisplayColourVolume) -> Self {
        Self::new(
            value.display_primaries,
            value.white_point,
            value.max_display_mastering_luminance,
            value.min_display_mastering_luminance,
        )
    }
}

#[cfg(feature = "_heif")]
impl From<MasteringDisplayColourVolume> for heifer_isobmff::MasteringDisplayColourVolume {
    fn from(value: MasteringDisplayColourVolume) -> Self {
        Self::new(
            value.display_primaries,
            value.white_point,
            value.max_display_mastering_luminance,
            value.min_display_mastering_luminance,
        )
    }
}

/// Whether an ICC profile can describe the pixels of an image: it is not empty, nor for another
/// colour space than RGB or gray, such as the CMYK of a file made for printing. Data that are not
/// an ICC profile count as one, so that who applies them gets an error.
#[cfg(any(
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder"
))]
pub(crate) fn is_image_profile(icc: &[u8]) -> bool {
    let is_icc = icc.get(36..40) == Some(b"acsp");
    !icc.is_empty() && (!is_icc || matches!(&icc[16..20], b"RGB " | b"GRAY"))
}

/// ICC rendering intent used when converting to a custom output ICC profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderingIntent {
    /// Perceptual (`B2A0`).
    Perceptual,
    /// Relative colorimetric (`B2A1`).
    #[default]
    RelativeColorimetric,
    /// Saturation (`B2A2`).
    Saturation,
    /// Absolute colorimetric (`B2A1` without D50 white-point scaling).
    AbsoluteColorimetric,
}

/// Linear sRGB (D65) to linear Display P3 (D65).
pub(crate) const SRGB_TO_DISPLAY_P3: [[f32; 3]; 3] = [
    [0.822_462, 0.177_538, 0.0],
    [0.033_194, 0.966_806, 0.0],
    [0.017_083, 0.072_397, 0.910_520],
];

/// Converts linear sRGB (D65) to linear Display P3 (D65).
pub(crate) fn srgb_to_display_p3_linear(rgb: [f32; 3]) -> [f32; 3] {
    [
        SRGB_TO_DISPLAY_P3[0][0] * rgb[0]
            + SRGB_TO_DISPLAY_P3[0][1] * rgb[1]
            + SRGB_TO_DISPLAY_P3[0][2] * rgb[2],
        SRGB_TO_DISPLAY_P3[1][0] * rgb[0]
            + SRGB_TO_DISPLAY_P3[1][1] * rgb[1]
            + SRGB_TO_DISPLAY_P3[1][2] * rgb[2],
        SRGB_TO_DISPLAY_P3[2][0] * rgb[0]
            + SRGB_TO_DISPLAY_P3[2][1] * rgb[1]
            + SRGB_TO_DISPLAY_P3[2][2] * rgb[2],
    ]
}

/// The sRGB transfer function, linear light to encoded value.
pub(crate) fn linear_to_srgb(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// The colours to give a decoded image.
// Without any image format feature, nothing inspects `Space` or `Profile`.
#[cfg(feature = "color")]
#[cfg_attr(
    not(any(feature = "_heif", feature = "webp", feature = "tiff", feature = "png")),
    allow(dead_code)
)]
#[derive(Clone, Copy)]
pub(crate) enum OutputColor<'a> {
    /// Those of the file.
    Coded,
    Space(crate::color::TargetColorSpace),
    /// Those of a profile, with black point compensation or not.
    Profile(&'a crate::color::OutputProfile, bool),
}

#[cfg(feature = "color")]
impl OutputColor<'_> {
    pub(crate) const SRGB: Self = Self::Space(crate::color::TargetColorSpace::Srgb);
}

/// The colours to give a decoded image when colour management is disabled.
#[cfg(not(feature = "color"))]
#[derive(Clone, Copy)]
pub(crate) enum OutputColor<'a> {
    /// Those of the file.
    Coded,
    /// Colour conversion requested without the `color` feature.
    ColorRequired(PhantomData<&'a ()>),
}

#[cfg(not(feature = "color"))]
impl OutputColor<'_> {
    pub(crate) const SRGB: Self = Self::ColorRequired(PhantomData);
}

/// Converts an image from its ICC profile to `color`.
#[cfg(all(
    feature = "color",
    any(feature = "tiff", feature = "webp", feature = "png")
))]
pub(crate) fn convert_icc<S: Sample>(
    icc: &[u8],
    image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    convert_icc_controlled(icc, image, options, color, None)
}

#[cfg(all(
    feature = "color",
    any(feature = "_heif", feature = "tiff", feature = "webp", feature = "png")
))]
pub(crate) fn convert_icc_controlled<S: Sample>(
    icc: &[u8],
    #[cfg_attr(not(feature = "color"), allow(unused_mut))] mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
    control: Option<&DecodeControl>,
) -> Result<Image<S>, Error> {
    if matches!(color, OutputColor::Coded) {
        return Ok(image);
    }
    #[cfg(not(feature = "color"))]
    {
        let _ = (icc, options, control, &mut image);
        Err(no_color())
    }
    #[cfg(feature = "color")]
    {
        use crate::control::ControlExt as _;
        if let Some(c) = control {
            c.check()?;
        }
        let threads = options.threads();
        match crate::color::Profile::parse(icc) {
            Ok(profile) => match color {
                OutputColor::Coded => {}
                OutputColor::Space(target) => {
                    profile.to_target_controlled(&mut image, target, threads, control)?;
                }
                OutputColor::Profile(output, bpc) => {
                    profile.to_output_profile_controlled(&mut image, output, bpc, control)?;
                }
            },
            Err(Error::Unsupported(_)) if options.fallback_to_coded_color => {}
            Err(e) => return Err(e),
        }
        Ok(image)
    }
}

/// Rectangular pixel region in post-transform display coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Region {
    /// Left edge in pixels (from the left of the display image).
    pub x: u32,
    /// Top edge in pixels (from the top of the display image).
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Region {
    /// Creates a region at `(x, y)` of size `width × height`.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Decoding options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Maximum number of threads used to decode grid tiles, and the groups of pictures of an
    /// image sequence, in parallel. `0` uses all available cores; `1` decodes sequentially.
    pub max_threads: usize,
    /// Maximum size, in pixels, of any decoded or assembled image (protects against malicious
    /// files). `0` means the default, 2^28 pixels (e.g. a 16384×16384 image).
    pub max_pixels: u64,
    /// Optional byte budget for the pixel buffers of the decoded image and of the images it is
    /// made of (tiles, overlay layers, alpha plane). `0` means no extra byte cap beyond
    /// [`max_pixels`](Self::max_pixels).
    ///
    /// A HEIF image takes 4 bytes per pixel at 8-bit `rgba8` / preview entry points and 8 at
    /// 16-bit ones, and those of its parts that are held with it as much: a photo made of tiles
    /// counts its canvas and one tile. Linear HDR output takes 12 more. Image sequences, WebP,
    /// TIFF and PNG images count three times their size. Internal codec scratch/DPB buffers and
    /// concurrent worker threads can allocate additional memory; pair with `with_max_threads(1)`
    /// when strict peak-RAM control matters.
    ///
    /// Beyond the budget, decoding fails with [`Error::LimitExceeded`].
    pub max_memory_bytes: u64,
    /// When `true`, sRGB-converting entry points ([`decode_srgb_with_options`](crate::decode_srgb_with_options),
    /// [`decode_srgb_rgba8`](crate::decode_srgb_rgba8), [`decode_reader_srgb_rgba8`](crate::decode_reader_srgb_rgba8),
    /// [`decode_all_srgb_rgba8`](crate::decode_all_srgb_rgba8), [`decode_preview_rgba8`](crate::decode_preview_rgba8))
    /// return the already-decoded image as coded instead of failing with [`Error::Unsupported`] if
    /// its ICC profile or `nclx` colour space cannot be converted to sRGB (for example an XYZ-input
    /// ICC profile). Defaults to `false`.
    pub fallback_to_coded_color: bool,
}

/// Construction methods: they keep working when new options are added, unlike a struct
/// literal, so prefer them to setting the fields directly.
///
/// ```
/// let options = heifer::Options::new().with_max_threads(1).with_max_pixels(1 << 24);
/// assert_eq!((options.max_threads, options.max_pixels), (1, 1 << 24));
/// ```
impl Options {
    /// The default options: all cores, the default size limit, strict sRGB conversion.
    pub const fn new() -> Self {
        Self {
            max_threads: 0,
            max_pixels: 0,
            max_memory_bytes: 0,
            fallback_to_coded_color: false,
        }
    }

    /// Sets [`max_threads`](Self::max_threads): `0` uses all available cores.
    #[must_use]
    pub const fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }

    /// Sets [`max_pixels`](#structfield.max_pixels): `0` means the default limit.
    #[must_use]
    pub const fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.max_pixels = max_pixels;
        self
    }

    /// Sets [`max_memory_bytes`](Self::max_memory_bytes): `0` means no extra memory cap beyond
    /// [`max_pixels`](Self::max_pixels).
    #[must_use]
    pub const fn with_max_memory_bytes(mut self, max_memory_bytes: u64) -> Self {
        self.max_memory_bytes = max_memory_bytes;
        self
    }

    /// Sets [`fallback_to_coded_color`](Self::fallback_to_coded_color).
    #[must_use]
    pub const fn with_fallback_to_coded_color(mut self, fallback: bool) -> Self {
        self.fallback_to_coded_color = fallback;
        self
    }
}

impl Options {
    /// Most pixels that the memory budget lets a HEIF image and what it is made of hold together.
    #[cfg(any(feature = "_heif", feature = "image"))]
    pub(crate) fn max_held<S: Sample>(&self) -> u64 {
        match self.max_memory_bytes {
            0 => u64::MAX,
            bytes => bytes / (4 * size_of::<S>() as u64),
        }
    }

    /// Most pixels of one image or canvas of a HEIF file.
    #[cfg(any(feature = "_heif", feature = "image"))]
    pub(crate) fn max_canvas_for<S: Sample>(&self) -> u64 {
        let max_pixels = match self.max_pixels {
            0 => MAX_PIXELS,
            max_pixels => max_pixels,
        };
        max_pixels.min(self.max_held::<S>())
    }

    /// The same options with `part` out of `whole` of the memory budget, for a caller that holds
    /// more than the image it decodes.
    #[cfg(all(feature = "_heif", any(feature = "hdr", feature = "color")))]
    pub(crate) fn with_memory_share(self, part: u64, whole: u64) -> Self {
        match self.max_memory_bytes {
            0 => self,
            // 0 would mean no budget.
            bytes => self.with_max_memory_bytes((bytes / whole * part).max(1)),
        }
    }

    /// Most pixels of a frame or image, with room for two more like it.
    #[cfg(any(
        feature = "_heif",
        feature = "image",
        feature = "tiff",
        feature = "webp",
        feature = "png"
    ))]
    pub(crate) fn max_pixels_for<S: Sample>(&self) -> u64 {
        let base = if self.max_pixels == 0 {
            MAX_PIXELS
        } else {
            self.max_pixels
        };
        if self.max_memory_bytes == 0 {
            base
        } else {
            let bytes_per_pixel = (4 * size_of::<S>() as u64) * 3;
            base.min(self.max_memory_bytes / bytes_per_pixel)
        }
    }

    #[cfg(any(feature = "_heif", feature = "tiff", feature = "webp", feature = "png"))]
    pub(crate) fn threads(&self) -> usize {
        let available = std::thread::available_parallelism().map_or(1, |n| n.get());
        if self.max_threads == 0 {
            available
        } else {
            self.max_threads.min(available)
        }
    }
}

/// Checks image dimensions against `max_pixels`.
#[cfg(any(feature = "_heif", feature = "image"))]
pub(crate) fn check_size(w: u32, h: u32, max_pixels: u64) -> Result<(), Error> {
    if w == 0 || h == 0 {
        return Err(Error::Invalid("image size is zero"));
    }
    if u64::from(w) * u64::from(h) > max_pixels {
        return Err(Error::LimitExceeded("image exceeds size limit"));
    }
    Ok(())
}

/// The result of [`check_file_type`], matching `libheif-rs`'s `FileTypeResult` so that a caller
/// can switch from `libheif` without changing its validation logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTypeResult {
    /// A file which `heifer` decodes, such as a HEVC-coded HEIF one (`heic`/`heix`).
    Supported,
    /// Not a HEIF file.
    No,
    /// A HEIF file whose codec `heifer` does not support (JPEG, JPEG 2000, AV1 image
    /// sequences, …).
    Unsupported,
    /// Too few bytes to decide, or a generic HEIF brand (`mif1`/`mif2`) whose codec is not
    /// known from the major brand alone.
    MayBe,
}

/// Checks the type of a file from its leading bytes, without decoding it: the equivalent of
/// `libheif`'s `heif_check_filetype`, for gating or validation before a full decode.
///
/// The first 12 bytes are enough (box size, `ftyp`, major brand), or 16 for the `mif3` brand,
/// whose next four name the codec; any more are ignored. Only the major brand is read, as in
/// `libheif`: HEVC images and image sequences (`heic`, `heix`, `hevc`, `hevx`, with the `heic`
/// feature) and AV1 images (`avif`, with the `avif` feature) are [`FileTypeResult::Supported`],
/// and a generic `mif1`/`mif2`/`msf1` file is [`FileTypeResult::MayBe`] even when it holds HEVC.
/// WebP files are [`FileTypeResult::Supported`] with the `webp` feature, and [`FileTypeResult::No`]
/// without it; the same for TIFF files and the `tiff` feature, and for PNG files and the `png`
/// feature.
///
/// ```
/// # #[cfg(feature = "heic")]
/// assert_eq!(
///     heifer::check_file_type(b"\0\0\0\x18ftypheic"),
///     heifer::FileTypeResult::Supported
/// );
/// assert_eq!(
///     heifer::check_file_type(b"\0\0\0\x18ftypavis"),
///     heifer::FileTypeResult::Unsupported
/// );
/// assert_eq!(heifer::check_file_type(b"not a heif file"), heifer::FileTypeResult::No);
/// ```
pub fn check_file_type(data: &[u8]) -> FileTypeResult {
    if data.len() < 8 {
        return FileTypeResult::MayBe;
    }
    #[cfg(feature = "webp")]
    if data.starts_with(b"RIFF") {
        return match data.get(8..12) {
            None => FileTypeResult::MayBe,
            Some(b"WEBP") => FileTypeResult::Supported,
            Some(_) => FileTypeResult::No,
        };
    }
    #[cfg(feature = "tiff")]
    if is_tiff(data) {
        return FileTypeResult::Supported;
    }
    #[cfg(feature = "png")]
    if is_png(data) {
        return FileTypeResult::Supported;
    }
    if &data[4..8] != b"ftyp" {
        return FileTypeResult::No;
    }
    if data.len() < 12 {
        return FileTypeResult::MayBe;
    }
    let mut brand = &data[8..12];
    // The minor version of a file with a `mini` box is a brand that names its codec.
    if brand == b"mif3" {
        match data.get(12..16) {
            Some(codec @ (b"heic" | b"heix" | b"avif")) => brand = codec,
            _ => return FileTypeResult::MayBe,
        }
    }
    match brand {
        // HEVC images, and HEVC image sequences.
        b"heic" | b"heix" | b"hevc" | b"hevx" if cfg!(feature = "heic") => {
            FileTypeResult::Supported
        }
        b"avif" if cfg!(feature = "avif") => FileTypeResult::Supported,
        // Generic images and sequences: the codec is not known from the brand.
        b"mif1" | b"mif2" | b"msf1" => FileTypeResult::MayBe,
        _ => FileTypeResult::Unsupported,
    }
}

/// Kind of container, inferred from its structure and `ftyp` major brand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileKind {
    /// HEVC-coded still image (`heic` / `heix`, no image sequence track).
    Heic,
    /// Generic or uncompressed HEIF still image (`mif1` / `mif2`, no image sequence track).
    Heif,
    /// Image sequence (`.heics` or MP4/HEIF file with a sequence track).
    Sequence,
    /// AV1-coded still image (`avif` brand).
    Avif,
    /// WebP file, still or animated (see [`ImageInfo::has_sequence`]). Only with the `webp`
    /// feature.
    WebP,
    /// TIFF or BigTIFF file. Only with the `tiff` feature.
    Tiff,
    /// PNG file, still or animated (see [`ImageInfo::has_sequence`]). Only with the `png` feature.
    Png,
}

impl FileKind {
    /// Short extension / format name (`"heic"`, `"heif"`, or `"heics"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Heic => "heic",
            Self::Heif => "heif",
            Self::Sequence => "heics",
            Self::Avif => "avif",
            Self::WebP => "webp",
            Self::Tiff => "tiff",
            Self::Png => "png",
        }
    }

    /// MIME media type (`"image/heic"`, `"image/heif"`, or `"image/heic-sequence"`).
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Heic => "image/heic",
            Self::Heif => "image/heif",
            Self::Sequence => "image/heic-sequence",
            Self::Avif => "image/avif",
            Self::WebP => "image/webp",
            Self::Tiff => "image/tiff",
            Self::Png => "image/png",
        }
    }
}

/// Lightweight container metadata read without decoding pixel data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImageInfo {
    /// Displayed image width in pixels, after `clap`, `irot` and `imir` transforms.
    pub width: u32,
    /// Displayed image height in pixels, after `clap`, `irot` and `imir` transforms.
    pub height: u32,
    /// Bits per colour sample of the decoded image (typically 8, 10 or 12). YCgCo-Re and
    /// YCgCo-Ro pictures are coded with 2 and 1 more.
    pub bit_depth: u8,
    /// Whether the image carries an alpha channel or transparency.
    pub has_alpha: bool,
    /// Container kind ([`FileKind::Heic`], [`FileKind::Heif`], [`FileKind::Sequence`],
    /// [`FileKind::Avif`], [`FileKind::WebP`], [`FileKind::Tiff`] or [`FileKind::Png`]).
    pub kind: FileKind,
    /// Major brand from the `ftyp` box (e.g. `heic`, `mif1`, `msf1`), `WEBP`, `TIFF` or `PNG `.
    pub major_brand: FourCC,
    /// Primary item type (e.g. `hvc1`, `grid`, `iovl`, `unci`), or sequence sample coding
    /// (`hvc1` / `hev1`) when the file has no still image. For WebP, `VP8 ` (lossy) or `VP8L`
    /// (lossless), the coding of the first frame. For TIFF, `TIFF`, and for PNG, `PNG `.
    pub item_type: FourCC,
    /// Whether the file has a still primary image item (`pitm` in `meta`).
    pub has_primary_image: bool,
    /// Whether the file contains an image sequence track (`moov`/`trak`), or is an animated
    /// WebP or PNG file.
    pub has_sequence: bool,
}

/// Options for bounded-memory preview decoding ([`decode_preview_rgba8`](crate::decode_preview_rgba8)
/// and [`decode_reader_preview_rgba8`](crate::decode_reader_preview_rgba8)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PreviewOptions {
    /// Maximum width of the returned preview, in pixels (`0` = unbounded by width).
    pub max_width: u32,
    /// Maximum height of the returned preview, in pixels (`0` = unbounded by height).
    pub max_height: u32,
    /// Base decoding options: thread count, colour fallback, and pixel limit for each tile (or
    /// for non-grid images that must be decoded whole).
    pub decode: Options,
    /// Maximum full-canvas pixels accepted for a grid image (`0` = default 2^28 pixels).
    /// Because grid tiles are decoded straight into the preview buffer, peak memory scales with
    /// a tile plus the preview rather than this canvas limit.
    pub max_canvas_pixels: u64,
    /// Whether to convert the preview to sRGB (from embedded ICC or `nclx`), honouring
    /// [`Options::fallback_to_coded_color`]. Defaults to `true`.
    pub to_srgb: bool,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl PreviewOptions {
    /// Preview options targeting at most `max_width × max_height` pixels (preserving aspect ratio
    /// and never upscaling), with sRGB conversion enabled.
    pub const fn new(max_width: u32, max_height: u32) -> Self {
        Self {
            max_width,
            max_height,
            decode: Options::new(),
            max_canvas_pixels: 0,
            to_srgb: true,
        }
    }

    /// Sets [`decode`](Self::decode).
    #[must_use]
    pub const fn with_decode_options(mut self, decode: Options) -> Self {
        self.decode = decode;
        self
    }

    /// Sets [`max_canvas_pixels`](field@Self::max_canvas_pixels): `0` means the default limit (2^28).
    #[must_use]
    pub const fn with_max_canvas_pixels(mut self, max_canvas_pixels: u64) -> Self {
        self.max_canvas_pixels = max_canvas_pixels;
        self
    }

    /// Sets [`to_srgb`](Self::to_srgb).
    #[must_use]
    pub const fn with_to_srgb(mut self, to_srgb: bool) -> Self {
        self.to_srgb = to_srgb;
        self
    }

    #[cfg(feature = "_heif")]
    pub(crate) fn max_canvas_pixels(&self) -> u64 {
        if self.max_canvas_pixels == 0 {
            MAX_PIXELS
        } else {
            self.max_canvas_pixels
        }
    }
}

/// Computes target `(width, height)` fitting within `max_w × max_h` while preserving aspect
/// ratio and never upscaling. A bound of `0` leaves that axis unconstrained.
#[cfg(any(feature = "_heif", feature = "webp", feature = "tiff", feature = "png"))]
pub(crate) fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (src_w, src_h);
    }
    let lim_w = if max_w == 0 { src_w } else { max_w.min(src_w) };
    let lim_h = if max_h == 0 { src_h } else { max_h.min(src_h) };
    if lim_w == src_w && lim_h == src_h {
        return (src_w, src_h);
    }
    // Compare lim_w / src_w against lim_h / src_h without floating-point rounding drift.
    let by_width = u64::from(lim_w) * u64::from(src_h) <= u64::from(lim_h) * u64::from(src_w);
    if by_width {
        let h = ((u64::from(src_h) * u64::from(lim_w) + u64::from(src_w) / 2) / u64::from(src_w))
            .clamp(1, u64::from(lim_h)) as u32;
        (lim_w.max(1), h)
    } else {
        let w = ((u64::from(src_w) * u64::from(lim_h) + u64::from(src_h) / 2) / u64::from(src_h))
            .clamp(1, u64::from(lim_w)) as u32;
        (w, lim_h.max(1))
    }
}

/// Area-averaging downscale of an 8-bit RGBA image matching `heif::canvas::Canvas` exactly.
#[cfg(any(feature = "webp", feature = "tiff", feature = "png"))]
pub(crate) fn shrink_preview(image: Image<u8>, options: &PreviewOptions) -> Image<u8> {
    let (dst_w, dst_h) = fit_dimensions(
        image.width,
        image.height,
        options.max_width,
        options.max_height,
    );
    if (dst_w, dst_h) == (image.width, image.height) {
        return image;
    }
    let start = |source: u32, size: u32, at: u32| -> usize {
        ((u64::from(at) * u64::from(source)).div_ceil(u64::from(size))) as usize
    };
    let (src_w, src_h) = (image.width as usize, image.height);
    let mut data = vec![0u8; dst_w as usize * dst_h as usize * 4];
    for dy in 0..dst_h {
        let y0 = start(src_h, dst_h, dy);
        let y1 = start(src_h, dst_h, dy + 1);
        for dx in 0..dst_w {
            let x0 = start(image.width, dst_w, dx);
            let x1 = start(image.width, dst_w, dx + 1);
            let count = (y1 - y0) as u64 * (x1 - x0) as u64;
            let mut sums = [0u64; 4];
            for sy in y0..y1 {
                let row = sy * src_w * 4;
                for sx in x0..x1 {
                    let px = &image.data[row + sx * 4..row + sx * 4 + 4];
                    for c in 0..4 {
                        sums[c] += u64::from(px[c]);
                    }
                }
            }
            let out = &mut data[(dy as usize * dst_w as usize + dx as usize) * 4..][..4];
            for c in 0..4 {
                out[c] = ((sums[c] + count / 2) / count) as u8;
            }
        }
    }
    Image::new(dst_w, dst_h, image.bit_depth, image.has_alpha, data)
}

/// How the samples of a depth map map to depth or disparity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DepthRepresentation {
    /// Samples are uniform in inverse Z.
    UniformInverseZ,
    /// Samples are uniform in disparity.
    UniformDisparity,
    /// Samples are uniform in Z.
    UniformZ,
    /// Disparity is coded with a non-uniform response curve.
    NonuniformDisparity,
}

impl fmt::Display for DepthRepresentation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UniformInverseZ => "uniform inverse Z",
            Self::UniformDisparity => "uniform disparity",
            Self::UniformZ => "uniform Z",
            Self::NonuniformDisparity => "non-uniform disparity",
        })
    }
}

/// Depth representation information of a depth auxiliary image.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DepthInfo {
    /// Near clipping plane, when the file gives one.
    pub z_near: Option<f64>,
    /// Far clipping plane, when the file gives one.
    pub z_far: Option<f64>,
    /// Smallest coded disparity, when the file gives one.
    pub d_min: Option<f64>,
    /// Largest coded disparity, when the file gives one.
    pub d_max: Option<f64>,
    /// How the depth map samples represent depth or disparity.
    pub representation: DepthRepresentation,
    /// View used as the disparity reference, when the file gives a disparity range.
    pub disparity_reference_view: Option<u32>,
}

#[cfg(feature = "_heif")]
impl DepthInfo {
    /// Reads the depth representation information of an auxiliary item.
    ///
    /// Returns `None` when the item has no `auxC` subtype data or when that data is not an HEVC
    /// depth representation information SEI message.
    ///
    /// ```no_run
    /// # let bytes = std::fs::read("portrait.heic").unwrap();
    /// for aux in heifer::auxiliary_images(&bytes).unwrap() {
    ///     if let Some(depth) = heifer::DepthInfo::read(&bytes, aux.id).unwrap() {
    ///         println!("{}", depth.representation);
    ///     }
    /// }
    /// ```
    pub fn read(bytes: &[u8], id: heifer_isobmff::ItemId) -> Result<Option<Self>, Error> {
        crate::heif::depth::read(bytes, id)
    }
}

/// One frame of a sequence.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct FrameInfo {
    /// How long the frame is shown, in seconds.
    pub duration: f64,
    /// Whether the frame decodes on its own (a sync sample). For WebP and PNG, whether it is the
    /// first one or replaces the whole canvas.
    pub keyframe: bool,
}

/// The eye that sees a view of a stereo video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Eye {
    /// The left eye.
    Left,
    /// The right eye.
    Right,
}

/// The main image sequence of a file.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SequenceInfo {
    /// Track ID of the sequence; 0 for WebP and PNG, which have no tracks.
    pub track_id: u32,
    /// Picture width.
    pub width: u32,
    /// Picture height.
    pub height: u32,
    /// The frames, in display order.
    pub frames: Vec<FrameInfo>,
    /// How long to wait before the first frame, in seconds (empty edits of the edit list).
    pub start_delay: f64,
    /// Whether the frames play again forever (the edit list's repeat flag with an indefinite
    /// duration). A finite number of repeats is already in [`frames`](Self::frames), except for
    /// WebP: see [`loop_count`](Self::loop_count).
    pub repeats_forever: bool,
    /// How many times to play the [`frames`](Self::frames), `0` for ever, as
    /// `EncodeOptions::loop_count` takes it. Only WebP and PNG give other values than 0
    /// and 1.
    pub loop_count: u16,
    /// The images that [`decode_sequence_views`](crate::decode_sequence_views) gives for each
    /// frame, by the eye that sees them, if known. There is only one, `None`, but in stereo and
    /// other multi-view videos.
    pub views: Vec<Option<Eye>>,
}

impl SequenceInfo {
    /// Total duration of the frames, in seconds, without the
    /// [`start_delay`](Self::start_delay).
    pub fn duration(&self) -> f64 {
        self.frames.iter().map(|f| f.duration).sum()
    }
}

/// Errors of the reader-based API: reading failed, or the file could not be decoded.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadError {
    /// The reader returned an error, or ended before the data a box or item declares.
    Io(std::io::Error),
    /// The file is not a decodable image file.
    Heif(Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "read: {err}"),
            Self::Heif(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Heif(err) => err.source(),
        }
    }
}

impl From<std::io::Error> for ReadError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<Error> for ReadError {
    fn from(err: Error) -> Self {
        Self::Heif(err)
    }
}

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

/// Error returned for HEIF/ISOBMFF or unrecognised inputs when `_heif` is disabled.
#[cfg(not(feature = "_heif"))]
pub(crate) fn no_heif(bytes: &[u8]) -> Error {
    if let Err(err) = refuse(bytes) {
        return err;
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        let mut brand = bytes.get(8..12);
        if brand == Some(b"mif3") {
            brand = bytes.get(12..16);
        }
        let msg = match brand {
            Some(b"avif" | b"avis") => "AVIF decoding requires the `avif` feature",
            Some(b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx") => {
                "HEIC decoding requires the `heic` feature"
            }
            _ => "HEIF decoding requires the `heic` or `avif` feature",
        };
        return Error::Unsupported(msg.into());
    }
    Error::Invalid("not a recognised image file")
}

/// Parses a HEIF file, for the functions that read no other format.
#[cfg(feature = "_heif")]
pub(crate) fn heif(bytes: &[u8]) -> Result<HeifFile<'_>, Error> {
    refuse(bytes)?;
    match HeifFile::parse(bytes) {
        Ok(file) => Ok(file),
        Err(heifer_isobmff::Error::MissingBox(box_type)) if box_type.0 == *b"meta" => {
            if crate::heif::sequence::has_sequence_track(bytes) {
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
    all(
        any(feature = "tiff", feature = "png"),
        any(feature = "color", feature = "metadata")
    ),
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
