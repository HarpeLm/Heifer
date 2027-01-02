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
//! - `color`: enables colour management (ICC profiles, CICP/`nclx` primaries, gamut mapping, and
//!   PQ/HLG tone mapping). Without it, [`decode`] and [`Image::to_rgba8`] still work, and
//!   colour-converting entry points return [`Error::Unsupported`].
//! - `metadata`: enables metadata parsing and lossless metadata editing (EXIF, XMP, IPTC,
//!   regions). Without it, metadata entry points return [`Error::Unsupported`].
//! - `hdr`: enables Apple and ISO 21496-1 gain maps and PQ/HLG linear HDR decoding and encoding
//!   (implies `color`). Without it, HDR entry points return [`Error::Unsupported`].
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

#[cfg(feature = "color")]
mod color;
mod control;
mod dispatch;
#[cfg(any(
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder",
    feature = "tiff-encoder",
    feature = "png-encoder"
))]
mod encode;
mod error;
mod format;
mod hdr;
#[cfg(feature = "_heif")]
mod heif;
#[cfg(feature = "image")]
pub mod image_crate;
mod metadata;
/// Internal YCbCr planes and YCbCr to RGB conversion.
#[cfg(feature = "_heif")]
#[doc(hidden)]
pub mod picture;
#[cfg(feature = "png")]
mod png;
#[cfg(feature = "tiff")]
mod tiff;
mod viewer;
#[cfg(feature = "webp")]
mod webp;

pub use control::{DecodeControl, DecodeProgress};
pub use dispatch::*;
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
pub use error::Error;
pub use format::{
    ContentLightLevel, DepthInfo, DepthRepresentation, Eye, FileKind, FileTypeResult, FourCC,
    FrameInfo, ImageInfo, MasteringDisplayColourVolume, Options, PreviewOptions, ReadError, Region,
    RenderingIntent, SequenceInfo, check_file_type,
};
pub use hdr::{
    APPLE_GAIN_MAP, APPLE_MAX_HEADROOM, GainMap, HdrImage, ToneMapCurve, decode_hdr,
    decode_hdr_region, decode_hdr_region_with_control, decode_hdr_region_with_options,
    decode_hdr_with_control, decode_hdr_with_options, read_gain_map, read_gain_map_with_options,
};
#[cfg(feature = "_heif")]
pub use heif::{
    AuxiliaryImage, auxiliary_images, decode_auxiliary, decode_auxiliary_urn,
    decode_auxiliary_urn_with_options, decode_auxiliary_with_options, decode_item,
    item_auxiliary_images, item_info,
};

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

#[cfg(feature = "color")]
impl From<OutputColorSpace> for color::TargetColorSpace {
    fn from(value: OutputColorSpace) -> Self {
        match value {
            OutputColorSpace::Srgb => Self::Srgb,
            OutputColorSpace::DisplayP3 => Self::DisplayP3,
            OutputColorSpace::Rec2020 => Self::Rec2020,
            OutputColorSpace::AdobeRgb => Self::AdobeRgb,
        }
    }
}
pub use heifer_core::{Image, Sample};
#[cfg(feature = "_heif")]
pub use heifer_isobmff::region::{Geometry, RegionItem, UserDescription};
#[cfg(feature = "_heif")]
pub use heifer_isobmff::writer::{ALPHA_URN, DEPTH_URN};
#[cfg(feature = "_heif")]
pub use heifer_isobmff::{
    CleanAperture, HeifFile, ItemId, MetadataAction, RemuxError, TransformAction,
};
pub use metadata::iptc::{Dataset, Iptc};
pub use metadata::{Exif, Metadata, read_iptc, read_metadata, strip_exif_gps, strip_exif_tags};
#[cfg(feature = "_heif")]
pub use metadata::{
    MetadataPatch, Regions, item_iptc, item_metadata, item_regions, read_regions,
    remux_item_metadata, remux_metadata, remux_metadata_reader,
};
pub use viewer::Viewer;
