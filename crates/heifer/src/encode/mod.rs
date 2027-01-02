//! Encoding of HEIC files: RGB(A) images to HEVC-coded HEIF, in 8 or 10 bits.
//!
//! ```
//! # #[cfg(all(feature = "heic", feature = "heic-encoder"))]
//! # {
//! let (width, height) = (64, 48);
//! let rgba = vec![200u8; width * height * 4];
//! let heic = heifer::encode_rgba8(width as u32, height as u32, &rgba, &Default::default()).unwrap();
//! let image = heifer::decode(&heic).unwrap();
//! assert_eq!((image.width, image.height), (64, 48));
//! # }
//! ```
//!
//! By default, images are converted to YCbCr 4:2:0 (BT.601 matrix, full range, sRGB colour
//! space), in 10 bits (HEVC Main 10) when the image has more than 8 bits per sample, and coded
//! as a single picture. Images of more than 2048 pixels a side, or 2 megapixels in all, are cut
//! into the tiles of a `grid` image, coded and read in parallel, like the photos of iPhones. The
//! alpha channel, if any sample is not opaque, is coded as a monochrome auxiliary image.
//!
//! [`EncodeOptions::format`] selects 4:2:2, full-resolution chroma (4:4:4) or lossless GBR coding instead.
//! With the `avif-encoder` feature, [`EncodeOptions::codec`] writes AVIF files instead (AV1,
//! 8/10/12-bit, 4:2:0, 4:2:2, 4:4:4 or lossless, with alpha). With the `webp-encoder` feature, it
//! writes WebP files too (8-bit, 4:2:0 or lossless, with alpha), and with `tiff-encoder`, TIFF
//! ones (8 or 16 bits, lossless, with alpha).

#[cfg(feature = "heic-encoder")]
use heifer_hevc_enc::encoder::{
    ChromaFormat, CodingOptions, EncodedPicture, EncodedSequenceFrame, EncoderConfig, Planes16,
    Rows16, SequenceEncoder, SpareThreads, SpeedPreset, encode_rows16,
};
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
use heifer_isobmff::ItemId;
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
use heifer_isobmff::boxes::ColorInfo;
#[cfg(feature = "heic-encoder")]
use heifer_isobmff::boxes::HevcConfig;
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
use heifer_isobmff::writer::HeifWriter;
#[cfg(feature = "heic-encoder")]
use heifer_isobmff::writer::{ALPHA_URN, ImageSpec, SequenceTrack};

#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
use crate::format::is_image_profile;
use crate::{Error, HdrImage, Image, Metadata};

#[cfg(not(feature = "heic-encoder"))]
fn no_hevc_encoder() -> Error {
    Error::Unsupported("HEIC encoding requires the `heic-encoder` feature".into())
}

#[cfg(feature = "avif-encoder")]
mod avif;
#[cfg(feature = "png-encoder")]
mod png;
#[cfg(feature = "tiff-encoder")]
mod tiff;
#[cfg(feature = "webp-encoder")]
mod webp;

/// Size of the grid tiles of AVIF images.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
const TILE: u32 = 1024;

/// Longest side and most samples of an HEVC image coded as a single picture. Tiles cost the
/// predictions across their edges, but larger images are read much faster on several cores.
#[cfg(feature = "heic-encoder")]
const MAX_PICTURE: (u32, u64) = (2048, 1 << 21);

/// Number of columns and rows of pictures that code an HEVC image, and their size: tiles of about
/// a megapixel, that share the image evenly.
#[cfg(feature = "heic-encoder")]
fn hevc_tiles(width: u32, height: u32) -> (u32, u32, (u32, u32)) {
    if width.max(height) <= MAX_PICTURE.0 && u64::from(width) * u64::from(height) <= MAX_PICTURE.1 {
        return (1, 1, (width, height));
    }
    let part = |side: u32| {
        // MIAF asks for tiles of a multiple of 64.
        let count = ((side + 512) / 1024).max(1);
        side.div_ceil(count).next_multiple_of(64)
    };
    let tile = (part(width), part(height));
    // Rounded up, the tiles of a long side may be fewer.
    (width.div_ceil(tile.0), height.div_ceil(tile.1), tile)
}

/// Chroma format and coding mode of an encoded image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EncodeFormat {
    /// YCbCr 4:2:0, BT.601 matrix, lossy: the usual HEIC photos, with the smallest files.
    #[default]
    Ycbcr420,
    /// YCbCr 4:2:2, BT.601 matrix, lossy: chroma at half width and full height, as in
    /// broadcast and many cameras (Range Extensions profile).
    Ycbcr422,
    /// YCbCr 4:4:4, BT.601 matrix, lossy: full-resolution chroma for graphics and text.
    Ycbcr444,
    /// GBR 4:4:4 without transform or quantization: decoding reproduces every sample exactly.
    /// Lossless files are much larger than lossy ones.
    Lossless,
}

/// Encoding speed/compression trade-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EncodeSpeed {
    /// Faster encoding: smaller motion search window and fewer mode/partition trials.
    Fast,
    /// Balanced speed and compression efficiency (default).
    #[default]
    Medium,
    /// The widest search. HEIC images, but in 4:2:2: files about 2% smaller than with
    /// [`Medium`](Self::Medium), for nearly twice its time.
    Slow,
    // Declared after Slow so the existing variants keep their discriminants.
    /// AVIF: [`Medium`](Self::Medium) with a wider search of transforms, about 20% slower on photos
    /// for files about 2% smaller. WebP: between [`Medium`](Self::Medium) and
    /// [`Slow`](Self::Slow). HEIC images: a third to a half slower than
    /// [`Medium`](Self::Medium), for files 1 to 2% smaller with better colours; the same as
    /// [`Medium`](Self::Medium) in 4:2:2 and for sequences.
    Thorough,
    /// HEIC images: the quickest encoding, for larger files than [`Fast`](Self::Fast). The same as
    /// [`Fast`](Self::Fast) for 4:2:2 images, sequences, AVIF and WebP.
    Fastest,
}

#[cfg(feature = "heic-encoder")]
impl EncodeSpeed {
    const fn preset(self) -> SpeedPreset {
        match self {
            Self::Fast => SpeedPreset::Fast,
            Self::Medium => SpeedPreset::Medium,
            Self::Thorough => SpeedPreset::Thorough,
            Self::Slow => SpeedPreset::Slow,
            Self::Fastest => SpeedPreset::Fastest,
        }
    }
}

/// The codec of the encoded image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EncodeCodec {
    /// HEVC: a HEIC file (default; requires the `heic-encoder` feature).
    #[default]
    Hevc,
    /// AV1: an AVIF file (8/10/12-bit, YCbCr 4:2:0, 4:2:2, 4:4:4 or lossless; requires the
    /// `avif-encoder` feature).
    #[cfg(feature = "avif-encoder")]
    Av1,
    /// A WebP file (requires the `webp-encoder` feature): VP8, or VP8L with
    /// [`EncodeFormat::Lossless`].
    ///
    /// The quality is on the scale of `cwebp`, and alpha is always kept exactly. Images of more
    /// than 8 bits per sample are reduced to 8. What WebP cannot hold is
    /// [`Error::Unsupported`]: 4:2:2 and 4:4:4, an explicit bit depth over 8, sides over 16383
    /// pixels, HDR, IPTC items, and colours other than sRGB ([`EncodeOptions::nclx`]) without an
    /// ICC profile to describe them.
    #[cfg(feature = "webp-encoder")]
    WebP,
    /// A TIFF file (requires the `tiff-encoder` feature), always lossless: the quality, the speed
    /// and the format have no effect.
    ///
    /// Images of more than 8 bits per sample are stored on 16, and gray ones on a single channel,
    /// unless their ICC profile is an RGB one. A profile that is neither for RGB nor for gray
    /// pixels is left out. [`Error::Unsupported`]: sequences, gain maps, HDR light levels, IPTC
    /// items, and colours other than sRGB ([`EncodeOptions::nclx`]) without an ICC profile. The
    /// `heifer-tiff` crate has more options, such as tiles and other compressions.
    #[cfg(feature = "tiff-encoder")]
    Tiff,
    /// A PNG file (requires the `png-encoder` feature), animated for a sequence, always lossless:
    /// the quality and the format have no effect, and a slower speed gives smaller files.
    ///
    /// Images of more than 8 bits per sample are stored on 16, unless 8 are enough. Colours other
    /// than sRGB ([`EncodeOptions::nclx`]) are written as code points if there is no ICC profile. A
    /// profile that is not for these pixels is left out, as is XMP that is not UTF-8 text.
    /// [`Error::Unsupported`]: gain maps and IPTC items. The `heifer-png` crate has more metadata,
    /// such as texts.
    #[cfg(feature = "png-encoder")]
    Png,
}

/// Encoding options.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Quality, from 0 (smallest files) to 100 (best quality). Default: 80.
    pub quality: u8,
    /// Maximum number of threads used to encode tiles in parallel. `0` uses all available
    /// cores.
    pub max_threads: usize,
    /// Maximum number of frames from one keyframe (IDR picture) to the next in an encoded
    /// image sequence. `0` uses the default (`30`); `1` codes every frame as a keyframe.
    pub keyframe_interval: usize,
    /// Maximum number of consecutive B-frames between reference pictures (IDR or P) in an
    /// encoded HEIC sequence. They make files smaller, but macOS does not show sequences that have
    /// some, so the default is `0`: IDR and P-frames only. AVIF sequences choose their own.
    pub b_frames: usize,
    /// Speed/compression preset for intra and sequence encoding. Default: [`EncodeSpeed::Medium`].
    pub speed: EncodeSpeed,
    /// Chroma format and coding mode. Default: [`EncodeFormat::Ycbcr420`].
    pub format: EncodeFormat,
    /// Codec, and so file type: HEIC, AVIF, WebP, TIFF or PNG. Default: [`EncodeCodec::Hevc`].
    pub codec: EncodeCodec,
    /// Optional explicit H.273 `nclx` `(primaries, transfer, matrix)` code points.
    /// When `None`, defaults to sRGB `(1, 13, 6)` (or `(1, 13, 0)` for lossless).
    pub nclx: Option<(u16, u16, u16)>,
    /// Optional explicit coded bit depth (`8`, `10`, `12` for AV1, or `16` for TIFF and PNG).
    /// When `None`, matches the input bit depth (clamped to codec support).
    pub bit_depth: Option<u8>,
    /// How many times an encoded image sequence plays; `0` (the default) means forever. Only for
    /// WebP and PNG: HEIC and AVIF sequences do not say it.
    pub loop_count: u16,
    /// Whether lossy WebP files keep sharper edges between vivid colours, such as red text on
    /// black, as `cwebp -sharp_yuv` does. Encoding takes longer. Only for WebP. Default: `false`.
    pub sharp_yuv: bool,
    /// How near to the pixels lossless WebP images stay, from 0 to 100: 100, the default, keeps
    /// them exactly, and each 20 less about doubles the differences allowed, for smaller files, as
    /// `cwebp -near_lossless` does. Flat areas and alpha are always kept. Only for WebP images with
    /// [`EncodeFormat::Lossless`]: animations stay exact.
    pub near_lossless: u8,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// Construction methods: they keep working when new options are added, unlike a struct
/// literal, so prefer them to setting the fields directly.
///
/// ```
/// let options = heifer::EncodeOptions::new().with_quality(70).with_max_threads(2);
/// assert_eq!((options.quality, options.max_threads), (70, 2));
/// ```
impl EncodeOptions {
    /// The default options: quality 80, all cores, keyframe every 30 frames, no B-frames, medium
    /// speed, 4:2:0, HEVC.
    pub const fn new() -> Self {
        Self {
            quality: 80,
            max_threads: 0,
            keyframe_interval: SEQUENCE_KEYFRAME_INTERVAL,
            b_frames: 0,
            speed: EncodeSpeed::Medium,
            format: EncodeFormat::Ycbcr420,
            codec: EncodeCodec::Hevc,
            nclx: None,
            bit_depth: None,
            loop_count: 0,
            sharp_yuv: false,
            near_lossless: 100,
        }
    }

    /// Sets [`quality`](Self::quality), from 0 (smallest files) to 100 (best quality).
    #[must_use]
    pub const fn with_quality(mut self, quality: u8) -> Self {
        self.quality = quality;
        self
    }

    /// Sets [`max_threads`](Self::max_threads): `0` uses all available cores.
    #[must_use]
    pub const fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }

    /// Sets [`keyframe_interval`](Self::keyframe_interval): `0` uses the default (`30`); `1`
    /// codes every frame as a keyframe.
    #[must_use]
    pub const fn with_keyframe_interval(mut self, keyframe_interval: usize) -> Self {
        self.keyframe_interval = keyframe_interval;
        self
    }

    /// Sets [`b_frames`](Self::b_frames): `0` disables B-frames; larger values allow hierarchical
    /// B-frame runs between P/IDR references, in smaller files that macOS does not show.
    #[must_use]
    pub const fn with_b_frames(mut self, b_frames: usize) -> Self {
        self.b_frames = b_frames;
        self
    }

    /// Sets [`speed`](Self::speed).
    #[must_use]
    pub const fn with_speed(mut self, speed: EncodeSpeed) -> Self {
        self.speed = speed;
        self
    }

    /// Sets [`format`](Self::format). With [`EncodeFormat::Lossless`], the decoded pixels are
    /// exactly the input pixels, alpha included. HEIC files hold 10 bits per sample at most:
    /// images that need more are [`Error::Unsupported`], unless
    /// [`with_bit_depth`](Self::with_bit_depth) accepts the loss. PNG and TIFF files hold 16.
    #[must_use]
    pub const fn with_format(mut self, format: EncodeFormat) -> Self {
        self.format = format;
        self
    }

    /// Sets [`codec`](Self::codec).
    #[must_use]
    pub const fn with_codec(mut self, codec: EncodeCodec) -> Self {
        self.codec = codec;
        self
    }

    /// Sets explicit H.273 `nclx` `(primaries, transfer, matrix)` colour tags.
    #[must_use]
    pub const fn with_nclx(mut self, primaries: u16, transfer: u16, matrix: u16) -> Self {
        self.nclx = Some((primaries, transfer, matrix));
        self
    }

    /// Sets an explicit target coded bit depth (`8`, `10`, `12` for AV1, or `16` for TIFF and PNG).
    #[must_use]
    pub const fn with_bit_depth(mut self, bit_depth: u8) -> Self {
        self.bit_depth = Some(bit_depth);
        self
    }

    /// Sets [`loop_count`](Self::loop_count): `0` plays the sequence forever.
    #[must_use]
    pub const fn with_loop_count(mut self, loop_count: u16) -> Self {
        self.loop_count = loop_count;
        self
    }

    /// Sets [`sharp_yuv`](Self::sharp_yuv).
    #[must_use]
    pub const fn with_sharp_yuv(mut self, sharp_yuv: bool) -> Self {
        self.sharp_yuv = sharp_yuv;
        self
    }

    /// Sets [`near_lossless`](Self::near_lossless), from 0 (smallest files) to 100 (exact).
    #[must_use]
    pub const fn with_near_lossless(mut self, level: u8) -> Self {
        self.near_lossless = level;
        self
    }

    /// Configures direct 10-bit BT.2020 PQ (`nclx` `(9, 16, 9)`) HDR encoding without a gain map.
    #[must_use]
    pub const fn with_hdr_pq(mut self) -> Self {
        self.nclx = Some((9, 16, 9));
        self.bit_depth = Some(10);
        self
    }

    /// Configures direct 10-bit BT.2020 HLG (`nclx` `(9, 18, 9)`) HDR encoding without a gain map.
    #[must_use]
    pub const fn with_hdr_hlg(mut self) -> Self {
        self.nclx = Some((9, 18, 9));
        self.bit_depth = Some(10);
        self
    }
}

impl EncodeOptions {
    /// HEVC quantization parameter for the quality: 100 → 8, 80 → 20, 50 → 38, 0 → 51.
    fn qp(&self) -> u8 {
        let q = f64::from(self.quality.min(100));
        (68.0 - 0.6 * q).round().clamp(8.0, 51.0) as u8
    }

    fn threads(&self) -> usize {
        let available = std::thread::available_parallelism().map_or(1, |n| n.get());
        if self.max_threads == 0 {
            available
        } else {
            self.max_threads.min(available)
        }
    }

    pub(crate) fn is_webp(&self) -> bool {
        #[cfg(feature = "webp-encoder")]
        return self.codec == EncodeCodec::WebP;
        #[cfg(not(feature = "webp-encoder"))]
        false
    }

    pub(crate) fn is_tiff(&self) -> bool {
        #[cfg(feature = "tiff-encoder")]
        return self.codec == EncodeCodec::Tiff;
        #[cfg(not(feature = "tiff-encoder"))]
        false
    }

    pub(crate) fn is_png(&self) -> bool {
        #[cfg(feature = "png-encoder")]
        return self.codec == EncodeCodec::Png;
        #[cfg(not(feature = "png-encoder"))]
        false
    }

    /// Whether `nclx` says sRGB, or nothing.
    #[cfg(any(
        feature = "webp-encoder",
        feature = "tiff-encoder",
        feature = "png-encoder"
    ))]
    fn is_srgb(&self) -> bool {
        self.nclx.is_none_or(|(primaries, transfer, _)| {
            matches!((primaries, transfer), (1 | 2, 0 | 2 | 13))
        })
    }

    pub(crate) fn check_supported(&self) -> Result<(), Error> {
        #[cfg(not(feature = "heic-encoder"))]
        if self.codec == EncodeCodec::Hevc {
            return Err(no_hevc_encoder());
        }
        Ok(())
    }

    #[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
    fn sequence_keyframe_interval(&self) -> usize {
        if self.keyframe_interval == 0 {
            SEQUENCE_KEYFRAME_INTERVAL
        } else {
            self.keyframe_interval
        }
    }

    /// An error if a lossless HEIC file would lose some of `samples`, of `0..=max`: 10 bits hold
    /// the samples of a 10-bit image widened to 16, but not those of a true 16-bit one.
    pub(crate) fn check_lossless(
        &self,
        max: u32,
        mut samples: impl Iterator<Item = u16>,
    ) -> Result<(), Error> {
        const TOP: u32 = (1 << 10) - 1;
        let accepted = self.bit_depth.is_some_and(|depth| depth <= 10);
        let lossless = self.codec == EncodeCodec::Hevc && self.format == EncodeFormat::Lossless;
        if !lossless || accepted || max <= TOP {
            return Ok(());
        }
        let (narrow, widen) = (scaled(max, TOP), scaled(TOP, max));
        if samples.all(|v| widen(narrow(v)) == v) {
            return Ok(());
        }
        Err(Error::Unsupported(
            "lossless HEIC files of more than 10 bits per sample: ask for a bit depth of 10 to \
             accept the loss, or encode a PNG or TIFF file, which keeps 16 bits"
                .into(),
        ))
    }

    pub(crate) fn target_bit_depth(&self, source_bit_depth: u8) -> u8 {
        let wanted = self.bit_depth.unwrap_or(source_bit_depth);
        #[cfg(feature = "avif-encoder")]
        if self.codec == EncodeCodec::Av1 {
            return if wanted > 10 {
                12
            } else if wanted > 8 {
                10
            } else {
                8
            };
        }
        if self.is_webp() {
            return 8;
        }
        if self.is_tiff() || self.is_png() {
            return if wanted > 8 { 16 } else { 8 };
        }
        if wanted > 8 { 10 } else { 8 }
    }
}

/// Encodes 8-bit RGBA pixels (row-major, 4 bytes per pixel) as a HEIC file. The alpha channel
/// is stored only if some pixel is not fully opaque.
pub fn encode_rgba8(
    width: u32,
    height: u32,
    rgba: &[u8],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_input(width, height, rgba.len(), 4)?;
    let has_alpha = has_alpha8(rgba);
    encode_pixels(
        width,
        height,
        8,
        has_alpha,
        None,
        1,
        options,
        rgba_pixels(rgba, u16::from),
    )
}

/// Encodes 8-bit RGB pixels (row-major, 3 bytes per pixel) as a HEIC file.
///
/// To store an ICC profile or EXIF too, or for 16-bit RGB pixels, use `image_crate::HeifEncoder`
/// (feature `image`), which also borrows the pixels.
pub fn encode_rgb8(
    width: u32,
    height: u32,
    rgb: &[u8],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_input(width, height, rgb.len(), 3)?;
    encode_pixels(width, height, 8, false, None, 1, options, |start, out| {
        for (out, p) in out.iter_mut().zip(rgb[start * 3..].chunks_exact(3)) {
            *out = [p[0], p[1], p[2], 255].map(u16::from);
        }
    })
}

/// Like [`encode_rgba8`], from blue, green, red and alpha samples in this order.
pub fn encode_bgra8(
    width: u32,
    height: u32,
    bgra: &[u8],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_input(width, height, bgra.len(), 4)?;
    let has_alpha = has_alpha8(bgra);
    encode_pixels(
        width,
        height,
        8,
        has_alpha,
        None,
        1,
        options,
        |start, out| {
            for (out, p) in out.iter_mut().zip(bgra[start * 4..].chunks_exact(4)) {
                *out = [p[2], p[1], p[0], p[3]].map(u16::from);
            }
        },
    )
}

/// Like [`encode_rgb8`], from blue, green and red samples in this order, as in OpenCV.
pub fn encode_bgr8(
    width: u32,
    height: u32,
    bgr: &[u8],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_input(width, height, bgr.len(), 3)?;
    encode_pixels(width, height, 8, false, None, 1, options, |start, out| {
        for (out, p) in out.iter_mut().zip(bgr[start * 3..].chunks_exact(3)) {
            *out = [p[2], p[1], p[0], 255].map(u16::from);
        }
    })
}

/// Encodes 8-bit gray pixels (row-major, 1 byte per pixel) as a HEIC file: the one that
/// [`encode_rgb8`] makes of three equal samples per pixel.
pub fn encode_gray8(
    width: u32,
    height: u32,
    gray: &[u8],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_input(width, height, gray.len(), 1)?;
    encode_pixels(width, height, 8, false, None, 1, options, |start, out| {
        for (out, &v) in out.iter_mut().zip(&gray[start..]) {
            *out = [v, v, v, 255].map(u16::from);
        }
    })
}

/// Whether some pixel, of four samples with alpha last, is not opaque.
fn has_alpha8(pixels: &[u8]) -> bool {
    // Long runs first, whose loop has no early exit: vector instructions apply.
    pixels
        .chunks(4096)
        .any(|run| run.chunks_exact(4).fold(255, |all, p| all & p[3]) != 255)
}

/// Encodes an [`Image`] (e.g. one decoded by [`decode`](crate::decode)) as a HEIC file: in
/// 8 bits, or in 10 bits (HEVC Main 10) for images of more bits per sample, which keeps smooth
/// gradients free of banding.
pub fn encode(image: &Image, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    encode_with_metadata(image, &Metadata::default(), options)
}

/// Like [`encode`], also storing EXIF, XMP, IPTC and the ICC profile, e.g. those read by
/// [`read_metadata`](crate::read_metadata) from the original file. A profile that is neither for
/// RGB nor for gray pixels, such as a CMYK one, is left out:
///
/// ```no_run
/// let bytes = std::fs::read("photo.heic").unwrap();
/// let (image, metadata) = (heifer::decode(&bytes).unwrap(), heifer::read_metadata(&bytes).unwrap());
/// let options = heifer::EncodeOptions::new().with_quality(60);
/// let smaller = heifer::encode_with_metadata(&image, &metadata, &options).unwrap();
/// ```
///
/// The pixels of a decoded image are already upright: the EXIF orientation tag, if any, is set
/// to 1 so that no viewer rotates them again.
///
/// An [`Image`] holds 16-bit RGBA samples. For RGB pixels of 8 or 16 bits that you already hold,
/// `image_crate::HeifEncoder` (feature `image`) stores the ICC profile and EXIF without that copy.
pub fn encode_with_metadata(
    image: &Image,
    metadata: &Metadata,
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_image(image)?;
    options.check_supported()?;
    let max = u32::from(image.max_value());
    options.check_lossless(max, image.data.iter().copied())?;
    let bit_depth = options.target_bit_depth(image.bit_depth);
    let target = (1u32 << bit_depth) - 1;
    let scale = scaled(max, target);
    encode_pixels(
        image.width,
        image.height,
        bit_depth,
        image.has_alpha,
        Some(metadata),
        1,
        options,
        rgba_pixels(&image.data, scale),
    )
}

/// Encodes at the highest quality whose file fits in `max_bytes`, like
/// [`encode_with_metadata`]; returns the file and the quality used.
///
/// Quality is searched by dichotomy (about six encodes), and every candidate is measured, so the
/// result never exceeds `max_bytes`. Files usually grow with quality, but not strictly: the
/// quality found is a high one that fits, not always the highest. `options.quality` is ignored.
/// A lossless file is encoded once. Fails with [`Error::Unsupported`] when even quality 0 is
/// too large.
pub fn encode_to_size(
    image: &Image,
    metadata: &Metadata,
    max_bytes: usize,
    options: &EncodeOptions,
) -> Result<(Vec<u8>, u8), Error> {
    let encode = |quality: u8| {
        encode_with_metadata(
            image,
            metadata,
            &EncodeOptions {
                quality,
                ..*options
            },
        )
    };
    if options.format == EncodeFormat::Lossless || options.is_tiff() || options.is_png() {
        let heic = encode(100)?;
        return if heic.len() <= max_bytes {
            Ok((heic, 100))
        } else {
            Err(too_large(heic.len(), max_bytes))
        };
    }
    fit_quality(options.is_webp(), max_bytes, encode)?.ok_or_else(|| {
        Error::Unsupported(format!(
            "the image does not fit in {max_bytes} bytes, even at quality 0"
        ))
    })
}

/// Units per second of the durations of an encoded sequence: milliseconds.
#[cfg(any(
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder"
))]
const SEQUENCE_TIMESCALE: u32 = 1000;

/// Frames from one keyframe (IDR picture) to the next in an encoded sequence: about a second
/// at 30 frames per second, so that seeking decodes few frames.
const SEQUENCE_KEYFRAME_INTERVAL: usize = 30;

/// Encodes an image sequence (a burst or an animation) as a HEIF file:
/// `frames`, all the same size and bit depth, each shown for the matching entry of `durations`,
/// in seconds.
///
/// Every `options.keyframe_interval` frames (default `30`) is a keyframe coded on its own; the
/// frames between are predicted from nearby references (P-frames and, when
/// [`EncodeOptions::b_frames`] > 0, bi-directionally predicted B-frames with L0/L1 motion,
/// skipped blocks, merge predictions with a residual, motion vectors to a quarter sample, and
/// asymmetric/symmetric partitions), which makes files far smaller than coding each frame
/// alone. Groups of pictures are encoded in parallel on [`EncodeOptions::max_threads`] threads.
/// The first frame is also stored as the primary image, for viewers of still images. When any
/// frame has transparency, an auxiliary monochrome alpha track (`auxl`) is stored alongside
/// the colour track.
///
/// WebP animations have no such groups: frames are coded one after the other, only where they
/// change, and a frame like the one before only makes it last longer. Lossless ones do not keep the
/// colours of fully transparent pixels. PNG animations also store only what changes, but keep every
/// frame and every colour.
///
/// ```
/// # #[cfg(feature = "heic-encoder")]
/// # {
/// let red = heifer::Image::filled(64, 48, 8, [255, 0, 0, 255]);
/// let blue = heifer::Image::filled(64, 48, 8, [0, 0, 255, 255]);
/// let bytes = heifer::encode_sequence(&[red, blue], &[0.5, 0.5], &heifer::EncodeOptions::new())
///     .unwrap();
/// let sequence = heifer::read_sequence(&bytes).unwrap().unwrap();
/// assert_eq!(sequence.frames.len(), 2);
/// # }
/// ```
pub fn encode_sequence(
    frames: &[Image],
    durations: &[f64],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    encode_sequence_with_metadata(frames, durations, &Metadata::default(), options)
}

/// Like [`encode_sequence`], also storing EXIF, XMP and the ICC profile of the frames. Only WebP
/// and PNG animations hold them: for the other codecs, metadata are [`Error::Unsupported`].
pub fn encode_sequence_with_metadata(
    frames: &[Image],
    durations: &[f64],
    metadata: &Metadata,
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    let first = frames
        .first()
        .ok_or(Error::Invalid("image sequence without frames"))?;
    if options.is_tiff() {
        return Err(Error::Unsupported("image sequences in TIFF files".into()));
    }
    check_image(first)?;
    if durations.len() != frames.len() {
        return Err(Error::Invalid("one duration per frame is needed"));
    }
    if durations.iter().any(|d| !(d.is_finite() && *d >= 0.0)) {
        return Err(Error::Invalid(
            "frame durations must be finite and not negative",
        ));
    }
    let (width, height, src_bit_depth) = (first.width, first.height, first.bit_depth);
    let bit_depth = options.target_bit_depth(src_bit_depth);
    let src_max = u32::from(first.max_value());
    let target_max = (1u32 << bit_depth) - 1;
    let scale = scaled(src_max, target_max);
    let mut has_alpha = false;
    for frame in frames {
        if (frame.width, frame.height, frame.bit_depth) != (width, height, src_bit_depth) {
            return Err(Error::Invalid(
                "the frames of a sequence must have the same size and bit depth",
            ));
        }
        check_input(width, height, frame.data.len(), 4)?;
        if frame.has_alpha
            && frame
                .data
                .chunks_exact(4)
                .any(|p| u32::from(p[3]) < src_max)
        {
            has_alpha = true;
        }
    }
    let samples = frames.iter().flat_map(|frame| frame.data.iter().copied());
    options.check_lossless(src_max, samples)?;
    let pixel_at = |frame: &Image, i: usize| {
        let p = rgba_at(frame, i);
        let a = if frame.has_alpha {
            scale(p[3])
        } else {
            target_max as u16
        };
        [scale(p[0]), scale(p[1]), scale(p[2]), a]
    };

    #[cfg(feature = "webp-encoder")]
    if options.codec == EncodeCodec::WebP {
        return webp::encode_sequence(frames, durations, metadata, options, pixel_at);
    }
    #[cfg(feature = "png-encoder")]
    if options.codec == EncodeCodec::Png {
        return png::encode_sequence(frames, durations, bit_depth, metadata, options, pixel_at);
    }
    options.check_supported()?;
    if *metadata != Metadata::default() {
        return Err(Error::Unsupported(
            "metadata in HEIC and AVIF sequences".into(),
        ));
    }

    #[cfg(feature = "avif-encoder")]
    if options.codec == EncodeCodec::Av1 {
        return avif::encode_sequence(frames, durations, bit_depth, has_alpha, src_max, options);
    }

    #[cfg(feature = "heic-encoder")]
    {
        let mut writer = HeifWriter::new();
        // The first frame as a still image, coded like a photo (tiles, thumbnail).
        encode_into(
            &mut writer,
            width,
            height,
            bit_depth,
            has_alpha,
            None,
            1,
            options,
            one_by_one(|i| pixel_at(first, i)),
        )?;

        // Groups of pictures, encoded in parallel: an IDR picture, then reordered P and B pictures.
        let interval = options.sequence_keyframe_interval();
        let b_frames = options.b_frames;
        let lossless = options.format == EncodeFormat::Lossless;
        let chroma_format = match options.format {
            EncodeFormat::Ycbcr420 => ChromaFormat::Chroma420,
            EncodeFormat::Ycbcr422 => ChromaFormat::Chroma422,
            EncodeFormat::Ycbcr444 | EncodeFormat::Lossless => ChromaFormat::Chroma444,
        };
        let speed = options.speed.preset();
        let (primaries, transfer, default_matrix) = options.nclx.unwrap_or((1, 13, 6));
        let matrix = if lossless { 0 } else { default_matrix };
        let config = EncoderConfig::default()
            .with_qp(options.qp())
            .with_colour((primaries as u8, transfer as u8, matrix as u8))
            .with_speed(speed);
        let alpha_config = EncoderConfig::default()
            .with_qp(options.qp())
            .with_speed(speed);
        let coding = CodingOptions::new(chroma_format, lossless);
        let alpha_coding = CodingOptions::new(ChromaFormat::Monochrome, lossless);
        let groups: Vec<(usize, &[Image])> = frames
            .chunks(interval)
            .enumerate()
            .map(|(g, chunk)| (g * interval, chunk))
            .collect();
        type CodedPair = (EncodedSequenceFrame, Option<EncodedSequenceFrame>);
        let encode_chunk = |chunk: &[(usize, &[Image])]| -> Vec<Result<CodedPair, Error>> {
            let mut out = Vec::new();
            for &(group_start, group) in chunk {
                let mut encoder = SequenceEncoder::new(width, height, coding, config, interval)
                    .with_b_frames(b_frames);
                let mut alpha_encoder = has_alpha.then(|| {
                    SequenceEncoder::new(width, height, alpha_coding, alpha_config, interval)
                        .with_b_frames(b_frames)
                });
                let mut push_batch =
                    |colour_batch: Vec<EncodedSequenceFrame>,
                     alpha_batch: Option<Vec<EncodedSequenceFrame>>| {
                        match alpha_batch {
                            Some(alphas) => {
                                debug_assert_eq!(colour_batch.len(), alphas.len());
                                for (mut c, mut a) in colour_batch.into_iter().zip(alphas) {
                                    debug_assert_eq!(c.display_index, a.display_index);
                                    c.display_index += group_start;
                                    a.display_index += group_start;
                                    out.push(Ok((c, Some(a))));
                                }
                            }
                            None => {
                                for mut c in colour_batch {
                                    c.display_index += group_start;
                                    out.push(Ok((c, None)));
                                }
                            }
                        }
                    };
                for frame in group {
                    let at = |x: usize, y: usize| pixel_at(frame, y * width as usize + x);
                    let (c0, c1, c2) = if lossless {
                        gbr_planes(&at, width as usize, height as usize)
                    } else {
                        let source = Source {
                            width,
                            height,
                            bit_depth,
                            pixels: one_by_one(|i| pixel_at(frame, i)),
                        };
                        let size = (width as usize, height as usize);
                        ycbcr_planes_with_matrix(&source, (0, 0), size, options.format, matrix, 1)
                    };
                    let planes = Planes16 {
                        y: &c0,
                        chroma: Some((&c1, &c2)),
                        bit_depth,
                    };
                    let colour_batch = match encoder.push(planes) {
                        Ok(batch) => batch,
                        Err(e) => {
                            out.push(Err(Error::from(e)));
                            return out;
                        }
                    };
                    let alpha_batch = match &mut alpha_encoder {
                        Some(enc) => {
                            let alpha_y: Vec<u16> = (0..(width as usize * height as usize))
                                .map(|i| pixel_at(frame, i)[3])
                                .collect();
                            let alpha_planes = Planes16 {
                                y: &alpha_y,
                                chroma: None,
                                bit_depth,
                            };
                            match enc.push(alpha_planes) {
                                Ok(batch) => Some(batch),
                                Err(e) => {
                                    out.push(Err(Error::from(e)));
                                    return out;
                                }
                            }
                        }
                        None => None,
                    };
                    push_batch(colour_batch, alpha_batch);
                }
                let colour_rest = match encoder.flush() {
                    Ok(batch) => batch,
                    Err(e) => {
                        out.push(Err(Error::from(e)));
                        return out;
                    }
                };
                let alpha_rest = match &mut alpha_encoder {
                    Some(enc) => match enc.flush() {
                        Ok(batch) => Some(batch),
                        Err(e) => {
                            out.push(Err(Error::from(e)));
                            return out;
                        }
                    },
                    None => None,
                };
                push_batch(colour_rest, alpha_rest);
            }
            out
        };
        let threads = options.threads().clamp(1, groups.len());
        let coded: Vec<Result<CodedPair, Error>> = if threads <= 1 {
            // No thread at all: WebAssembly without threads cannot spawn any.
            encode_chunk(&groups)
        } else {
            let per_thread = groups.len().div_ceil(threads);
            let encode_chunk = &encode_chunk;
            std::thread::scope(|scope| {
                let handles: Vec<_> = groups
                    .chunks(per_thread)
                    .map(|chunk| scope.spawn(move || encode_chunk(chunk)))
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("encoding thread panicked"))
                    .collect()
            })
        };
        let coded = coded.into_iter().collect::<Result<Vec<_>, _>>()?;
        let colour_coded: Vec<EncodedSequenceFrame> =
            coded.iter().map(|(c, _)| c.clone()).collect();
        let mut track = build_sequence_track(width, height, bit_depth, durations, &colour_coded)?;
        if has_alpha {
            let alpha_coded: Vec<EncodedSequenceFrame> = coded
                .into_iter()
                .map(|(_, a)| a.expect("alpha coded for every frame"))
                .collect();
            let alpha_track =
                build_sequence_track(width, height, bit_depth, durations, &alpha_coded)?;
            track.set_alpha(alpha_track);
        }
        writer.set_sequence(track);
        Ok(writer.finish())
    }
    #[cfg(not(feature = "heic-encoder"))]
    {
        let _ = (bit_depth, has_alpha, pixel_at);
        Err(no_hevc_encoder())
    }
}

/// Encodes an image sequence at a high quality whose file fits in `max_bytes`; returns the file
/// and the quality used.
///
/// Quality is searched by dichotomy (like [`encode_to_size`]); `options.quality` is ignored,
/// while [`EncodeOptions::keyframe_interval`], [`EncodeOptions::b_frames`],
/// [`EncodeOptions::speed`] and [`EncodeOptions::max_threads`] apply. Fails with
/// [`Error::Unsupported`] when even quality 0 is too large.
pub fn encode_sequence_to_size(
    frames: &[Image],
    durations: &[f64],
    max_bytes: usize,
    options: &EncodeOptions,
) -> Result<(Vec<u8>, u8), Error> {
    let encode = |quality: u8| {
        encode_sequence(
            frames,
            durations,
            &EncodeOptions {
                quality,
                ..*options
            },
        )
    };
    if options.format == EncodeFormat::Lossless {
        let heic = encode(100)?;
        return if heic.len() <= max_bytes {
            Ok((heic, 100))
        } else {
            Err(too_large(heic.len(), max_bytes))
        };
    }
    fit_quality(options.is_webp(), max_bytes, encode)?.ok_or_else(|| {
        Error::Unsupported(format!(
            "the sequence does not fit in {max_bytes} bytes, even at quality 0"
        ))
    })
}

#[cfg(feature = "heic-encoder")]
fn build_sequence_track(
    width: u32,
    height: u32,
    bit_depth: u8,
    durations: &[f64],
    coded: &[EncodedSequenceFrame],
) -> Result<SequenceTrack, Error> {
    let first = &coded[0].picture;
    if coded
        .iter()
        .any(|f| f.picture.parameter_sets != first.parameter_sets)
    {
        return Err(Error::Invalid("frames coded with different parameter sets"));
    }
    let hevc = hevc_config(first, bit_depth);
    let mut track = SequenceTrack::new(width, height, SEQUENCE_TIMESCALE, hevc);
    let mut display_ticks = Vec::with_capacity(durations.len());
    let mut display_starts = Vec::with_capacity(durations.len());
    let mut display_time = 0i64;
    for &duration in durations {
        let ticks = (duration * f64::from(SEQUENCE_TIMESCALE))
            .round()
            .min(f64::from(u32::MAX)) as u32;
        display_starts.push(display_time);
        display_ticks.push(ticks);
        display_time += i64::from(ticks);
    }
    let mut decode_time = 0i64;
    for frame in coded {
        let dur = display_ticks[frame.display_index];
        let offset = (display_starts[frame.display_index] - decode_time)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        track.add_sample_with_offset(&frame.picture.slices, dur, frame.keyframe, offset);
        decode_time += i64::from(dur);
    }
    Ok(track)
}

/// Pixel `i` of an RGBA image.
fn rgba_at(image: &Image, i: usize) -> [u16; 4] {
    let p = &image.data[4 * i..4 * i + 4];
    [p[0], p[1], p[2], p[3]]
}

fn too_large(size: usize, max_bytes: usize) -> Error {
    Error::Unsupported(format!(
        "the lossless file takes {size} bytes, more than {max_bytes}"
    ))
}

/// Finds a high quality whose output of `encode` fits in `max_bytes`, by dichotomy over the
/// qualities that give distinct quantization parameters (44 of them, so about six calls).
/// Returns the output and its quality, or `None` when even quality 0 is too large.
///
/// For encoders other than [`encode_to_size`]'s, such as the `image` crate `HeifEncoder`
/// with metadata.
pub fn fit_to_size<E>(
    max_bytes: usize,
    encode: impl FnMut(u8) -> Result<Vec<u8>, E>,
) -> Result<Option<(Vec<u8>, u8)>, E> {
    fit_quality(false, max_bytes, encode)
}

/// [`fit_to_size`], which may try all the qualities: each gives a different file in WebP.
fn fit_quality<E>(
    all: bool,
    max_bytes: usize,
    mut encode: impl FnMut(u8) -> Result<Vec<u8>, E>,
) -> Result<Option<(Vec<u8>, u8)>, E> {
    // The highest quality of each quantization parameter, in increasing quality.
    let mut qualities: Vec<u8> = Vec::new();
    for q in 0..=100u8 {
        let qp = EncodeOptions {
            quality: q,
            ..EncodeOptions::default()
        }
        .qp();
        let same = !all
            && qualities.last().is_some_and(|&last| {
                EncodeOptions {
                    quality: last,
                    ..EncodeOptions::default()
                }
                .qp()
                    == qp
            });
        if same {
            *qualities.last_mut().expect("not empty") = q;
        } else {
            qualities.push(q);
        }
    }
    let (mut lo, mut hi) = (0usize, qualities.len());
    let mut best = None;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let out = encode(qualities[mid])?;
        if out.len() <= max_bytes {
            best = Some((out, qualities[mid]));
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(best)
}

/// Encodes an HDR image as a HEIC file with an ISO 21496-1 gain map: `base` is the SDR image
/// shown by viewers that ignore the gain map, and `hdr` is the linear-light rendition (see
/// [`HdrImage`]) to reconstruct on HDR displays. Both must have the same size, and `hdr` must
/// describe the same primaries as `base` (`use_base_colour_space`).
///
/// The gain map is a monochrome image at half resolution, stored at `quality`; the declared
/// headroom is `hdr.headroom`, so values above it are clipped. A headroom of 1 (or less) is an
/// error: there is nothing to gain.
pub fn encode_hdr(base: &Image, hdr: &HdrImage, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    encode_hdr_with_metadata(base, hdr, &Metadata::default(), options)
}

/// Like [`encode_hdr`], also storing EXIF, XMP, IPTC and the ICC profile of the base image.
pub fn encode_hdr_with_metadata(
    base: &Image,
    hdr: &HdrImage,
    metadata: &Metadata,
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check_image(base)?;
    if options.is_webp() {
        return Err(Error::Unsupported("HDR gain maps in WebP files".into()));
    }
    if options.is_tiff() {
        return Err(Error::Unsupported("HDR gain maps in TIFF files".into()));
    }
    if options.is_png() {
        return Err(Error::Unsupported("HDR gain maps in PNG files".into()));
    }
    #[cfg(not(feature = "hdr"))]
    {
        let _ = (base, hdr, metadata, options);
        Err(crate::format::no_hdr())
    }
    #[cfg(all(
        feature = "hdr",
        not(any(feature = "heic-encoder", feature = "avif-encoder"))
    ))]
    {
        let _ = (base, hdr, metadata, options);
        Err(no_hevc_encoder())
    }
    #[cfg(all(
        feature = "hdr",
        any(feature = "heic-encoder", feature = "avif-encoder")
    ))]
    {
        if (base.width, base.height) != (hdr.width, hdr.height) {
            return Err(Error::Invalid(
                "HDR image size does not match the base image",
            ));
        }
        if hdr.data.len() != base.width as usize * base.height as usize * 3 {
            return Err(Error::Invalid(
                "HDR pixel buffer size does not match the image size",
            ));
        }
        options.check_supported()?;
        // Validates the headroom before any expensive work.
        let payload = crate::hdr::tmap_payload(hdr.headroom)?;

        let max = u32::from(base.max_value());
        options.check_lossless(max, base.data.iter().copied())?;
        let bit_depth = options.target_bit_depth(base.bit_depth);
        let target = (1u32 << bit_depth) - 1;
        let scale = scaled(max, target);
        let mut writer = HeifWriter::new();
        let image = encode_into(
            &mut writer,
            base.width,
            base.height,
            bit_depth,
            base.has_alpha,
            Some(metadata),
            1,
            options,
            rgba_pixels(&base.data, scale),
        )?;

        let map = gain_map(base, hdr);
        let (width, height) = (base.width.div_ceil(2), base.height.div_ceil(2));
        let map = encode_monochrome(&mut writer, width, height, &map, options)?;
        let icc = metadata.icc_profile.as_deref();
        let icc = icc.filter(|icc| is_image_profile(icc));
        let nclx = icc.is_none().then_some(&COLOR);
        let tmap = writer.add_tmap(image, map, base.width, base.height, nclx, &payload);
        if let Some(icc) = icc {
            writer.add_icc_profile(tmap, icc);
        }
        Ok(writer.finish())
    }
}

/// The monochrome gain map of `hdr` relative to `base`, at half resolution: one byte per sample,
/// where 255 is the headroom. The gain is the brightest channel ratio, averaged in log2 over
/// each 2×2 block.
#[cfg(all(
    feature = "hdr",
    any(feature = "heic-encoder", feature = "avif-encoder")
))]
fn gain_map(base: &Image, hdr: &HdrImage) -> Vec<u8> {
    let (w, h) = (base.width as usize, base.height as usize);
    let max = base.max_value();
    let lut: Vec<f32> = (0..=max)
        .map(|v| crate::color::transfer::srgb_to_linear(f32::from(v) / f32::from(max)))
        .collect();
    let log2_headroom = hdr.headroom.log2();
    let (mw, mh) = (w.div_ceil(2), h.div_ceil(2));
    let mut map = Vec::with_capacity(mw * mh);
    for my in 0..mh {
        for mx in 0..mw {
            let mut sum = 0.0;
            let mut count = 0;
            for y in 2 * my..(2 * my + 2).min(h) {
                for x in 2 * mx..(2 * mx + 2).min(w) {
                    let i = y * w + x;
                    let base_px = &base.data[i * 4..i * 4 + 3];
                    let hdr_px = &hdr.data[i * 3..i * 3 + 3];
                    let mut ratio: f32 = 1.0;
                    for (&sample, &value) in base_px.iter().zip(hdr_px) {
                        let sample = lut[usize::from(sample).min(lut.len() - 1)];
                        // With a black base sample no multiplier can reconstruct a highlight.
                        let r = if sample > 0.0 {
                            value.max(0.0) / sample
                        } else if value > 0.0 {
                            f32::INFINITY
                        } else {
                            1.0
                        };
                        ratio = ratio.max(r);
                    }
                    sum += ratio.max(1.0).log2().min(log2_headroom);
                    count += 1;
                }
            }
            let value = sum / count as f32 / log2_headroom;
            map.push((value.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    map
}

/// Encodes `map` (one byte per sample) as a hidden monochrome image or grid.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
#[cfg(all(
    feature = "hdr",
    any(feature = "heic-encoder", feature = "avif-encoder")
))]
fn encode_monochrome(
    writer: &mut HeifWriter,
    width: u32,
    height: u32,
    map: &[u8],
    options: &EncodeOptions,
) -> Result<ItemId, Error> {
    #[cfg(feature = "avif-encoder")]
    if options.codec == EncodeCodec::Av1 {
        return avif::encode_monochrome(writer, width, height, map, options);
    }
    #[cfg(not(feature = "heic-encoder"))]
    {
        let _ = (writer, width, height, map, options);
        Err(no_hevc_encoder())
    }
    #[cfg(feature = "heic-encoder")]
    {
        let source = Source {
            width,
            height,
            bit_depth: 8,
            pixels: |start: usize, out: &mut [[u16; 4]]| {
                for (out, &v) in out.iter_mut().zip(&map[start..]) {
                    *out = [0, 0, 0, u16::from(v)];
                }
            },
        };
        // The gain map shapes every tone: code it with the same quality as the base image.
        let config = EncoderConfig::default()
            .with_qp(options.qp())
            .with_speed(options.speed.preset())
            .with_threads(options.threads());
        let (columns, rows, tile) = hevc_tiles(width, height);
        if columns * rows == 1 {
            let picture = encode_region(
                &source,
                (0, 0),
                (width, height),
                true,
                &config,
                EncodeFormat::Ycbcr420,
                None,
            )?;
            return Ok(add_picture(
                writer,
                &picture,
                (width, height),
                true,
                8,
                None,
                None,
            ));
        }
        if columns > 256 || rows > 256 {
            return Err(Error::Invalid("image too large for a grid of tiles"));
        }
        let pictures = encode_tiles(
            &source,
            (columns, rows),
            tile,
            true,
            &config,
            EncodeFormat::Ycbcr420,
            options,
        )?;
        let ids: Vec<ItemId> = pictures
            .iter()
            .map(|p| add_picture(writer, p, tile, true, 8, None, None))
            .collect();
        Ok(writer.add_hidden_grid(rows as u16, columns as u16, width, height, &ids, None))
    }
}

fn check_image(image: &Image) -> Result<(), Error> {
    if !(1..=16).contains(&image.bit_depth) {
        return Err(Error::Invalid("bit depth must be from 1 to 16"));
    }
    check_input(image.width, image.height, image.data.len(), 4)
}

fn check_input(width: u32, height: u32, len: usize, channels: usize) -> Result<(), Error> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 1 << 28 {
        return Err(Error::Invalid("image size is zero or too large"));
    }
    if len != width as usize * height as usize * channels {
        return Err(Error::Invalid(
            "pixel buffer size does not match the image size",
        ));
    }
    Ok(())
}

/// sRGB colour space with the BT.601 matrix, full range: the usual colours of HEIC photos.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
const COLOR: ColorInfo = ColorInfo::Nclx {
    primaries: 1,
    transfer: 13,
    matrix: 6,
    full_range: true,
};

/// sRGB colour space with the identity matrix (GBR planes), as lossless images are coded.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
const COLOR_GBR: ColorInfo = ColorInfo::Nclx {
    primaries: 1,
    transfer: 13,
    matrix: 0,
    full_range: true,
};

/// Encodes an image given by a function that fills RGBA pixels from an index on, of `bit_depth`
/// (8, 10, 12 or 16) bits per sample, with its metadata. HEIC and AVIF files show it as the EXIF
/// `orientation` says (1 for upright pixels).
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_pixels(
    width: u32,
    height: u32,
    bit_depth: u8,
    has_alpha: bool,
    metadata: Option<&Metadata>,
    orientation: u16,
    options: &EncodeOptions,
    pixels: impl Fn(usize, &mut [[u16; 4]]) + Sync,
) -> Result<Vec<u8>, Error> {
    #[cfg(any(feature = "webp-encoder", feature = "tiff-encoder"))]
    let pixel = |i: usize| pixel_of(&pixels, i);
    #[cfg(feature = "webp-encoder")]
    if options.codec == EncodeCodec::WebP {
        let metadata = metadata.unwrap_or(const { &Metadata::new() });
        return webp::encode_pixels(width, height, has_alpha, metadata, options, pixel);
    }
    #[cfg(feature = "tiff-encoder")]
    if options.codec == EncodeCodec::Tiff {
        let (size, metadata) = (
            (width, height),
            metadata.unwrap_or(const { &Metadata::new() }),
        );
        return tiff::encode_pixels(size, bit_depth, has_alpha, metadata, options, pixel);
    }
    #[cfg(feature = "png-encoder")]
    if options.codec == EncodeCodec::Png {
        let (size, metadata) = (
            (width, height),
            metadata.unwrap_or(const { &Metadata::new() }),
        );
        return png::encode_pixels(size, bit_depth, has_alpha, metadata, options, pixels);
    }
    #[cfg(not(any(feature = "heic-encoder", feature = "avif-encoder")))]
    {
        let _ = (
            width,
            height,
            bit_depth,
            has_alpha,
            metadata,
            orientation,
            options,
            pixels,
        );
        Err(no_hevc_encoder())
    }
    #[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
    {
        options.check_supported()?;
        let mut writer = HeifWriter::new();
        encode_into(
            &mut writer,
            width,
            height,
            bit_depth,
            has_alpha,
            metadata,
            orientation,
            options,
            pixels,
        )?;
        Ok(writer.finish())
    }
}

/// Encodes an image into `writer`, with a thumbnail and its metadata; returns the image's ID.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
#[allow(clippy::too_many_arguments)]
fn encode_into(
    writer: &mut HeifWriter,
    width: u32,
    height: u32,
    bit_depth: u8,
    has_alpha: bool,
    metadata: Option<&Metadata>,
    orientation: u16,
    options: &EncodeOptions,
    pixels: impl Fn(usize, &mut [[u16; 4]]) + Sync,
) -> Result<ItemId, Error> {
    let source = Source {
        width,
        height,
        bit_depth,
        pixels,
    };
    // With an ICC profile the colour space is the profile's: it is attached to every image
    // item, and no `nclx` is written next to it (as in iPhone photos).
    let icc = metadata.and_then(|m| m.icc_profile.as_deref());
    let icc = icc.filter(|icc| is_image_profile(icc));
    // A thumbnail, as in iPhone photos: viewers show it without decoding the whole image.
    let code_thumbnail = || {
        let (tw, th, pixels) = thumbnail(&source);
        let thumb = Source {
            width: tw,
            height: th,
            bit_depth,
            pixels: |start: usize, out: &mut [[u16; 4]]| {
                out.copy_from_slice(&pixels[start..][..out.len()]);
            },
        };
        // A preview needs less quality: at most 60 (QP 32), a few kilobytes.
        let preview = EncodeOptions {
            quality: options.quality.min(60),
            ..*options
        };
        let coded = code_image(&thumb, has_alpha, icc, &preview, EncodeFormat::Ycbcr420)?;
        Ok::<_, Error>(((tw, th), coded))
    };
    let main = |writer: &mut HeifWriter| {
        encode_image(&source, has_alpha, icc, options, options.format, writer)
    };
    let small = u64::from(width) * u64::from(height) < THUMBNAIL_PIXELS;
    let (image, thumb) = if small || width.max(height) <= TILE {
        (main(writer), None)
    } else if options.threads() > 1 {
        // The thumbnail is coded on a thread of its own while the image is: it would otherwise
        // run alone after the image, on one core.
        std::thread::scope(|scope| {
            let thumb = scope.spawn(code_thumbnail);
            let image = main(writer);
            let thumb = thumb
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (image, Some(thumb))
        })
    } else {
        let image = main(writer);
        (image, Some(code_thumbnail()))
    };
    let image = image?;
    if let Some(thumb) = thumb {
        let (size, coded) = thumb?;
        let format = EncodeFormat::Ycbcr420;
        let id = add_image(writer, coded, size, bit_depth, icc, options, format);
        writer.add_reference(*b"thmb", id, &[image]);
    }
    if let Some(m) = metadata {
        if let Some(exif) = &m.exif {
            writer.add_exif(image, &crate::metadata::exif_upright(exif));
        }
        if let Some(xmp) = &m.xmp {
            writer.add_xmp(image, xmp);
        }
        if let Some(iptc) = &m.iptc {
            writer.add_iptc(image, iptc);
        }
        if let Some(clli) = &m.content_light_level {
            writer.add_content_light_level(image, &(*clli).into());
        }
        if let Some(mdcv) = &m.mastering_display_colour_volume {
            writer.add_mastering_display_colour_volume(image, &(*mdcv).into());
        }
    }
    writer.add_orientation(image, orientation);
    Ok(image)
}

/// The image to encode: its size, bits per sample, and RGBA pixels by index.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
struct Source<F> {
    width: u32,
    height: u32,
    bit_depth: u8,
    /// Fills RGBA pixels from an index on.
    pixels: F,
}

#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
impl<F: Fn(usize, &mut [[u16; 4]])> Source<F> {
    #[cfg(feature = "avif-encoder")]
    fn pixel(&self, i: usize) -> [u16; 4] {
        pixel_of(&self.pixels, i)
    }
}

/// The pixel at an index, of a function that fills them.
#[cfg(any(
    feature = "avif-encoder",
    feature = "webp-encoder",
    feature = "tiff-encoder"
))]
#[inline(always)]
fn pixel_of(pixels: &impl Fn(usize, &mut [[u16; 4]]), i: usize) -> [u16; 4] {
    let mut pixel = [[0; 4]];
    pixels(i, &mut pixel);
    pixel[0]
}

/// The pixels of `data`, RGBA samples that `value` converts.
fn rgba_pixels<T: Copy + Sync>(
    data: &[T],
    value: impl Fn(T) -> u16 + Sync,
) -> impl Fn(usize, &mut [[u16; 4]]) + Sync {
    move |start, out| {
        for (out, p) in out.iter_mut().zip(data[start * 4..].chunks_exact(4)) {
            *out = [value(p[0]), value(p[1]), value(p[2]), value(p[3])];
        }
    }
}

/// The pixels that `pixel` gives by their index.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder", feature = "image"))]
pub(crate) fn one_by_one(
    pixel: impl Fn(usize) -> [u16; 4] + Sync,
) -> impl Fn(usize, &mut [[u16; 4]]) + Sync {
    move |start, out| {
        for (i, out) in out.iter_mut().enumerate() {
            *out = pixel(start + i);
        }
    }
}

/// Converts samples of `0..=from` to `0..=to`.
fn scaled(from: u32, to: u32) -> impl Fn(u16) -> u16 + Copy + Sync {
    move |v| {
        if from == to {
            v // without a division for each sample
        } else {
            ((u32::from(v) * to + from / 2) / from) as u16
        }
    }
}

/// Longest side of thumbnails, in pixels (as in iPhone photos).
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
const THUMBNAIL: u32 = 320;

/// Fewest pixels of an image that gets a thumbnail. Below, it would be 5 to 20% of the file,
/// to spare viewers a few milliseconds.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
const THUMBNAIL_PIXELS: u64 = 1 << 22;

/// A thumbnail of the image: its size and RGBA pixels, each the average of the pixels it
/// covers.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn thumbnail<F: Fn(usize, &mut [[u16; 4]])>(source: &Source<F>) -> (u32, u32, Vec<[u16; 4]>) {
    let (w, h) = (source.width as usize, source.height as usize);
    let scale = f64::from(THUMBNAIL) / w.max(h) as f64;
    let tw = ((w as f64 * scale).round() as usize).max(1);
    let th = ((h as f64 * scale).round() as usize).max(1);
    let span = |o: usize, n: usize, t: usize| (o * n / t, ((o + 1) * n / t).max(o * n / t + 1));
    let mut pixels = Vec::with_capacity(tw * th);
    let mut line = [(); 4].map(|()| vec![0u16; w]);
    for oy in 0..th {
        let (y0, y1) = span(oy, h, th);
        // The sum of each column of the rows.
        let mut sums = [(); 4].map(|()| vec![0u32; w]);
        for y in y0..y1 {
            split_line(
                source,
                (0, 0),
                y,
                line.each_mut().map(|l| &mut l[..]),
                |p| p,
            );
            for (sums, line) in sums.iter_mut().zip(&line) {
                for (s, &v) in sums.iter_mut().zip(line) {
                    *s += u32::from(v);
                }
            }
        }
        for ox in 0..tw {
            let (x0, x1) = span(ox, w, tw);
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            pixels.push(sums.each_ref().map(|sums| {
                let sum: u64 = sums[x0..x1].iter().map(|&s| u64::from(s)).sum();
                ((sum + n / 2) / n) as u16
            }));
        }
    }
    (tw as u32, th as u32, pixels)
}

/// Encodes the pixels into `writer`; returns the ID of the image (picture or grid). `icc`, if
/// given, is attached to every image item and replaces the `nclx` colour information.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn encode_image<F: Fn(usize, &mut [[u16; 4]]) + Sync>(
    source: &Source<F>,
    has_alpha: bool,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
    format: EncodeFormat,
    writer: &mut HeifWriter,
) -> Result<ItemId, Error> {
    let coded = code_image(source, has_alpha, icc, options, format)?;
    let size = (source.width, source.height);
    Ok(add_image(
        writer,
        coded,
        size,
        source.bit_depth,
        icc,
        options,
        format,
    ))
}

/// An image coded by [`code_image`], not yet written.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
enum Coded {
    /// One picture, and its alpha picture.
    #[cfg(feature = "heic-encoder")]
    Single(EncodedPicture, Option<EncodedPicture>),
    /// Columns, rows, the tiles of a grid row by row, and those of its alpha grid.
    #[cfg(feature = "heic-encoder")]
    Grid(
        (u32, u32),
        (u32, u32),
        Vec<EncodedPicture>,
        Option<Vec<EncodedPicture>>,
    ),
    #[cfg(feature = "avif-encoder")]
    Av1(avif::Coded),
}

/// `nclx` colour primaries, transfer characteristics and matrix of HEVC pictures.
#[cfg(feature = "heic-encoder")]
fn hevc_colour(icc: Option<&[u8]>, options: &EncodeOptions, format: EncodeFormat) -> [u16; 3] {
    let (primaries, transfer, matrix) = options.nclx.unwrap_or((1, 13, 6));
    let (primaries, transfer) = if icc.is_some() {
        (2, 2)
    } else {
        (primaries, transfer)
    };
    let matrix = match format {
        EncodeFormat::Lossless => 0,
        _ => matrix,
    };
    [primaries, transfer, matrix]
}

/// Codes the pixels as a picture, or the tiles of a grid, and its alpha, for [`add_image`].
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn code_image<F: Fn(usize, &mut [[u16; 4]]) + Sync>(
    source: &Source<F>,
    has_alpha: bool,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
    format: EncodeFormat,
) -> Result<Coded, Error> {
    #[cfg(feature = "avif-encoder")]
    if options.codec == EncodeCodec::Av1 {
        return avif::code_image(source, has_alpha, icc, options, format).map(Coded::Av1);
    }
    #[cfg(not(feature = "heic-encoder"))]
    {
        let _ = (source, has_alpha, icc, options, format);
        Err(no_hevc_encoder())
    }
    #[cfg(feature = "heic-encoder")]
    {
        let (width, height) = (source.width, source.height);
        let qp = options.qp();
        let colour = hevc_colour(icc, options, format).map(|c| c as u8);
        let color = EncoderConfig::default()
            .with_qp(qp)
            .with_colour((colour[0], colour[1], colour[2]))
            .with_speed(options.speed.preset())
            .with_threads(options.threads());
        // Alpha edges are visible: code the alpha plane a little better.
        let alpha = color.with_qp(qp.saturating_sub(4)).with_colour((2, 2, 2));

        let (columns, rows, tile) = hevc_tiles(width, height);
        if columns * rows == 1 {
            let colour =
                || encode_region(source, (0, 0), (width, height), false, &color, format, None);
            if !has_alpha {
                return Ok(Coded::Single(colour()?, None));
            }
            // Same coded size as the colour picture, so that both are cropped alike.
            let coded = match format {
                EncodeFormat::Ycbcr420 => (width.next_multiple_of(2), height.next_multiple_of(2)),
                EncodeFormat::Ycbcr422 => (width.next_multiple_of(2), height),
                EncodeFormat::Ycbcr444 | EncodeFormat::Lossless => (width, height),
            };
            let alpha = || encode_region(source, (0, 0), coded, true, &alpha, format, None);
            let (picture, alpha) = if options.threads() > 1 {
                std::thread::scope(|scope| {
                    let alpha = scope.spawn(alpha);
                    let picture = colour();
                    let alpha = alpha
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    (picture, alpha)
                })
            } else {
                (colour(), alpha())
            };
            let (picture, alpha) = (picture?, Some(alpha?));
            debug_assert_eq!(coded, (picture.width, picture.height));
            return Ok(Coded::Single(picture, alpha));
        }

        if columns > 256 || rows > 256 {
            return Err(Error::Invalid("image too large for a grid of tiles"));
        }
        let grid = (columns, rows);
        let tiles = encode_tiles(source, grid, tile, false, &color, format, options)?;
        let alpha = if has_alpha {
            Some(encode_tiles(
                source, grid, tile, true, &alpha, format, options,
            )?)
        } else {
            None
        };
        Ok(Coded::Grid(grid, tile, tiles, alpha))
    }
}

/// Writes an image coded by [`code_image`] into `writer`; returns the ID of the image (picture
/// or grid).
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn add_image(
    writer: &mut HeifWriter,
    coded: Coded,
    size: (u32, u32),
    bit_depth: u8,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
    format: EncodeFormat,
) -> ItemId {
    #[cfg(not(feature = "heic-encoder"))]
    let _ = (size, bit_depth, format);
    #[cfg(feature = "heic-encoder")]
    let hevc_nclx = |icc: Option<&[u8]>, options: &EncodeOptions, format: EncodeFormat| {
        let [primaries, transfer, matrix] = hevc_colour(icc, options, format);
        ColorInfo::Nclx {
            primaries,
            transfer,
            matrix,
            full_range: true,
        }
    };
    match coded {
        #[cfg(feature = "avif-encoder")]
        Coded::Av1(coded) => avif::add_image(writer, &coded, icc, options),
        #[cfg(feature = "heic-encoder")]
        Coded::Single(picture, alpha) => {
            let custom_nclx = hevc_nclx(icc, options, format);
            let nclx = icc.is_none().then_some(match (format, options.nclx) {
                (EncodeFormat::Lossless, None) => &COLOR_GBR,
                (_, Some(_)) => &custom_nclx,
                (_, None) => &COLOR,
            });
            let image = add_picture(writer, &picture, size, false, bit_depth, nclx, icc);
            if let Some(alpha) = alpha {
                add_alpha_picture(writer, image, &alpha, size, bit_depth);
            }
            image
        }
        #[cfg(feature = "heic-encoder")]
        Coded::Grid((columns, rows), tile, tiles, alpha) => {
            let (width, height) = size;
            let custom_nclx = hevc_nclx(icc, options, format);
            let nclx = icc.is_none().then_some(match (format, options.nclx) {
                (EncodeFormat::Lossless, None) => &COLOR_GBR,
                (_, Some(_)) => &custom_nclx,
                (_, None) => &COLOR,
            });
            let ids: Vec<ItemId> = tiles
                .iter()
                .map(|t| add_picture(writer, t, tile, true, bit_depth, nclx, icc))
                .collect();
            let grid =
                writer.add_grid(rows as u16, columns as u16, width, height, &ids, nclx, None);
            if let Some(icc) = icc {
                writer.add_icc_profile(grid, icc);
            }
            if let Some(tiles) = alpha {
                let ids: Vec<ItemId> = tiles
                    .iter()
                    .map(|t| add_picture(writer, t, tile, true, bit_depth, None, None))
                    .collect();
                let alpha = writer.add_grid(
                    rows as u16,
                    columns as u16,
                    width,
                    height,
                    &ids,
                    None,
                    Some(ALPHA_URN),
                );
                writer.add_reference(*b"auxl", alpha, &[grid]);
            }
            writer.set_primary(grid);
            grid
        }
    }
}

/// Encodes all the tiles of a grid, in parallel. Returns them row by row.
#[cfg(feature = "heic-encoder")]
fn encode_tiles<F: Fn(usize, &mut [[u16; 4]]) + Sync>(
    source: &Source<F>,
    (columns, rows): (u32, u32),
    size: (u32, u32),
    alpha: bool,
    config: &EncoderConfig,
    format: EncodeFormat,
    options: &EncodeOptions,
) -> Result<Vec<EncodedPicture>, Error> {
    let count = (columns * rows) as usize;
    let threads = options.threads().min(count);
    // The cores the tiles leave go to the rows of each tile (wavefront), not more: every row
    // thread has its own encoder state. The fast engine has next to none: without a limit on
    // the threads, some to spare keep every core busy up to the last tile.
    let fast = match format {
        EncodeFormat::Lossless => true,
        EncodeFormat::Ycbcr422 => false,
        _ => matches!(config.speed, SpeedPreset::Fast | SpeedPreset::Fastest),
    };
    let factor = if fast && options.max_threads == 0 && threads > 1 {
        3
    } else {
        1
    };
    let config = &config.with_threads(factor * options.threads().div_ceil(threads.max(1)));
    // The threads that find no tile left code rows of the last tiles.
    let spare = SpareThreads::default();
    let tile = |i: usize| {
        let origin = ((i as u32 % columns) * size.0, (i as u32 / columns) * size.1);
        let spare = (threads > 1).then_some(&spare);
        encode_region(source, origin, size, alpha, config, format, spare)
    };
    if threads <= 1 {
        // No thread at all: WebAssembly without threads cannot spawn any.
        return (0..count).map(tile).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Result<EncodedPicture, Error>>>> =
        (0..count).map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(tile(i));
                }
                spare.give(config.threads);
            });
        }
    });
    results
        .into_iter()
        .map(|r| {
            r.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or(Err(Error::Invalid("tile not encoded")))
        })
        .collect()
}

/// Encodes the `size` region at `origin` of the image: its colour, in the chroma format and
/// coding mode of `format`, or its alpha channel (monochrome, lossless when `format` is).
/// Pixels outside the image repeat the nearest edge.
#[cfg(feature = "heic-encoder")]
fn encode_region<F: Fn(usize, &mut [[u16; 4]]) + Sync>(
    source: &Source<F>,
    origin: (u32, u32),
    size: (u32, u32),
    alpha: bool,
    config: &EncoderConfig,
    format: EncodeFormat,
    spare: Option<&SpareThreads>,
) -> Result<EncodedPicture, Error> {
    let bit_depth = source.bit_depth;
    let lossless = format == EncodeFormat::Lossless;
    let w = size.0 as usize;
    let encode = |chroma, read: &(dyn Fn(usize, [&mut [u16]; 3]) + Sync)| {
        let rows = Rows16 { bit_depth, read };
        let options = CodingOptions::new(chroma, lossless);
        Ok(encode_rows16(
            size.0, size.1, &rows, &options, config, spare,
        )?)
    };
    if alpha {
        return encode(ChromaFormat::Monochrome, &|first, [a, ..]| {
            for (i, a) in a.chunks_mut(w).enumerate() {
                split_line(source, origin, first + i, [a], |p| [p[3]]);
            }
        });
    }
    if lossless {
        return encode(ChromaFormat::Chroma444, &|first, [g, b, r]| {
            let lines = g.chunks_mut(w).zip(b.chunks_mut(w)).zip(r.chunks_mut(w));
            for (i, ((g, b), r)) in lines.enumerate() {
                split_line(source, origin, first + i, [g, b, r], |[r, g, b, _]| {
                    [g, b, r]
                });
            }
        });
    }
    let matrix = u16::from(config.colour.2);
    let size = (w, size.1 as usize);
    match format {
        EncodeFormat::Ycbcr422 => encode(ChromaFormat::Chroma422, &|first, planes| {
            ycbcr_lines(source, origin, size, format, matrix, first, planes);
        }),
        EncodeFormat::Ycbcr444 => encode(ChromaFormat::Chroma444, &|first, planes| {
            ycbcr_lines(source, origin, size, format, matrix, first, planes);
        }),
        _ => encode(ChromaFormat::Chroma420, &|first, planes| {
            ycbcr_lines(source, origin, size, format, matrix, first, planes);
        }),
    }
}

/// What `pick` makes of the pixels of line `y` of a region. Pixels outside the image repeat the
/// nearest edge.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
#[inline(always)]
fn split_line<const N: usize>(
    source: &Source<impl Fn(usize, &mut [[u16; 4]])>,
    origin: (u32, u32),
    y: usize,
    mut out: [&mut [u16]; N],
    pick: impl Fn([u16; 4]) -> [u16; N],
) {
    let (width, height) = (source.width as usize, source.height as usize);
    let (x0, y0) = (origin.0 as usize, origin.1 as usize);
    let start = (y0 + y).min(height - 1) * width + x0;
    let w = out[0].len();
    let inside = w.min(width - x0);
    let mut pixels = [[0; 4]; 64];
    for at in (0..inside).step_by(pixels.len()) {
        let n = pixels.len().min(inside - at);
        let pixels = &mut pixels[..n];
        (source.pixels)(start + at, pixels);
        let mut out = out.each_mut().map(|out| &mut out[at..at + n]);
        for (i, &pixel) in pixels.iter().enumerate() {
            for (out, v) in out.iter_mut().zip(pick(pixel)) {
                out[i] = v;
            }
        }
    }
    for out in out {
        let edge = out[inside - 1];
        out[inside..].fill(edge);
    }
}

/// How many of `threads` threads the conversion of `pixels` pixels is worth: starting one takes as
/// long as converting ten thousand of them.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn threads_for(pixels: usize, threads: usize) -> usize {
    // Tests and fuzzing use small pictures, and must reach the threads.
    let per_thread = if cfg!(any(test, fuzzing)) { 1 } else { 1 << 16 };
    threads.min(pixels / per_thread).max(1)
}

/// Converts RGBA pixels into GBR planes (G = Y, B = Cb, R = Cr) with identity colour matrix for
/// lossless coding.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn gbr_planes(
    at: &impl Fn(usize, usize) -> [u16; 4],
    w: usize,
    h: usize,
) -> (Vec<u16>, Vec<u16>, Vec<u16>) {
    let (mut g, mut b, mut r) = (
        Vec::with_capacity(w * h),
        Vec::with_capacity(w * h),
        Vec::with_capacity(w * h),
    );
    for row in 0..h {
        for col in 0..w {
            let [red, green, blue, _] = at(col, row);
            g.push(green);
            b.push(blue);
            r.push(red);
        }
    }
    (g, b, r)
}

/// Converts RGBA pixels to YCbCr planes, as [`ycbcr_lines`] does, on `threads` threads.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn ycbcr_planes_with_matrix(
    source: &Source<impl Fn(usize, &mut [[u16; 4]]) + Sync>,
    origin: (u32, u32),
    (w, h): (usize, usize),
    format: EncodeFormat,
    matrix: u16,
    threads: usize,
) -> (Vec<u16>, Vec<u16>, Vec<u16>) {
    let (sx, sy) = subsampling(format);
    let (cw, ch) = (w.div_ceil(sx), h.div_ceil(sy));
    let lines = |first: usize, planes: [&mut [u16]; 3]| {
        ycbcr_lines(source, origin, (w, h), format, matrix, first, planes);
    };
    let mut y = vec![0u16; w * h];
    let (mut cb, mut cr) = (vec![0u16; cw * ch], vec![0u16; cw * ch]);
    let band = ch.div_ceil(threads_for(w * h, threads));
    if band == ch {
        lines(0, [&mut y, &mut cb, &mut cr]);
    } else {
        std::thread::scope(|scope| {
            let chroma = cb.chunks_mut(band * cw).zip(cr.chunks_mut(band * cw));
            for (i, (luma, (cb, cr))) in y.chunks_mut(band * sy * w).zip(chroma).enumerate() {
                let lines = &lines;
                scope.spawn(move || lines(i * band * sy, [luma, cb, cr]));
            }
        });
    }
    (y, cb, cr)
}

/// How many luma samples a chroma sample stands for.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn subsampling(format: EncodeFormat) -> (usize, usize) {
    match format {
        EncodeFormat::Ycbcr444 => (1, 1),
        EncodeFormat::Ycbcr422 => (2, 1),
        _ => (2, 2),
    }
}

/// Converts RGBA pixels to YCbCr: BT.601, full range, with the chroma subsampled for
/// `format` (4:4:4, or 4:2:2 and 4:2:0 with a [1 2 1] filter around the even positions).
/// The area has `w`×`h` pixels from `origin` on; those outside the image repeat the nearest edge.
/// Fills the lines that `planes` hold, from luma line `first` on; without chroma if it is empty.
#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
fn ycbcr_lines(
    source: &Source<impl Fn(usize, &mut [[u16; 4]])>,
    origin: (u32, u32),
    (w, h): (usize, usize),
    format: EncodeFormat,
    matrix: u16,
    first: usize,
    planes: [&mut [u16]; 3],
) {
    // Full-range RGB -> YCbCr in 16-bit fixed point.
    let (kr, kb) = match matrix {
        1 => (0.2126f64, 0.0722f64), // BT.709
        9 => (0.2627f64, 0.0593f64), // BT.2020
        _ => (0.299f64, 0.114f64),   // BT.601
    };
    let kg = 1.0 - kr - kb;
    let yr = (kr * 65536.0).round() as i32;
    let yg = (kg * 65536.0).round() as i32;
    let yb = 65536 - yr - yg;
    let cbr = (-(0.5 * kr / (1.0 - kb)) * 65536.0).round() as i32;
    let cbg = (-(0.5 * kg / (1.0 - kb)) * 65536.0).round() as i32;
    let cbb = 32768i32;
    let crr = 32768i32;
    let crg = (-(0.5 * kg / (1.0 - kr)) * 65536.0).round() as i32;
    let crb = (-(0.5 * kb / (1.0 - kr)) * 65536.0).round() as i32;
    let chroma = [[cbr, cbg, cbb], [crr, crg, crb]];
    // Filters are [1 2 1] around the even positions, where Apple's decoder (and heifer's) puts the
    // chroma samples.
    let (sx, sy) = subsampling(format);
    let cw = w.div_ceil(sx);
    let shift = match (sx, sy) {
        (1, _) => 16,
        (_, 1) => 18,
        _ => 20,
    };
    let bit_depth = source.bit_depth;
    let max = (1i64 << bit_depth) - 1;
    let offset = (1i64 << (shift + bit_depth - 1)) + (1 << (shift - 1));

    let weigh = |[r, g, b]: [u16; 3], m: [i32; 3]| {
        m[0] * i32::from(r) + m[1] * i32::from(g) + m[2] * i32::from(b)
    };
    let to_luma = |rgb: [u16; 3]| ((weigh(rgb, [yr, yg, yb]) + 32768) >> 16) as u16;
    // The chroma of line `row`, unrounded, and its luma if asked for.
    let convert = |row: usize, rgb: &mut [u16], luma: Option<&mut [u16]>, out: [&mut [i32]; 2]| {
        let (r, gb) = rgb.split_at_mut(w);
        let (g, b) = gb.split_at_mut(w);
        split_line(
            source,
            origin,
            row,
            [&mut *r, &mut *g, &mut *b],
            |[r, g, b, _]| [r, g, b],
        );
        if let Some(luma) = luma {
            for (((y, &r), &g), &b) in luma.iter_mut().zip(&*r).zip(&*g).zip(&*b) {
                *y = to_luma([r, g, b]);
            }
        }
        for (out, m) in out.into_iter().zip(chroma) {
            for (((c, &r), &g), &b) in out.iter_mut().zip(&*r).zip(&*g).zip(&*b) {
                *c = weigh([r, g, b], m);
            }
        }
    };
    let mut rgb = vec![0; 3 * w];
    // The lines above, at and below each line of chroma, one more sample at both ends.
    let mut lines = [(); 3].map(|()| [vec![0; w + 3], vec![0; w + 3]]);
    let mut sums = vec![0i32; w + 3];
    let [luma, cb, cr] = planes;
    let mut luma = luma.chunks_mut(w);
    if cb.is_empty() {
        for (i, luma) in luma.enumerate() {
            split_line(source, origin, first + i, [luma], |[r, g, b, _]| {
                [to_luma([r, g, b])]
            });
        }
        return;
    }
    let first = first / sy;
    if sy == 2 && first > 0 {
        let [a, b] = &mut lines[2];
        convert(
            2 * first - 1,
            &mut rgb,
            None,
            [&mut a[1..=w], &mut b[1..=w]],
        );
    }
    for (i, (cb, cr)) in cb.chunks_mut(cw).zip(cr.chunks_mut(cw)).enumerate() {
        let row = (first + i) * sy;
        lines.swap(0, 2);
        let [a, b] = &mut lines[1];
        convert(row, &mut rgb, luma.next(), [&mut a[1..=w], &mut b[1..=w]]);
        if sy == 2 {
            if row + 1 < h {
                let [a, b] = &mut lines[2];
                convert(
                    row + 1,
                    &mut rgb,
                    luma.next(),
                    [&mut a[1..=w], &mut b[1..=w]],
                );
            } else {
                let (at, below) = lines.split_at_mut(2);
                below[0].clone_from(&at[1]);
            }
            if row == 0 {
                let (above, at) = lines.split_at_mut(1);
                above[0].clone_from(&at[0]);
            }
        }
        for (k, out) in [cb, cr].into_iter().enumerate() {
            let [above, at, below] = [0, 1, 2].map(|l| &lines[l][k][..]);
            if sy == 2 {
                for (((s, &a), &b), &c) in sums.iter_mut().zip(above).zip(at).zip(below) {
                    *s = a + 2 * b + c;
                }
            } else {
                sums.copy_from_slice(at);
            }
            let round = |v: i64| ((v + offset) >> shift).clamp(0, max) as u16;
            if sx == 2 {
                sums[0] = sums[1];
                sums[w + 1] = sums[w];
                let pairs = sums.chunks_exact(2).zip(sums[2..].chunks_exact(2));
                for (o, (a, b)) in out.iter_mut().zip(pairs) {
                    *o = round(i64::from(a[0]) + 2 * i64::from(a[1]) + i64::from(b[0]));
                }
            } else {
                for (o, &v) in out.iter_mut().zip(&sums[1..=w]) {
                    *o = round(i64::from(v));
                }
            }
        }
    }
}

#[cfg(feature = "heic-encoder")]
fn hevc_config(picture: &EncodedPicture, bit_depth: u8) -> HevcConfig {
    HevcConfig::new(
        picture.profile_idc,
        picture.level_idc,
        picture.chroma_format,
        bit_depth,
        picture.parameter_sets.clone(),
    )
}

#[cfg(feature = "heic-encoder")]
fn picture_spec(picture: &EncodedPicture, size: (u32, u32), bit_depth: u8) -> ImageSpec<'_> {
    let config = hevc_config(picture, bit_depth);
    let mut spec = ImageSpec::new(picture.width, picture.height, config, &picture.slices);
    spec.crop = (size != (picture.width, picture.height)).then_some(size);
    spec
}

/// Adds a coded picture of an image of `size` (the picture may be larger: odd sizes are
/// rounded up in 4:2:0, then cropped with `clap`). `color` is written as `nclx` for colour
/// pictures; `icc` is attached to the item.
#[cfg(feature = "heic-encoder")]
fn add_picture(
    writer: &mut HeifWriter,
    picture: &EncodedPicture,
    size: (u32, u32),
    hidden: bool,
    bit_depth: u8,
    color: Option<&ColorInfo>,
    icc: Option<&[u8]>,
) -> ItemId {
    let color = color.filter(|_| picture.chroma_format != 0).cloned();
    let mut spec = picture_spec(picture, size, bit_depth);
    spec.color = color;
    spec.hidden = hidden;
    let id = writer.add_image(&spec);
    if let Some(icc) = icc {
        writer.add_icc_profile(id, icc);
    }
    id
}

#[cfg(feature = "heic-encoder")]
fn add_alpha_picture(
    writer: &mut HeifWriter,
    image: ItemId,
    picture: &EncodedPicture,
    size: (u32, u32),
    bit_depth: u8,
) -> ItemId {
    writer.add_alpha(image, &picture_spec(picture, size, bit_depth))
}

#[cfg(all(test, any(feature = "heic-encoder", feature = "avif-encoder")))]
mod tests {
    use super::*;

    #[test]
    fn chroma_is_the_weighted_mean_of_its_neighbours() {
        for (w, h) in [(1, 1), (2, 3), (33, 7), (18, 16)] {
            let pixel = |i: usize| [(i * 37 % 251) as u16, (i * 91 % 256) as u16, 255, 0];
            let source = Source {
                width: w as u32,
                height: h as u32,
                bit_depth: 8,
                pixels: one_by_one(pixel),
            };
            for (format, sx, sy) in [
                (EncodeFormat::Ycbcr444, 1, 1),
                (EncodeFormat::Ycbcr422, 2, 1),
                (EncodeFormat::Ycbcr420, 2, 2),
            ] {
                let planes = ycbcr_planes_with_matrix(&source, (0, 0), (w, h), format, 6, 1);
                let threaded = ycbcr_planes_with_matrix(&source, (0, 0), (w, h), format, 6, 3);
                assert_eq!(planes, threaded, "{w}x{h} {format:?}");
                // The two or three positions around `at` along one direction, and their weights.
                let around = |at: usize, step: usize, len: usize| match step {
                    1 => vec![(at, 1.0)],
                    _ => vec![
                        ((2 * at).saturating_sub(1), 0.25),
                        (2 * at, 0.5),
                        ((2 * at + 1).min(len - 1), 0.25),
                    ],
                };
                let cw = w.div_ceil(sx);
                for (i, &cr) in planes.2.iter().enumerate() {
                    let mut expected = 128.0;
                    for (y, wy) in around(i / cw, sy, h) {
                        for (x, wx) in around(i % cw, sx, w) {
                            let [r, g, b, _] = pixel(y * w + x).map(f64::from);
                            expected += wy * wx * (0.5 * r - 0.418_688 * g - 0.081_312 * b);
                        }
                    }
                    let error = f64::from(cr) - expected.min(255.0);
                    assert!(error.abs() < 0.51, "{w}x{h} {format:?} {i}: {error}");
                }
            }
        }
    }
}
