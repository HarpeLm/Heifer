//! Pure-Rust HEIC, HEIF, AVIF, and `.heics`/`.avis` decoder and HEIC/`.heics` encoder —
//! `#![forbid(unsafe_code)]`, zero C/`libheif`/`dav1d` dependency, `wasm32-unknown-unknown`
//! ready, and optional [`image`](https://docs.rs/image) crate support.
//!
//! ```no_run
//! let bytes = std::fs::read("photo.heic").unwrap();
//! let image = heifer::decode(&bytes).unwrap();
//! let rgba: Vec<u8> = image.to_rgba8();
//! println!("{}x{}, alpha: {}", image.width, image.height, image.has_alpha);
//!
//! # #[cfg(feature = "heic-encoder")]
//! # {
//! let heic = heifer::encode(&image, &heifer::EncodeOptions::default()).unwrap();
//! std::fs::write("copy.heic", heic).unwrap();
//! # }
//!
//! # #[cfg(feature = "image")]
//! # {
//! heifer::image_crate::register_image_decoder_hooks();
//! let img = ::image::open("photo.heic").unwrap();
//! img.save("photo.png").unwrap();
//! # }
//! ```
//!
//! This crate ties together the ISOBMFF container (`heifer_isobmff`), the HEVC decoder
//! (`heifer_hevc_dec` with the `heic` feature), the AV1 decoder (`heifer_av1_dec` with the `avif`
//! feature), and the HEVC encoder (`heifer_hevc_enc` with the `heic-encoder` feature).
//!
//! ## Quick API & `libheif-rs` map
//!
//! | Task / `libheif-rs` | `heifer` |
//! |---|---|
//! | `HeifContext::read_from_bytes` + `decode` | [`decode`] / [`decode_rgba8`] / [`decode_srgb`] / [`decode_srgb_rgba8`] |
//! | Stream from `Read + Seek` | [`decode_reader`] / [`decode_reader_srgb_rgba8`] / [`read_info_reader`] |
//! | Bounded-memory downscaled previews | [`decode_preview_rgba8`] / [`decode_reader_preview_rgba8`] ([`PreviewOptions`]) |
//! | Zoom and move in a large photo, keeping its decoded tiles | [`Viewer`] |
//! | Bursts, collections & embedded thumbnails | [`decode_all`] / [`decode_all_srgb_rgba8`] / [`decode_thumbnail`] / [`decode_thumbnail_with_options`] |
//! | `check_file_type` / `FileTypeResult` | [`check_file_type`] / [`FileTypeResult`] / [`read_info`] |
//! | `metadata_block_ids` / `metadata` | [`read_metadata`] / [`read_metadata_reader`] / [`read_iptc`] |
//! | HDR gain maps & PQ/HLG | [`read_gain_map`] / [`read_gain_map_reader`] / [`decode_hdr`] |
//! | `HeifContext::new` + `encode_image` | `encode` / `encode_with_metadata` / `encode_rgb8` / `encode_rgba8` |
//! | RGB pixels of 8 or 16 bits with ICC and EXIF, without a copy | `image_crate::HeifEncoder` (feature `image`) |
//! | Image sequences (`.heics` / `.avis`) | [`read_sequence`] / [`decode_sequence`] / `encode_sequence` |
//! | `integration::image::register_all_decoding_hooks` | `image_crate::register_image_decoder_hooks` |
//!
//! ## Features
//!
//! No codec feature is enabled by default (`default = []`); enable the formats you need.
//!
//! - `heic`: enables HEIC and `.heics` decoding via `heifer_hevc_dec`. Without it, no
//!   HEVC code is compiled, and decoding a HEIC file is [`Error::Unsupported`].
//! - `heic-encoder`: enables HEIC and `.heics` encoding via `heifer_hevc_enc`.
//! - `avif`: enables AVIF (`.avif` / `.avis`) decoding via `heifer_av1_dec`.
//! - `avif-encoder`: enables AVIF encoding via `heifer_av1_enc`, chosen with
//!   `EncodeOptions::with_codec` (still images and sequences, 4:2:0 to lossless, with alpha),
//!   without enabling `heic-encoder` or any HEVC code.
//! - `webp`: enables WebP decoding via `heifer_webp_dec`: lossy, lossless, alpha and animation.
//!   The functions that take a whole file read WebP too, except those about what only HEIF has
//!   (regions, thumbnails, auxiliary images, gain maps, HDR, lossless metadata edits), which
//!   return [`Error::Unsupported`]. An animation is a sequence, and its first frame is the still
//!   image. The EXIF orientation is not applied to the pixels: read it with [`Exif::orientation`].
//!   The `image` hooks leave WebP to `image` itself.
//! - `webp-encoder`: enables WebP encoding via `heifer_webp_enc`, chosen with
//!   `EncodeOptions::with_codec` (stills and animations, lossy 4:2:0 or lossless, with alpha and
//!   metadata), without enabling `heic-encoder` or any HEVC code.
//! - `tiff`: enables TIFF and BigTIFF decoding via `heifer_tiff`, in the same functions as WebP.
//!   Integer samples keep up to 16 bits, and floating-point ones become 16-bit. [`decode_all`]
//!   gives every page, reduced-size copies included, and the other functions the first one. CMYK
//!   and CIELab files are converted to RGB without their ICC profile, which [`read_metadata`]
//!   leaves out. The orientation is left to the caller too. For files larger than the memory, and
//!   for regions, use `heifer_tiff::Decoder`.
//! - `tiff-encoder`: enables lossless TIFF encoding, chosen with `EncodeOptions::with_codec`
//!   (stills of 8 or 16 bits, with alpha and metadata), without enabling `heic-encoder` or any
//!   HEVC code.
//! - `png`: enables PNG and APNG decoding via `heifer_png`, in the same functions as WebP. An
//!   animation is a sequence, and the still image is the one of viewers without support for them.
//!   Colours follow the `cICP` chunk if its code points are known, else the ICC profile, else they
//!   are taken as sRGB: the `gAMA` and `cHRM` chunks are not applied. The orientation is left to
//!   the caller too.
//! - `png-encoder`: enables lossless PNG encoding, chosen with `EncodeOptions::with_codec` (stills
//!   and animations of 8 or 16 bits, with alpha and metadata), without enabling `heic-encoder` or
//!   any HEVC code.
//! - `jpeg`: enables JPEG thumbnails of HEIF files via `heifer_jpeg`.
//! - `unci-compression`: enables Deflate and zlib compressed `unci` items via `heifer_deflate`.
//! - `image`: enables [`image`](https://docs.rs/image) crate integration (`image_crate::HeifDecoder`,
//!   `image_crate::HeifSequenceDecoder`, `image_crate::HeifEncoder`, and `image::open` hooks).
//!   It follows the releases of `image`, so it can change in a minor release of `heifer`.
//!
//! When `heic-encoder` is disabled and another `*-encoder` feature is enabled, `EncodeOptions::codec`
//! still defaults to `EncodeCodec::Hevc`, which returns [`Error::Unsupported`]; select the enabled
//! format with `EncodeOptions::with_codec`.
//!
//! ## Security & limits
//!
//! All crates use `#![forbid(unsafe_code)]` and validate container boxes, bitstreams, and pixel
//! buffer dimensions before allocating. When decoding untrusted uploads, use [`Options`]
//! (`with_max_pixels`, `with_max_memory_bytes`, `with_max_threads`) or [`decode_reader_preview_rgba8`]
//! with [`PreviewOptions`] to keep peak RAM bounded on large grids.
//!
//! ## Stability & MSRV
//!
//! Minimum supported Rust version is **1.88** (`rust-version = "1.88"`). Extensible public
//! structs and enums ([`Options`], [`PreviewOptions`], [`ImageInfo`], [`Metadata`],
//! [`GainMap`], [`Error`], [`ReadError`], etc.) are `#[non_exhaustive]`.

#[cfg(feature = "avif")]
mod av1;
/// The HEVC decoder and its picture types, which the other codecs use too.
#[cfg(feature = "heic")]
mod hevc {
    pub use heifer_hevc_dec::decoder::{
        CropWindow, DecodeOptions, DecodeWorkspace, DecodedFrameView, Frame, Frame8, TakeRows,
        decode_units_by_rows, decode_units_view_into, decode_units_with_sets_view_into,
        parse_base_parameter_sets, parse_base_parameter_sets_with_cancel,
    };
    pub use heifer_hevc_dec::{Error, SequenceDecoder, nal::unescape_rbsp};

    pub(crate) use crate::layers::{decode_sample, layers_of};
}
mod canvas;
#[doc(hidden)]
pub mod color;
mod control;
mod depth;
#[cfg(any(
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder",
    feature = "tiff-encoder",
    feature = "png-encoder"
))]
mod encode;
mod format;
mod hdr;
#[cfg(not(feature = "heic"))]
#[path = "no_hevc.rs"]
mod hevc;
mod icc;
#[cfg(feature = "heic")]
mod layers;
mod image {
    pub use heifer_core::{Image, Sample};
}
#[cfg(feature = "image")]
pub mod image_crate;
mod iptc;
#[cfg(feature = "jpeg")]
mod jpeg;
mod metadata;
#[cfg(feature = "png")]
mod png;
mod preview;
mod reader;
mod sequence;
#[cfg(feature = "tiff")]
mod tiff;
mod uncompressed;
mod viewer;
#[cfg(feature = "webp")]
mod webp;
// The HEIF/HEIC/AVIF decoding API; lib.rs keeps the crate docs, the modules and the re-exports.
mod heif;

use control::ControlExt as _;
pub use control::{DecodeControl, DecodeProgress};
pub use depth::{DepthInfo, DepthRepresentation};
#[cfg(any(
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder",
    feature = "tiff-encoder",
    feature = "png-encoder"
))]
pub use encode::{
    EncodeCodec, EncodeFormat, EncodeOptions, EncodeSpeed, encode, encode_bgr8, encode_bgra8,
    encode_gray8, encode_hdr, encode_hdr_with_metadata, encode_rgb8, encode_rgba8, encode_sequence,
    encode_sequence_to_size, encode_sequence_with_metadata, encode_to_size, encode_with_metadata,
    fit_to_size,
};
pub use hdr::{
    APPLE_GAIN_MAP, APPLE_MAX_HEADROOM, GainMap, HdrImage, ToneMapCurve, decode_hdr,
    decode_hdr_region, decode_hdr_region_with_control, decode_hdr_region_with_options,
    decode_hdr_with_control, decode_hdr_with_options, read_gain_map, read_gain_map_with_options,
};
pub use heif::*;
pub use icc::RenderingIntent;

/// Target RGB output colour space for colour-managed decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputColorSpace {
    /// Standard sRGB (D65, sRGB transfer).
    #[default]
    Srgb,
    /// Display P3 (D65, sRGB transfer).
    DisplayP3,
    /// Rec. 2020 (ITU-R BT.2020 primaries & transfer).
    Rec2020,
    /// Adobe RGB (1998).
    AdobeRgb,
}

impl From<OutputColorSpace> for icc::TargetColorSpace {
    fn from(value: OutputColorSpace) -> Self {
        match value {
            OutputColorSpace::Srgb => Self::Srgb,
            OutputColorSpace::DisplayP3 => Self::DisplayP3,
            OutputColorSpace::Rec2020 => Self::Rec2020,
            OutputColorSpace::AdobeRgb => Self::AdobeRgb,
        }
    }
}
pub use heifer_isobmff::region::{Geometry, RegionItem, UserDescription};
pub use heifer_isobmff::writer::{ALPHA_URN, DEPTH_URN};
pub use heifer_isobmff::{
    CleanAperture, ContentLightLevel, FourCC, HeifFile, ItemId, MasteringDisplayColourVolume,
    MetadataAction, RemuxError, TransformAction,
};
pub use image::{Image, Sample};
pub use iptc::{Dataset, Iptc};
pub use metadata::{
    Exif, Metadata, MetadataPatch, Regions, item_iptc, item_metadata, item_regions, read_iptc,
    read_metadata, read_regions, remux_item_metadata, remux_metadata, remux_metadata_reader,
    strip_exif_gps, strip_exif_tags,
};
pub use preview::{PreviewOptions, decode_preview_rgba8, decode_preview_rgba8_with_control};
pub use reader::{
    ReadError, SequenceReader, decode_hdr_reader, decode_hdr_reader_region,
    decode_hdr_reader_region_with_control, decode_hdr_reader_region_with_options,
    decode_hdr_reader_with_control, decode_hdr_reader_with_options, decode_reader,
    decode_reader_preview_rgba8, decode_reader_preview_rgba8_with_control, decode_reader_region,
    decode_reader_region_rgba8, decode_reader_region_rgba8_with_control, decode_reader_region_srgb,
    decode_reader_region_srgb_rgba8, decode_reader_region_srgb_rgba8_with_control,
    decode_reader_region_srgb_with_options, decode_reader_region_with_control,
    decode_reader_region_with_options, decode_reader_rgba8, decode_reader_rgba8_with_control,
    decode_reader_srgb_rgba8, decode_reader_srgb_rgba8_with_control,
    decode_reader_srgb_with_control, decode_reader_with_control, decode_reader_with_options,
    decode_sequence_reader, decode_sequence_reader_frame,
    decode_sequence_reader_frame_with_control, decode_sequence_reader_frame_with_options,
    decode_sequence_reader_with_control, decode_sequence_reader_with_options,
    decode_thumbnail_reader, decode_thumbnail_reader_srgb_rgba8,
    decode_thumbnail_reader_with_options, read_gain_map_reader, read_info_reader,
    read_metadata_reader, read_sequence_reader,
};
pub use sequence::{
    Eye, FrameInfo, SequenceFrames, SequenceInfo, SequenceViews, decode_sequence,
    decode_sequence_frame, decode_sequence_frame_with_control, decode_sequence_frame_with_options,
    decode_sequence_views, decode_sequence_views_with_control, decode_sequence_views_with_options,
    decode_sequence_with_control, decode_sequence_with_options, read_sequence,
};

pub use viewer::Viewer;

/// Errors produced while decoding or encoding a HEIF file.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The HEIF container is invalid.
    Container(heifer_isobmff::Error),
    /// An HEVC bitstream could not be decoded.
    #[cfg(feature = "heic")]
    Hevc(heifer_hevc_dec::Error),
    /// An AV1 bitstream (AVIF) could not be decoded.
    #[cfg(feature = "avif")]
    Av1(heifer_av1_dec::Error),
    /// A WebP file could not be decoded.
    #[cfg(feature = "webp")]
    WebP(heifer_webp_dec::Error),
    /// A TIFF file could not be decoded, or encoded.
    #[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
    Tiff(heifer_tiff::Error),
    /// A PNG file could not be decoded, or encoded.
    #[cfg(any(feature = "png", feature = "png-encoder"))]
    Png(heifer_png::Error),
    /// A JPEG thumbnail could not be decoded.
    #[cfg(feature = "jpeg")]
    Jpeg(heifer_jpeg::Error),
    /// An image could not be encoded.
    #[cfg(feature = "heic-encoder")]
    Encode(heifer_hevc_enc::Error),
    /// An image could not be encoded as AVIF.
    #[cfg(feature = "avif-encoder")]
    Av1Encode(heifer_av1_enc::Error),
    /// An image could not be encoded as WebP.
    #[cfg(feature = "webp-encoder")]
    WebPEncode(heifer_webp_enc::Error),
    /// The file uses a feature heifer does not support yet.
    Unsupported(String),
    /// The file is inconsistent.
    Invalid(&'static str),
    /// Decoding was cancelled via [`DecodeControl::cancel`].
    Cancelled,
    /// The image is larger than [`Options::max_pixels`] or [`Options::max_memory_bytes`] allow. The
    /// file itself can be valid.
    LimitExceeded(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Container(err) => write!(f, "container: {err}"),
            #[cfg(feature = "heic")]
            Self::Hevc(err) => write!(f, "HEVC: {err}"),
            #[cfg(feature = "avif")]
            Self::Av1(err) => write!(f, "AV1: {err}"),
            #[cfg(feature = "webp")]
            Self::WebP(err) => write!(f, "WebP: {err}"),
            #[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
            Self::Tiff(err) => write!(f, "TIFF: {err}"),
            #[cfg(any(feature = "png", feature = "png-encoder"))]
            Self::Png(err) => write!(f, "PNG: {err}"),
            #[cfg(feature = "jpeg")]
            Self::Jpeg(err) => write!(f, "JPEG: {err}"),
            #[cfg(feature = "heic-encoder")]
            Self::Encode(err) => write!(f, "HEVC encoding: {err}"),
            #[cfg(feature = "avif-encoder")]
            Self::Av1Encode(err) => write!(f, "AV1 encoding: {err}"),
            #[cfg(feature = "webp-encoder")]
            Self::WebPEncode(err) => write!(f, "WebP encoding: {err}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::Invalid(msg) => write!(f, "invalid file: {msg}"),
            Self::Cancelled => f.write_str("decoding cancelled"),
            Self::LimitExceeded(msg) => write!(f, "over the decoding limits: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Container(err) => Some(err),
            #[cfg(feature = "heic")]
            Self::Hevc(err) => Some(err),
            #[cfg(feature = "avif")]
            Self::Av1(_) => None,
            #[cfg(feature = "webp")]
            Self::WebP(err) => Some(err),
            #[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
            Self::Tiff(err) => Some(err),
            #[cfg(any(feature = "png", feature = "png-encoder"))]
            Self::Png(err) => Some(err),
            #[cfg(feature = "jpeg")]
            Self::Jpeg(err) => Some(err),
            #[cfg(feature = "heic-encoder")]
            Self::Encode(err) => Some(err),
            #[cfg(feature = "avif-encoder")]
            Self::Av1Encode(err) => Some(err),
            #[cfg(feature = "webp-encoder")]
            Self::WebPEncode(err) => Some(err),
            Self::Unsupported(_) | Self::Invalid(_) | Self::Cancelled | Self::LimitExceeded(_) => {
                None
            }
        }
    }
}

impl From<heifer_isobmff::Error> for Error {
    fn from(err: heifer_isobmff::Error) -> Self {
        Self::Container(err)
    }
}

#[cfg(feature = "heic")]
impl From<heifer_hevc_dec::Error> for Error {
    fn from(err: heifer_hevc_dec::Error) -> Self {
        match err {
            heifer_hevc_dec::Error::Cancelled => Self::Cancelled,
            heifer_hevc_dec::Error::Unimplemented(
                msg @ "picture larger than the configured size limit",
            ) => Self::LimitExceeded(msg),
            err => Self::Hevc(err),
        }
    }
}

#[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
impl From<heifer_tiff::Error> for Error {
    fn from(e: heifer_tiff::Error) -> Self {
        use heifer_tiff::Error as E;
        match e {
            E::Limits => Self::LimitExceeded("image exceeds size limit"),
            E::UnsupportedBigTiff
            | E::UnsupportedCompression(_)
            | E::UnsupportedPhotometric(_)
            | E::UnsupportedBitsPerSample(_)
            | E::UnsupportedSamplesPerPixel(_)
            | E::UnsupportedPlanarConfiguration(_)
            | E::UnsupportedFillOrder(_)
            | E::UnsupportedPredictor(_)
            | E::UnsupportedSampleFormat(_)
            | E::UnsupportedSubSampling(..) => Self::Unsupported(format!("TIFF: {e}")),
            e => Self::Tiff(e),
        }
    }
}

#[cfg(any(feature = "png", feature = "png-encoder"))]
impl From<heifer_png::Error> for Error {
    fn from(e: heifer_png::Error) -> Self {
        match e {
            heifer_png::Error::Limits => Self::LimitExceeded("image exceeds size limit"),
            e => Self::Png(e),
        }
    }
}

#[cfg(feature = "heic-encoder")]
impl From<heifer_hevc_enc::Error> for Error {
    fn from(err: heifer_hevc_enc::Error) -> Self {
        Self::Encode(err)
    }
}

#[cfg(feature = "avif-encoder")]
impl From<heifer_av1_enc::Error> for Error {
    fn from(err: heifer_av1_enc::Error) -> Self {
        Self::Av1Encode(err)
    }
}

#[cfg(feature = "webp-encoder")]
impl From<heifer_webp_enc::Error> for Error {
    fn from(err: heifer_webp_enc::Error) -> Self {
        match err {
            heifer_webp_enc::Error::Unsupported(what) => Self::Unsupported(what.into()),
            err => Self::WebPEncode(err),
        }
    }
}
