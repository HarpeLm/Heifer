//! Reading, decoding and colour-managing HEIF, HEIC and AVIF images.

use crate::*;
#[cfg(feature = "avif")]
use av1::sequence_info;
#[cfg(feature = "avif")]
use color::frame_view_to_rgba_sized_with_transfer;
use color::{
    ColorParams, ColorScratch, effective_rgb_depth, view_to_rgba_bands, view_to_rgba_rows,
};
#[cfg(feature = "heic")]
use heifer_hevc_dec::{nal::split_annex_b, params::ParameterSets};
use heifer_isobmff::boxes::{ColorInfo, FileType, Property};
use heifer_isobmff::hevc_nal_units;
#[cfg(feature = "heic")]
use heifer_isobmff::hevc_sample_nal_units;
use hevc::{
    CropWindow, DecodeOptions, DecodeWorkspace, DecodedFrameView, Frame, SequenceDecoder, TakeRows,
    decode_units_by_rows, decode_units_view_into,
};
#[cfg(feature = "heic")]
use hevc::{
    decode_units_with_sets_view_into, parse_base_parameter_sets,
    parse_base_parameter_sets_with_cancel,
};
#[cfg(not(feature = "heic"))]
pub(crate) use hevc::{sps_from_config, sps_pixels, vui_colour};
use std::collections::{HashMap, HashSet};

/// Without the AV1 decoder, the size and bit depth come from the container.
#[cfg(not(feature = "avif"))]
fn sequence_info(_config_obus: &[u8]) -> Result<Option<(u32, u32, u8, u16)>, Error> {
    Ok(None)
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

/// Limits protecting against malicious files.
pub(crate) const MAX_PIXELS: u64 = 1 << 28;
pub(crate) const MAX_DEPTH: u32 = 4;
/// Items one walk of a derived image may visit, repeats included: a 256×256 grid and change.
const MAX_DERIVED_VISITS: u64 = 1 << 17;
/// Derived images (`grid`, `iovl`, `iden`) may decode at most this multiple of `max_pixels`
/// across their walk (overlay canvases and inputs count together).
pub(crate) const DERIVED_PIXEL_MULTIPLIER: u64 = 3;
/// Coded bytes a derived image may always read, repeats included: small tiles can repeat often.
const MIN_DERIVED_BYTES: u64 = 64 << 20;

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
    /// When `true`, sRGB-converting entry points ([`decode_srgb_with_options`],
    /// [`decode_srgb_rgba8`], [`decode_reader_srgb_rgba8`], [`decode_all_srgb_rgba8`],
    /// [`decode_preview_rgba8`]) return the already-decoded image as coded instead of failing
    /// with [`Error::Unsupported`] if its ICC profile or `nclx` colour space cannot be converted
    /// to sRGB (for example an XYZ-input ICC profile). Defaults to `false`.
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
    pub(crate) fn max_held<S: Sample>(&self) -> u64 {
        match self.max_memory_bytes {
            0 => u64::MAX,
            bytes => bytes / (4 * size_of::<S>() as u64),
        }
    }

    /// Most pixels of one image or canvas of a HEIF file.
    pub(crate) fn max_canvas_for<S: Sample>(&self) -> u64 {
        let max_pixels = match self.max_pixels {
            0 => MAX_PIXELS,
            max_pixels => max_pixels,
        };
        max_pixels.min(self.max_held::<S>())
    }

    /// The same options with `part` out of `whole` of the memory budget, for a caller that holds
    /// more than the image it decodes.
    pub(crate) fn with_memory_share(self, part: u64, whole: u64) -> Self {
        match self.max_memory_bytes {
            0 => self,
            // 0 would mean no budget.
            bytes => self.with_max_memory_bytes((bytes / whole * part).max(1)),
        }
    }

    /// Most pixels of a frame or image, with room for two more like it.
    pub(crate) fn max_pixels_for<S: Sample>(&self) -> u64 {
        let base = if self.max_pixels == 0 {
            MAX_PIXELS
        } else {
            self.max_pixels
        };
        if self.max_memory_bytes == 0 {
            base
        } else {
            let bytes_per_pixel = (4 * size_of::<S>() as u64) * DERIVED_PIXEL_MULTIPLIER;
            base.min(self.max_memory_bytes / bytes_per_pixel)
        }
    }

    pub(crate) fn threads(&self) -> usize {
        let available = std::thread::available_parallelism().map_or(1, |n| n.get());
        if self.max_threads == 0 {
            available
        } else {
            self.max_threads.min(available)
        }
    }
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
/// whose next four name the codec; any more are ignored. Only the major brand is read, as in `libheif`: HEVC images and image sequences (`heic`, `heix`,
/// `hevc`, `hevx`, with the `heic` feature) and AV1 images (`avif`, with the `avif` feature) are
/// [`FileTypeResult::Supported`], and a generic `mif1`/`mif2`/`msf1` file is
/// [`FileTypeResult::MayBe`] even when it holds HEVC. WebP files are
/// [`FileTypeResult::Supported`] with the `webp` feature, and [`FileTypeResult::No`] without it;
/// the same for TIFF files and the `tiff` feature, and for PNG files and the `png` feature.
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
    if format::is_tiff(data) {
        return FileTypeResult::Supported;
    }
    #[cfg(feature = "png")]
    if format::is_png(data) {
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

/// Kind of a file with a still image and no sequence track.
fn classify_file_kind(file_type: &FileType) -> FileKind {
    let brand = match &file_type.major_brand.0 {
        // With a `mini` box, the minor version is a brand that names the codec.
        b"mif3" => file_type.minor_version.to_be_bytes(),
        major => *major,
    };
    match &brand {
        b"hevc" | b"hevx" | b"msf1" => FileKind::Sequence,
        b"heic" | b"heix" => FileKind::Heic,
        b"avif" => FileKind::Avif,
        _ => FileKind::Heif,
    }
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
    format::refuse(bytes)?;
    match HeifFile::parse(bytes) {
        Ok(file) => {
            let mut info = item_info(&file, file.primary_id)?;
            if sequence::has_sequence_track(bytes) {
                info.has_sequence = true;
                info.kind = FileKind::Sequence;
            }
            Ok(info)
        }
        Err(parse_err) => match read_sequence_only_info(bytes, |offset, len| {
            let start = usize::try_from(offset).ok()?;
            Some(bytes.get(start..start.checked_add(len)?)?.to_vec())
        }) {
            Ok(Some(info)) => Ok(info),
            Ok(None) => Err(parse_err.into()),
            Err(err) => Err(err),
        },
    }
}

/// Like [`read_info`], requiring a still primary image item (skipping sequence track lookup).
#[cfg(feature = "image")]
pub(crate) fn read_still_info(bytes: &[u8]) -> Result<ImageInfo, Error> {
    let file = format::heif(bytes)?;
    item_info(&file, file.primary_id)
}

/// Reads container info from a parsed sequence track when no `meta` still image exists.
/// `read` gives the bytes at an offset of the file, as `bytes` may have only its boxes.
pub(crate) fn read_sequence_only_info(
    bytes: &[u8],
    read: impl FnOnce(u64, usize) -> Option<Vec<u8>>,
) -> Result<Option<ImageInfo>, Error> {
    let mut file_type = None;
    for b in heifer_isobmff::BoxIter::new(bytes) {
        let b = b?;
        if &b.header.box_type.0 == b"ftyp" {
            file_type = Some(FileType::parse(b.content)?);
            break;
        }
    }
    let file_type = file_type.ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"ftyp")))?;
    let Some(summary) = sequence::sequence_summary(bytes, read)? else {
        return Ok(None);
    };
    Ok(Some(ImageInfo {
        width: summary.width,
        height: summary.height,
        bit_depth: summary.bit_depth,
        has_alpha: summary.has_alpha,
        kind: FileKind::Sequence,
        major_brand: file_type.major_brand,
        item_type: summary.coding,
        has_primary_image: false,
        has_sequence: true,
    }))
}

/// Reads lightweight info for one still image item without decoding its pixel payload.
pub fn item_info(file: &HeifFile<'_>, id: ItemId) -> Result<ImageInfo, Error> {
    item_info_controlled(file, id, None)
}

pub(crate) fn item_info_controlled(
    file: &HeifFile<'_>,
    id: ItemId,
    control: Option<&DecodeControl>,
) -> Result<ImageInfo, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let item = file.item(id)?;
    let (width, height, bit_depth, has_alpha) = item_core_info_inner(file, id, 0, control, None)?;
    Ok(ImageInfo {
        width,
        height,
        bit_depth,
        has_alpha,
        kind: classify_file_kind(&file.file_type),
        major_brand: file.file_type.major_brand,
        item_type: item.item_type,
        has_primary_image: true,
        has_sequence: false,
    })
}

/// Maximum number of full `ParameterSets` (~22 KiB each) retained in [`HevcConfigCache`] so
/// files with tens of thousands of distinct `hvcC` boxes stay bounded in memory (~1.4 MiB max).
#[cfg(feature = "heic")]
const MAX_CACHED_HVCC_SETS: usize = 64;

/// Compact SPS metadata extracted once from an `hvcC` property (~24 bytes).
#[cfg(feature = "heic")]
#[derive(Clone, Copy)]
pub(crate) struct HevcMeta {
    pub(crate) sps_pixels: Option<u64>,
    pub(crate) sps_info: Option<(u32, u32, u8, u16)>,
    pub(crate) vui_colour: Option<(u16, u16)>,
}

/// Cached `hvcC` metadata and (for up to [`MAX_CACHED_HVCC_SETS`] highest-impact shared entries
/// during decode) parsed `ParameterSets` for one `ipco` property.
#[cfg(feature = "heic")]
pub(crate) struct CachedHevcConfig {
    pub(crate) meta: HevcMeta,
    pub(crate) sets: Option<Box<ParameterSets>>,
}

#[cfg(feature = "heic")]
enum CachedEntry {
    Parsed(CachedHevcConfig),
    Failed(hevc::Error),
}

#[cfg(feature = "heic")]
struct CacheSlot {
    allow_sets: bool,
    entry: std::sync::OnceLock<CachedEntry>,
}

#[cfg(feature = "heic")]
enum CacheLookup<'a> {
    Uncached,
    Hit(&'a heifer_isobmff::boxes::HevcConfig, &'a CachedHevcConfig),
    Failed(hevc::Error),
}

#[cfg(feature = "heic")]
impl HevcMeta {
    fn from_sets(sets: &ParameterSets) -> Self {
        let sps_pixels = sets
            .sps
            .iter()
            .flatten()
            .map(|sps| {
                u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples)
            })
            .max();
        let sps_info = sps_info_from_sets(sets);
        let vui_colour = sps_colour(sets);
        Self {
            sps_pixels,
            sps_info,
            vui_colour,
        }
    }
}

#[cfg(feature = "heic")]
fn hvcc_payload_bytes(config: &heifer_isobmff::boxes::HevcConfig) -> u64 {
    config
        .nal_units
        .iter()
        .fold(0u64, |acc, nal| acc.saturating_add(nal.len() as u64))
}

/// Lazily caches parsed `hvcC` parameter sets / SPS metadata per shared `ipco` property index and
/// resolved alpha auxiliary item IDs across a derived-image graph, bounded in memory and safe to
/// share across worker threads.
pub(crate) struct HevcConfigCache {
    #[cfg(feature = "heic")]
    slots: HashMap<usize, CacheSlot>,
    #[cfg(feature = "heic")]
    meta_only: bool,
    alpha_cache: std::sync::Mutex<HashMap<ItemId, Option<ItemId>>>,
}

impl HevcConfigCache {
    pub(crate) fn new(file: &HeifFile<'_>) -> Self {
        Self::with_mode(file, false)
    }

    pub(crate) fn new_meta_only(file: &HeifFile<'_>) -> Self {
        Self::with_mode(file, true)
    }

    fn with_mode(file: &HeifFile<'_>, meta_only: bool) -> Self {
        #[cfg(feature = "heic")]
        {
            let total_hvcc = file
                .properties
                .iter()
                .filter(|p| matches!(p, Property::HevcConfig(_)))
                .count();
            let mut slots = HashMap::new();
            if total_hvcc > 0 {
                if total_hvcc <= MAX_CACHED_HVCC_SETS {
                    for (idx, prop) in file.properties.iter().enumerate() {
                        if matches!(prop, Property::HevcConfig(_)) {
                            slots.insert(
                                idx,
                                CacheSlot {
                                    allow_sets: !meta_only,
                                    entry: std::sync::OnceLock::new(),
                                },
                            );
                        }
                    }
                } else {
                    // For files with many distinct `hvcC` boxes, propagate item multiplicity
                    // through nested `dimg`, `auxl` and `pred` edges without allocating map
                    // entries for standalone items (so 32,400 unshared `hvcC`s take zero cache
                    // memory). Prioritize full `ParameterSets` slots by `uses * hvcc_bytes` so
                    // small shared `hvcC`s cannot crowd out a large one.
                    let mut item_uses: HashMap<ItemId, u64> = HashMap::new();
                    for r in file.references.iter().filter(|r| r.ref_type.0 == *b"dimg") {
                        for &to in &r.to {
                            let e = item_uses.entry(to).or_insert(0);
                            *e = e.saturating_add(1);
                        }
                    }
                    let propagate_dimg = |uses: &mut HashMap<ItemId, u64>| {
                        for _ in 0..MAX_DEPTH {
                            let mut changed = false;
                            for r in file.references.iter().filter(|r| r.ref_type.0 == *b"dimg") {
                                let parent = uses.get(&r.from).copied().unwrap_or(0);
                                if parent <= 1 {
                                    continue;
                                }
                                let mut per_child: HashMap<ItemId, u64> = HashMap::new();
                                for &to in &r.to {
                                    let e = per_child.entry(to).or_insert(0);
                                    *e = e.saturating_add(1);
                                }
                                for (to, mult) in per_child {
                                    let needed = parent.saturating_mul(mult);
                                    let entry = uses.entry(to).or_insert(0);
                                    if needed > *entry {
                                        *entry = needed;
                                        changed = true;
                                    }
                                }
                            }
                            if !changed {
                                break;
                            }
                        }
                    };
                    propagate_dimg(&mut item_uses);
                    for r in file.references.iter().filter(|r| r.ref_type.0 == *b"auxl") {
                        let mut total = 0u64;
                        for &to in &r.to {
                            total = total.saturating_add(item_uses.get(&to).copied().unwrap_or(1));
                        }
                        if total >= 2 {
                            let entry = item_uses.entry(r.from).or_insert(0);
                            if total > *entry {
                                *entry = total;
                            }
                        }
                    }
                    for r in file.references.iter().filter(|r| r.ref_type.0 == *b"pred") {
                        let parent = item_uses.get(&r.from).copied().unwrap_or(1);
                        if parent >= 2 {
                            for &to in &r.to {
                                let entry = item_uses.entry(to).or_insert(0);
                                if parent > *entry {
                                    *entry = parent;
                                }
                            }
                        }
                    }
                    // Propagate once more in case an alpha auxiliary plane is itself a grid.
                    propagate_dimg(&mut item_uses);

                    let mut counts: HashMap<usize, u64> = HashMap::new();
                    for item in &file.items {
                        let uses = item_uses.get(&item.id).copied().unwrap_or(1).max(1);
                        for assoc in &item.properties {
                            if let Some(idx) = usize::from(assoc.index).checked_sub(1)
                                && matches!(file.properties.get(idx), Some(Property::HevcConfig(_)))
                            {
                                let count = counts.entry(idx).or_insert(0);
                                *count = count.saturating_add(uses);
                            }
                        }
                    }
                    let mut ranked: Vec<(u64, usize)> = counts
                        .into_iter()
                        .filter(|&(_, count)| count >= 2)
                        .map(|(idx, count)| {
                            let bytes = match file.properties.get(idx) {
                                Some(Property::HevcConfig(cfg)) => hvcc_payload_bytes(cfg).max(1),
                                _ => 1,
                            };
                            (count.saturating_mul(bytes), idx)
                        })
                        .collect();
                    ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    for (rank, (_, idx)) in ranked.into_iter().enumerate() {
                        slots.insert(
                            idx,
                            CacheSlot {
                                allow_sets: !meta_only && rank < MAX_CACHED_HVCC_SETS,
                                entry: std::sync::OnceLock::new(),
                            },
                        );
                    }
                }
            }
            Self {
                slots,
                meta_only,
                alpha_cache: std::sync::Mutex::new(HashMap::new()),
            }
        }
        #[cfg(not(feature = "heic"))]
        {
            let _ = (file, meta_only);
            Self {
                alpha_cache: std::sync::Mutex::new(HashMap::new()),
            }
        }
    }

    /// Resolves and caches the alpha auxiliary item of `id` once per item that has `auxl` refs.
    pub(crate) fn alpha_item(
        &self,
        file: &HeifFile<'_>,
        id: ItemId,
    ) -> Result<Option<ItemId>, Error> {
        if file.referencing_items(id, b"auxl").is_empty() {
            return Ok(None);
        }
        if let Some(&cached) = self
            .alpha_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
        {
            return Ok(cached);
        }
        let found = alpha_item(file, id)?;
        self.alpha_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, found);
        Ok(found)
    }

    /// Bytes of `hvcC` payload for `id` that are NOT cached for the current operation (and would
    /// therefore be re-parsed on every visit of `id` in a derived graph).
    #[cfg(feature = "heic")]
    fn uncached_hvcc_bytes(&self, file: &HeifFile<'_>, id: ItemId) -> Result<u64, Error> {
        let Some((idx, config)) = hevc_config_indexed(file, id)? else {
            return Ok(0);
        };
        let cached = match self.slots.get(&idx) {
            Some(_) if self.meta_only => true,
            Some(slot) => slot.allow_sets,
            None => false,
        };
        Ok(if cached {
            0
        } else {
            hvcc_payload_bytes(config)
        })
    }

    #[cfg(feature = "heic")]
    fn get_with_config<'a>(
        &'a self,
        file: &'a HeifFile<'_>,
        id: ItemId,
        control: Option<&DecodeControl>,
    ) -> Result<CacheLookup<'a>, Error> {
        let Some((idx, config)) = hevc_config_indexed(file, id)? else {
            return Ok(CacheLookup::Uncached);
        };
        let Some(slot) = self.slots.get(&idx) else {
            return Ok(CacheLookup::Uncached);
        };
        if let Some(entry) = slot.entry.get() {
            return Ok(match entry {
                CachedEntry::Parsed(c) => CacheLookup::Hit(config, c),
                CachedEntry::Failed(e) => CacheLookup::Failed(e.clone()),
            });
        }
        let cancel_flag = control.map(DecodeControl::cancel_flag);
        let entry =
            match parse_base_parameter_sets_with_cancel(&config.nal_units, cancel_flag.as_ref()) {
                Ok(sets) => {
                    let meta = HevcMeta::from_sets(&sets);
                    CachedEntry::Parsed(CachedHevcConfig {
                        meta,
                        sets: slot.allow_sets.then(|| Box::new(sets)),
                    })
                }
                Err(hevc::Error::Cancelled) => return Err(Error::Cancelled),
                Err(err) => CachedEntry::Failed(err),
            };
        let _ = slot.entry.set(entry);
        let entry = slot.entry.get().expect("slot initialized");
        Ok(match entry {
            CachedEntry::Parsed(c) => CacheLookup::Hit(config, c),
            CachedEntry::Failed(e) => CacheLookup::Failed(e.clone()),
        })
    }
}

#[cfg(feature = "heic")]
fn hevc_config_indexed<'a>(
    file: &'a HeifFile<'_>,
    id: ItemId,
) -> Result<Option<(usize, &'a heifer_isobmff::boxes::HevcConfig)>, Error> {
    // Validate malformed properties on `id` identically to `file.hevc_config(id)`.
    let _ = file.item_properties(id)?;
    let item = file.item(id)?;
    for association in &item.properties {
        if let Some(idx) = usize::from(association.index).checked_sub(1)
            && let Some(Property::HevcConfig(config)) = file.properties.get(idx)
        {
            return Ok(Some((idx, config)));
        }
    }
    Ok(None)
}

#[cfg(feature = "heic")]
fn sps_info_from_sets(sets: &ParameterSets) -> Option<(u32, u32, u8, u16)> {
    let sps = sets
        .pps
        .iter()
        .flatten()
        .find_map(|pps| sets.sps[usize::from(pps.pps_seq_parameter_set_id)].as_ref())
        .or_else(|| sets.sps.iter().flatten().next())?;
    let (w, h) = sps.output_size();
    let matrix = sps.vui.as_ref().map_or(2, |v| v.matrix_coeffs);
    Some((
        w,
        h,
        sps.bit_depth_luma.max(sps.bit_depth_chroma),
        u16::from(matrix),
    ))
}

/// Returns `(width, height, bit_depth, matrix)` from the parameter sets in `config`, if any.
#[cfg(feature = "heic")]
fn sps_from_config(
    config: &heifer_isobmff::boxes::HevcConfig,
) -> Result<Option<(u32, u32, u8, u16)>, Error> {
    let sets = parameter_sets(&config.nal_units)?;
    Ok(sps_info_from_sets(&sets))
}

/// Pixels of the largest picture that HEVC parameter sets allow, before cropping.
#[cfg(feature = "heic")]
pub(crate) fn sps_pixels(nal_units: &[Vec<u8>]) -> Option<u64> {
    let sets = parameter_sets(nal_units).ok()?;
    let size = |sps: &heifer_hevc_dec::params::Sps| {
        u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples)
    };
    sets.sps.iter().flatten().map(size).max()
}

#[cfg(feature = "heic")]
fn parameter_sets(nal_units: &[Vec<u8>]) -> Result<ParameterSets, Error> {
    Ok(parse_base_parameter_sets(nal_units)?)
}

/// Pixels that decoding a coded item may take, at most `max_pixels`. Its parameter sets say how
/// large it is, not `ispe`, which may lie. The decoders refuse larger pictures.
#[cfg(feature = "avif")]
pub(crate) fn coded_pixels(file: &HeifFile<'_>, id: ItemId, max_pixels: u64) -> Result<u64, Error> {
    coded_pixels_cached(file, id, max_pixels, None, None)
}

fn coded_pixels_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    max_pixels: u64,
    cache: Option<&HevcConfigCache>,
    control: Option<&DecodeControl>,
) -> Result<u64, Error> {
    let coded = match &file.item(id)?.item_type.0 {
        b"hvc1" => {
            #[cfg(feature = "heic")]
            if let Some(cache) = cache {
                match cache.get_with_config(file, id, control)? {
                    CacheLookup::Hit(_, cached) => cached.meta.sps_pixels,
                    CacheLookup::Failed(_) => None,
                    CacheLookup::Uncached => file
                        .hevc_config(id)?
                        .and_then(|config| sps_pixels(&config.nal_units)),
                }
            } else {
                file.hevc_config(id)?
                    .and_then(|config| sps_pixels(&config.nal_units))
            }
            #[cfg(not(feature = "heic"))]
            {
                let _ = (cache, control);
                file.hevc_config(id)?
                    .and_then(|config| sps_pixels(&config.nal_units))
            }
        }
        #[cfg(feature = "avif")]
        b"av01" => {
            let sequence = |obus: &[u8]| sequence_info(obus).ok().flatten();
            file.av1_config(id)?
                .and_then(|config| sequence(&config.config_obus))
                // Layered images can have their sequence header, and a smaller `ispe`, there.
                .or_else(|| sequence(&file.item_data(id).ok()?))
                .map(|(w, h, ..)| u64::from(w) * u64::from(h))
        }
        _ => None,
    };
    // Without parameter sets, the coded picture can be up to a block larger than `ispe`.
    let declared = file
        .image_size(id)?
        .map(|(w, h)| (u64::from(w) + 64).saturating_mul(u64::from(h) + 64));
    Ok(coded.or(declared).unwrap_or(max_pixels).min(max_pixels))
}

/// Bit depth of HEVC pictures and their colour matrix (2 = unspecified), from their configuration.
pub(crate) fn hevc_coding(config: &heifer_isobmff::boxes::HevcConfig) -> Result<(u8, u16), Error> {
    Ok(match sps_from_config(config)? {
        Some((_, _, bit_depth, matrix)) => (bit_depth, matrix),
        None => (config.bit_depth_luma.max(config.bit_depth_chroma), 2),
    })
}

/// Like [`hevc_coding`], for AV1. The matrix is `None` without a sequence header in `config`.
pub(crate) fn av1_coding(
    config: &heifer_isobmff::boxes::Av1Config,
) -> Result<(u8, Option<u16>), Error> {
    if let Some((_, _, bit_depth, matrix)) = sequence_info(&config.config_obus)? {
        return Ok((bit_depth, Some(matrix)));
    }
    Ok((config.bit_depth, None))
}

/// The matrix of an item's `nclx` property, which goes before that of its bitstream if specified.
fn nclx_matrix(file: &HeifFile<'_>, id: ItemId) -> Result<Option<u16>, Error> {
    Ok(nclx_params(file, id)?
        .map(|params| params.matrix)
        .filter(|&matrix| matrix != 2))
}

/// Bytes at the start of an AV1 item among which its sequence header is looked for.
pub(crate) const AV1_HEAD: usize = 1024;

/// Whether only the data of an `av01` item give its colour matrix: `av1C` may go without the
/// sequence header.
pub(crate) fn matrix_is_in_av1_data(file: &HeifFile<'_>, id: ItemId) -> Result<bool, Error> {
    Ok(file.item(id)?.item_type.0 == *b"av01"
        && nclx_matrix(file, id)?.is_none()
        && matches!(file.av1_config(id)?, Some(c) if av1_coding(&c)?.1.is_none()))
}

/// Bit depth that the pixels of an `hvc1` or `av01` item have once decoded, from its headers, or
/// `None` for an item of another type or without configuration.
pub(crate) fn coded_item_depth(file: &HeifFile<'_>, id: ItemId) -> Result<Option<u8>, Error> {
    coded_item_depth_cached(file, id, None)
}

fn coded_item_depth_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<Option<u8>, Error> {
    let (bit_depth, matrix) = match &file.item(id)?.item_type.0 {
        b"hvc1" => {
            #[cfg(feature = "heic")]
            if let Some(cache) = cache {
                match cache.get_with_config(file, id, None)? {
                    CacheLookup::Hit(config, cached) => match cached.meta.sps_info {
                        Some((_, _, bit_depth, m)) => (bit_depth, Some(m)),
                        None => (config.bit_depth_luma.max(config.bit_depth_chroma), Some(2)),
                    },
                    CacheLookup::Failed(err) => return Err(err.into()),
                    CacheLookup::Uncached => match file.hevc_config(id)? {
                        Some(config) => {
                            hevc_coding(config).map(|(bit_depth, m)| (bit_depth, Some(m)))?
                        }
                        None => return Ok(None),
                    },
                }
            } else {
                match file.hevc_config(id)? {
                    Some(config) => {
                        hevc_coding(config).map(|(bit_depth, m)| (bit_depth, Some(m)))?
                    }
                    None => return Ok(None),
                }
            }
            #[cfg(not(feature = "heic"))]
            {
                let _ = cache;
                match file.hevc_config(id)? {
                    Some(config) => {
                        hevc_coding(config).map(|(bit_depth, m)| (bit_depth, Some(m)))?
                    }
                    None => return Ok(None),
                }
            }
        }
        b"av01" => match file.av1_config(id)? {
            Some(config) => av1_coding(&config)?,
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let matrix = nclx_matrix(file, id)?.or(matrix);
    let matrix = matrix.or_else(|| {
        let data = file.item_data(id).ok()?;
        let head = &data[..data.len().min(AV1_HEAD)];
        Some(sequence_info(head).ok()??.3)
    });
    Ok(Some(effective_rgb_depth(
        bit_depth.max(8),
        matrix.unwrap_or(2),
    )))
}

fn has_alpha_aux(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<bool, Error> {
    Ok(alpha_item_cached(file, id, cache)?.is_some())
}

/// Rejects derived images whose full walk, repeats included, would visit more than
/// [`MAX_DERIVED_VISITS`] items, decode more than three times `max_pixels` or read more than
/// twice the file. `MAX_DEPTH` bounds only the depth: a `dimg` list may name one item 65535
/// times, at every level. Returns the pixels decoded.
pub(crate) fn check_derived_graph(
    file: &HeifFile<'_>,
    id: ItemId,
    max_pixels: u64,
    max_held: u64,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<Cost, Error> {
    let own_cache = cache.is_none().then(|| HevcConfigCache::new(file));
    let cache = cache.or(own_cache.as_ref()).expect("cache initialized");
    let alphas = alpha_planes(file);
    let mut total = Cost::default();
    // The image's own alpha plane has its own allowance: it is often as large as the image.
    for (depth, root) in [Some(id), alphas.get(&id).copied()].into_iter().enumerate() {
        let Some(root) = root else { continue };
        let mut memo = HashMap::new();
        let cost = derived_cost(
            file,
            root,
            depth as u32,
            max_pixels,
            &alphas,
            &mut memo,
            control,
            cache,
        )?;
        cost.check(file, max_pixels)?;
        total.add(cost);
    }
    if total.held > max_held {
        return Err(Error::LimitExceeded(
            "image needs more memory than the budget",
        ));
    }
    Ok(total)
}

/// Rejects like [`check_derived_graph`] the tiles that a part of a grid needs. Plain tiles count
/// against the default limit, for a part of a photo larger than `max_pixels` to decode, and those
/// made of other images against `max_pixels`.
pub(crate) fn check_tiles(
    file: &HeifFile<'_>,
    tiles: impl Iterator<Item = ItemId>,
    depth: u32,
    max_pixels: u64,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<(), Error> {
    let own_cache = cache.is_none().then(|| HevcConfigCache::new(file));
    let cache = cache.or(own_cache.as_ref()).expect("cache initialized");
    let alphas = alpha_planes(file);
    let mut memo = HashMap::new();
    let (mut total, mut nested) = (Cost::default(), Cost::default());
    for tile in tiles {
        for item in [Some(tile), alphas.get(&tile).copied()]
            .into_iter()
            .flatten()
        {
            let cost = derived_cost(
                file,
                item,
                depth + 1,
                MAX_PIXELS,
                &alphas,
                &mut memo,
                control,
                cache,
            )?;
            total.add(cost);
            if !file.referenced_items(item, b"dimg").is_empty() {
                nested.add(cost);
            }
        }
    }
    nested.check(file, max_pixels)?;
    total.check(file, MAX_PIXELS)
}

/// The alpha planes of a file, by image.
fn alpha_planes(file: &HeifFile<'_>) -> HashMap<ItemId, ItemId> {
    let mut alphas = HashMap::new();
    for reference in file.references.iter().filter(|r| r.ref_type.0 == *b"auxl") {
        if is_alpha_item(file, reference.from).unwrap_or(false) {
            for &image in &reference.to {
                alphas.entry(image).or_insert(reference.from);
            }
        }
    }
    alphas
}

/// What decoding an image takes, its inputs included.
#[derive(Clone, Copy, Default)]
pub(crate) struct Cost {
    /// Items visited.
    visits: u64,
    /// Pixels decoded.
    pixels: u64,
    /// Bytes of coded data read.
    bytes: u64,
    /// Pixels of the image itself.
    canvas: u64,
    /// Pixels held at once.
    held: u64,
}

impl Cost {
    fn add(&mut self, other: Self) {
        self.visits = self.visits.saturating_add(other.visits);
        self.pixels = self.pixels.saturating_add(other.pixels);
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.held = self.held.saturating_add(other.held);
    }

    fn check(&self, file: &HeifFile<'_>, max_pixels: u64) -> Result<(), Error> {
        if self.canvas > max_pixels {
            return Err(Error::LimitExceeded("image exceeds size limit"));
        }
        let max_bytes = file.file_size().saturating_mul(2).max(MIN_DERIVED_BYTES);
        if self.visits > MAX_DERIVED_VISITS
            || self.pixels > max_pixels.saturating_mul(DERIVED_PIXEL_MULTIPLIER)
            || self.bytes > max_bytes
        {
            return Err(Error::Invalid("derived image repeats its inputs too often"));
        }
        Ok(())
    }
}

/// The cost of a walk from `id`, with the alpha planes (`alphas`, by image) of its inputs,
/// memoized per item so that computing it stays linear in the number of references.
#[allow(clippy::too_many_arguments)]
fn derived_cost(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    max_pixels: u64,
    alphas: &HashMap<ItemId, ItemId>,
    memo: &mut HashMap<ItemId, Cost>,
    control: Option<&DecodeControl>,
    cache: &HevcConfigCache,
) -> Result<Cost, Error> {
    if let Some(&cost) = memo.get(&id) {
        return Ok(cost);
    }
    if let Some(c) = control {
        c.check()?;
    }
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("derived images nested too deeply"));
    }
    let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
    let inputs = file.referenced_items(id, b"dimg");
    let mut bytes = file.stored_size(id)?;
    let mut pictures = 1;
    let (own, derived) = match &file.item(id)?.item_type.0 {
        b"grid" => {
            let grid = file.grid(id)?;
            (area((grid.output_width, grid.output_height)), true)
        }
        b"iovl" => {
            let header = parse_iovl_header(&file.item_data(id)?, inputs.len())?;
            (area((header.width, header.height)), true)
        }
        b"iden" => (0, true),
        _ => {
            bytes = bytes.saturating_add(uncompressed::expansion(file, id)?);
            // Predicted images decode the items they refer to first, at every visit.
            let pred_refs = file.referenced_items(id, b"pred");
            pictures = 1 + pred_refs.len() as u64;
            for &pred in pred_refs {
                bytes = bytes.saturating_add(file.stored_size(pred)?);
            }
            // Count any uncached `hvcC` payload bytes that would be re-parsed on every visit.
            #[cfg(feature = "heic")]
            if file.item(id)?.item_type.0 == *b"hvc1" {
                bytes = bytes.saturating_add(cache.uncached_hvcc_bytes(file, id)?);
                for &pred in pred_refs {
                    bytes = bytes.saturating_add(cache.uncached_hvcc_bytes(file, pred)?);
                }
            }
            let pixels = coded_pixels_cached(file, id, max_pixels, Some(cache), control)?;
            (pixels.saturating_mul(pictures), false)
        }
    };
    let mut cost = Cost {
        visits: pictures,
        pixels: own,
        bytes,
        canvas: own,
        held: own,
    };
    let mut largest = 0;
    for input in inputs.iter().filter(|_| derived) {
        let mut held = 0u64;
        for item in [Some(input), alphas.get(input)].into_iter().flatten() {
            let more = derived_cost(
                file,
                *item,
                depth + 1,
                max_pixels,
                alphas,
                memo,
                control,
                cache,
            )?;
            held = held.saturating_add(more.held);
            cost.add(Cost { held: 0, ..more });
        }
        largest = largest.max(held);
    }
    // Inputs are decoded one after the other.
    cost.held = cost.held.saturating_add(largest);
    // Grids are turned while they are decoded, other images once they are.
    let grid = file.item(id)?.item_type.0 == *b"grid";
    if !grid && transforms(file, id)?.any(|p| !matches!(p, Property::CleanAperture { .. })) {
        cost.held = cost.held.saturating_mul(2);
    }
    memo.insert(id, cost);
    Ok(cost)
}

pub(crate) fn item_has_alpha_inner(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<bool, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("derived images nested too deeply"));
    }
    let own_cache = (depth == 0 && cache.is_none()).then(|| HevcConfigCache::new_meta_only(file));
    let cache = cache.or(own_cache.as_ref());
    if depth == 0 {
        // Nothing is decoded here: the limits on pixels are those of whoever decodes.
        check_derived_graph(file, id, u64::MAX, u64::MAX, control, cache)?;
    }
    let item = file.item(id)?;
    if has_alpha_aux(file, id, cache)? {
        return Ok(true);
    }
    match &item.item_type.0 {
        b"hvc1" | b"av01" => Ok(false),
        b"unci" => Ok(uncompressed::info(file, id)?.3),
        b"grid" => {
            let mut seen = HashSet::new();
            for &tile in file.referenced_items(id, b"dimg") {
                if seen.insert(tile) && item_has_alpha_inner(file, tile, depth + 1, control, cache)?
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        b"iovl" => {
            let data = file.item_data(id)?;
            let inputs = file.referenced_items(id, b"dimg");
            Ok(parse_iovl_header(&data, inputs.len())?.fill[3] != 65535)
        }
        b"iden" => match file.referenced_items(id, b"dimg") {
            [source] => item_has_alpha_inner(file, *source, depth + 1, control, cache),
            _ => Err(Error::Invalid("iden item without exactly one source")),
        },
        _ => Err(Error::Unsupported(format!(
            "image item type `{}`",
            item.item_type
        ))),
    }
}

pub(crate) fn hvc1_info_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<(u32, u32, u8, bool), Error> {
    let (config, sps) = {
        #[cfg(feature = "heic")]
        if let Some(cache) = cache {
            match cache.get_with_config(file, id, None)? {
                CacheLookup::Hit(config, cached) => (config, cached.meta.sps_info),
                CacheLookup::Failed(err) => return Err(err.into()),
                CacheLookup::Uncached => {
                    let config = file
                        .hevc_config(id)?
                        .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC")))?;
                    (config, sps_from_config(config)?)
                }
            }
        } else {
            let config = file
                .hevc_config(id)?
                .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC")))?;
            (config, sps_from_config(config)?)
        }
        #[cfg(not(feature = "heic"))]
        {
            let _ = cache;
            let config = file
                .hevc_config(id)?
                .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC")))?;
            (config, sps_from_config(config)?)
        }
    };
    let (width, height) = match (file.image_size(id)?, sps) {
        // `ispe` is authoritative unless malformed/oversized; decoded pixels never exceed SPS bounds.
        (Some((w, h)), Some((sw, sh, ..))) => (w.min(sw), h.min(sh)),
        (Some((w, h)), None) => (w, h),
        (None, Some((sw, sh, ..))) => (sw, sh),
        (None, None) => return Err(Error::Invalid("image has no size")),
    };
    if width == 0 || height == 0 {
        return Err(Error::Invalid("image size is zero"));
    }
    let (raw_depth, coded_matrix) = match sps {
        Some((_, _, bd, matrix)) => (bd, matrix),
        None => (config.bit_depth_luma.max(config.bit_depth_chroma), 2),
    };
    let matrix = nclx_matrix(file, id)?.unwrap_or(coded_matrix);
    let bit_depth = effective_rgb_depth(raw_depth.max(8), matrix);
    let has_alpha = has_alpha_aux(file, id, cache)?;
    Ok((width, height, bit_depth, has_alpha))
}

/// Size and bit depth of an AV1 item, from `ispe` and `av1C` (alpha comes from its auxiliary
/// item, checked by the caller).
fn av01_info(file: &HeifFile<'_>, id: ItemId) -> Result<(u32, u32, u8, bool), Error> {
    let config = file
        .av1_config(id)?
        .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"av1C")))?;
    let seq = sequence_info(&config.config_obus)?;
    let (width, height) = match (file.image_size(id)?, seq) {
        // `ispe` is authoritative unless malformed/oversized; decoded pixels never exceed sequence bounds.
        (Some((w, h)), Some((sw, sh, ..))) => (w.min(sw), h.min(sh)),
        (Some((w, h)), None) => (w, h),
        (None, Some((sw, sh, ..))) => (sw, sh),
        (None, None) => return Err(Error::Invalid("image has no size")),
    };
    if width == 0 || height == 0 {
        return Err(Error::Invalid("image size is zero"));
    }
    let bit_depth = coded_item_depth(file, id)?.unwrap_or(8);
    Ok((width, height, bit_depth, false))
}

fn item_core_info_inner(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<(u32, u32, u8, bool), Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("derived images nested too deeply"));
    }
    let own_cache = cache
        .is_none()
        .then(|| HevcConfigCache::new_meta_only(file));
    let cache = cache.or(own_cache.as_ref()).expect("cache initialized");
    if depth == 0 {
        // Nothing is decoded here: the limits on pixels are those of whoever decodes.
        check_derived_graph(file, id, u64::MAX, u64::MAX, control, Some(cache))?;
    }
    let item = file.item(id)?;
    let (mut w, mut h, bit_depth, mut has_alpha) = match &item.item_type.0 {
        b"hvc1" => hvc1_info_cached(file, id, Some(cache))?,
        b"av01" => av01_info(file, id)?,
        b"unci" => uncompressed::info(file, id)?,
        b"grid" => {
            let grid = file.grid(id)?;
            let tiles = file.referenced_items(id, b"dimg");
            if tiles.is_empty() || tiles.len() != usize::from(grid.rows) * usize::from(grid.columns)
            {
                return Err(Error::Invalid(
                    "grid tile count does not match its rows and columns",
                ));
            }
            if grid.output_width == 0 || grid.output_height == 0 {
                return Err(Error::Invalid("image size is zero"));
            }
            let bit_depth = match coded_item_depth_cached(file, tiles[0], Some(cache))? {
                Some(bit_depth) => bit_depth,
                None => item_core_info_inner(file, tiles[0], depth + 1, control, Some(cache))?.2,
            };
            let mut tile_alpha = false;
            let mut seen = HashSet::new();
            for &tile in tiles {
                if seen.insert(tile)
                    && item_has_alpha_inner(file, tile, depth + 1, control, Some(cache))?
                {
                    tile_alpha = true;
                    break;
                }
            }
            (grid.output_width, grid.output_height, bit_depth, tile_alpha)
        }
        b"iovl" => {
            let data = file.item_data(id)?;
            let inputs = file.referenced_items(id, b"dimg");
            let header = parse_iovl_header(&data, inputs.len())?;
            if header.width == 0 || header.height == 0 {
                return Err(Error::Invalid("image size is zero"));
            }
            // The deepest input, below 8 bits too, as `decode_overlay` does.
            let mut bit_depth = None;
            let mut seen = HashSet::new();
            for &input in inputs {
                if seen.insert(input) {
                    bit_depth = bit_depth.max(Some(
                        item_core_info_inner(file, input, depth + 1, control, Some(cache))?.2,
                    ));
                }
            }
            (
                header.width,
                header.height,
                bit_depth.unwrap_or(8),
                header.fill[3] != 65535,
            )
        }
        b"iden" => match file.referenced_items(id, b"dimg")[..] {
            [source] => item_core_info_inner(file, source, depth + 1, control, Some(cache))?,
            _ => return Err(Error::Invalid("iden item without exactly one source")),
        },
        _ => {
            return Err(Error::Unsupported(format!(
                "image item type `{}`",
                item.item_type
            )));
        }
    };
    if item.item_type.0 != *b"hvc1" {
        has_alpha |= has_alpha_aux(file, id, Some(cache))?;
    }
    for property in file.item_properties(id)? {
        match *property {
            Property::CleanAperture {
                width,
                height,
                horiz_offset,
                vert_offset,
            } => {
                let (_, _, cw, ch) = clap_rect(w, h, width, height, horiz_offset, vert_offset)?;
                w = cw;
                h = ch;
            }
            Property::Rotation(q) if q % 2 == 1 => std::mem::swap(&mut w, &mut h),
            _ => {}
        }
    }
    Ok((w, h, bit_depth, has_alpha))
}

/// The colours to give a decoded image.
#[derive(Clone, Copy)]
pub(crate) enum OutputColor<'a> {
    /// Those of the file.
    Coded,
    Space(icc::TargetColorSpace),
    /// Those of a profile, with black point compensation or not.
    Profile(&'a icc::OutputProfile, bool),
}

impl OutputColor<'_> {
    pub(crate) const SRGB: Self = Self::Space(icc::TargetColorSpace::Srgb);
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
    let file = format::heif(bytes)?;
    decode_item_to(&file, file.primary_id, options, control, color)
}

/// Decodes an item and converts it to `color`.
pub(crate) fn decode_item_to<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    control: Option<&DecodeControl>,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    decode_item_to_cached(file, id, options, control, color, None)
}

fn decode_item_to_cached<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    control: Option<&DecodeControl>,
    color: OutputColor<'_>,
    cache: Option<&HevcConfigCache>,
) -> Result<Image<S>, Error> {
    let within = InGrid {
        hevc_cache: cache,
        ..InGrid::default()
    };
    match color {
        OutputColor::Coded => decode_item_in(file, id, 0, options, control, within),
        OutputColor::Space(target) => {
            decode_color_item_controlled(file, id, None, options, control, target, cache)
        }
        OutputColor::Profile(output, bpc) => {
            let image = decode_item_in(file, id, 0, options, control, within)?;
            to_output_profile_with_options(file, id, image, options, control, output, bpc, cache)
        }
    }
}

/// Converts an image from its ICC profile to `color`.
#[cfg(any(feature = "tiff", feature = "webp", feature = "png"))]
pub(crate) fn convert_icc<S: Sample>(
    icc: &[u8],
    image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Image<S>, Error> {
    convert_icc_controlled(icc, image, options, color, None)
}

fn convert_icc_controlled<S: Sample>(
    icc: &[u8],
    mut image: Image<S>,
    options: &Options,
    color: OutputColor<'_>,
    control: Option<&DecodeControl>,
) -> Result<Image<S>, Error> {
    if matches!(color, OutputColor::Coded) {
        return Ok(image);
    }
    if let Some(c) = control {
        c.check()?;
    }
    let threads = options.threads();
    match icc::Profile::parse(icc) {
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
/// they describe an RGB input, and grey profiles by their tone curve. PQ and HLG (HDR) images are tone-mapped for an SDR display: the
/// highlights are compressed so that the peak luminance the file gives, or else 1,000 cd/m²,
/// reaches white, while values up to half the reference white keep their level; use
/// [`decode_hdr`] for the full range. Files in a colour space heifer cannot convert (another ICC
/// input space) are refused with [`Error::Unsupported`].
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
    let color = OutputColor::Space(icc::TargetColorSpace::DisplayP3);
    decode_primary(bytes, options, None, color)
}

/// Like [`decode_display_p3`], at 8 bits per sample.
pub fn decode_display_p3_rgba8(bytes: &[u8], options: &Options) -> Result<Image<u8>, Error> {
    let color = OutputColor::Space(icc::TargetColorSpace::DisplayP3);
    decode_primary(bytes, options, None, color)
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
    decode_primary(bytes, options, None, OutputColor::Space(target.into()))
}

/// Like [`decode_color_space`], at 8 bits per sample.
pub fn decode_color_space_rgba8(
    bytes: &[u8],
    target: OutputColorSpace,
    options: &Options,
) -> Result<Image<u8>, Error> {
    decode_primary(bytes, options, None, OutputColor::Space(target.into()))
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
    let output = icc::OutputProfile::parse(output_icc, intent)?;
    let color = OutputColor::Profile(&output, black_point_compensation);
    decode_primary(bytes, options, None, color)
}

/// Like [`decode_to_icc`], at 8 bits per sample.
pub fn decode_to_icc_rgba8(
    bytes: &[u8],
    output_icc: &[u8],
    intent: RenderingIntent,
    black_point_compensation: bool,
    options: &Options,
) -> Result<Image<u8>, Error> {
    let output = icc::OutputProfile::parse(output_icc, intent)?;
    let color = OutputColor::Profile(&output, black_point_compensation);
    decode_primary(bytes, options, None, color)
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
    let file = format::heif(bytes)?;
    decode_region_item(&file, file.primary_id, region, options, None)
}

/// Like [`decode_region_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_region_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, Error> {
    control.check()?;
    let file = format::heif(bytes)?;
    decode_region_item(&file, file.primary_id, region, options, Some(control))
}

/// Like [`decode_region_with_options`], at 8 bits per sample.
pub fn decode_region_rgba8(
    bytes: &[u8],
    region: Region,
    options: &Options,
) -> Result<Image<u8>, Error> {
    let file = format::heif(bytes)?;
    decode_region_item(&file, file.primary_id, region, options, None)
}

/// Like [`decode_region_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_region_rgba8_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    control.check()?;
    let file = format::heif(bytes)?;
    decode_region_item(&file, file.primary_id, region, options, Some(control))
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
    let file = format::heif(bytes)?;
    decode_srgb_item_controlled(&file, file.primary_id, Some(region), options, None)
}

/// Like [`decode_region_srgb`], at 8 bits per sample.
pub fn decode_region_srgb_rgba8(
    bytes: &[u8],
    region: Region,
    options: &Options,
) -> Result<Image<u8>, Error> {
    let file = format::heif(bytes)?;
    decode_srgb_item_controlled(&file, file.primary_id, Some(region), options, None)
}

/// Like [`decode_region_srgb_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_region_srgb_rgba8_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    control.check()?;
    let file = format::heif(bytes)?;
    decode_srgb_item_controlled(&file, file.primary_id, Some(region), options, Some(control))
}

/// Decodes every top-level image of a HEIF/HEIC file, not just the primary one.
///
/// Most files hold a single image, so the result has one entry, equal to [`decode`]. Files that
/// hold several (bursts, "collections", Apple dynamic HEIF) yield one image per picture, skipping
/// their thumbnails, tiles and auxiliary planes; see [`HeifFile::top_level_image_ids`].
///
/// The images are held together: past about three times [`Options::max_pixels`], this is an error,
/// and [`decode_item`] decodes them one by one.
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

/// An auxiliary image of a HEIF image: a depth map, an alpha plane, a gain map or another
/// refinement stored next to the image and referencing it.
///
/// Obtain the list with [`auxiliary_images`] for the primary image, or
/// [`item_auxiliary_images`] for any image.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuxiliaryImage {
    /// Item ID, to pass to [`decode_auxiliary`].
    pub id: ItemId,
    /// Item type, e.g. `hvc1` or `grid`.
    pub item_type: FourCC,
    /// Auxiliary type (`auxC` URN), e.g. `urn:mpeg:hevc:2015:auxid:2` for a depth map.
    pub urn: String,
    /// Width in pixels from the `ispe` property, `0` when the item has none.
    pub width: u32,
    /// Height in pixels from the `ispe` property, `0` when the item has none.
    pub height: u32,
    /// Bits per sample, from the `pixi` property, else the HEVC configuration, else 8.
    pub bit_depth: u8,
}

impl AuxiliaryImage {
    /// Whether this is an alpha plane.
    pub fn is_alpha(&self) -> bool {
        is_alpha_urn(&self.urn)
    }

    /// Whether this is a depth map.
    pub fn is_depth(&self) -> bool {
        is_depth_urn(&self.urn)
    }

    /// Whether this is an HDR gain map, such as Apple's or Samsung's.
    pub fn is_gain_map(&self) -> bool {
        self.urn == hdr::APPLE_GAIN_MAP || self.urn.ends_with(":aux:hdrgainmap")
    }
}

/// Lists the auxiliary images of the primary image: depth maps of Portrait photos, gain maps,
/// alpha planes and any other refinement.
///
/// The primary image itself is not listed, and neither are thumbnails or grid tiles. Use
/// [`decode_auxiliary`] to decode one of them.
pub fn auxiliary_images(bytes: &[u8]) -> Result<Vec<AuxiliaryImage>, Error> {
    let file = format::heif(bytes)?;
    item_auxiliary_images(&file, file.primary_id)
}

/// Lists the auxiliary images of one image item (an `auxl` reference), in file order.
pub fn item_auxiliary_images(
    file: &HeifFile<'_>,
    id: ItemId,
) -> Result<Vec<AuxiliaryImage>, Error> {
    let mut images = Vec::new();
    for aux in file.auxiliary_items(id) {
        let item = file.item(aux)?;
        let properties: Vec<&Property> = file.item_properties(aux)?.collect();
        // Without an `auxC` type the item cannot be interpreted: skip it.
        let Some(urn) = properties.iter().find_map(|p| match p {
            Property::AuxiliaryType(urn) => Some(urn.clone()),
            _ => None,
        }) else {
            continue;
        };
        let (width, height) = file.image_size(aux)?.unwrap_or((0, 0));
        let bit_depth = item_bit_depth(file, aux)?.unwrap_or(8);
        images.push(AuxiliaryImage {
            id: aux,
            item_type: item.item_type,
            urn,
            width,
            height,
            bit_depth,
        });
    }
    Ok(images)
}

/// Bits per sample of an item: from its `pixi` property, else its HEVC configuration, else from
/// the first input of a derived image (a grid's first tile).
fn item_bit_depth(file: &HeifFile<'_>, id: ItemId) -> Result<Option<u8>, Error> {
    let mut current = Some(id);
    for _ in 0..MAX_DEPTH {
        let Some(item) = current else { return Ok(None) };
        let properties: Vec<&Property> = file.item_properties(item)?.collect();
        if let Some(bits) = properties.iter().find_map(|p| match p {
            Property::PixelInfo(channels) => channels.first().copied(),
            _ => None,
        }) {
            return Ok(Some(bits));
        }
        if let Some(config) = file.hevc_config(item)? {
            return Ok(Some(config.bit_depth_luma));
        }
        if let Some(config) = file.uncompressed_config(item)? {
            if let Some(component) = config.components.first() {
                return Ok(Some(u8::try_from(component.bit_depth).unwrap_or(8)));
            }
        }
        current = file
            .referenced_items(item, b"dimg")
            .first()
            .copied()
            .filter(|&first| first != item);
    }
    Ok(None)
}

/// Decodes an auxiliary image by item ID, with its own crop, rotation and mirror transforms
/// applied (the transforms of the primary image are not applied on top).
///
/// The result is an RGBA [`Image`] like [`decode`]; monochrome auxiliary images such as depth
/// maps have their sample replicated in the red, green and blue channels.
pub fn decode_auxiliary(bytes: &[u8], id: ItemId) -> Result<Image, Error> {
    decode_auxiliary_with_options(bytes, id, &Options::default())
}

/// Like [`decode_auxiliary`], with options.
pub fn decode_auxiliary_with_options(
    bytes: &[u8],
    id: ItemId,
    options: &Options,
) -> Result<Image, Error> {
    let file = format::heif(bytes)?;
    decode_item_with(&file, id, 0, options)
}

/// Decodes the auxiliary image of the primary image whose type is `urn`, or `None` when the
/// file has no such auxiliary image.
///
/// For example [`DEPTH_URN`] selects the depth map. When several auxiliary images share a type,
/// the first one is decoded.
pub fn decode_auxiliary_urn(bytes: &[u8], urn: &str) -> Result<Option<Image>, Error> {
    decode_auxiliary_urn_with_options(bytes, urn, &Options::default())
}

/// Like [`decode_auxiliary_urn`], with options.
pub fn decode_auxiliary_urn_with_options(
    bytes: &[u8],
    urn: &str,
    options: &Options,
) -> Result<Option<Image>, Error> {
    let file = format::heif(bytes)?;
    let Some(aux) = item_auxiliary_images(&file, file.primary_id)?
        .into_iter()
        .find(|aux| aux.urn == urn)
    else {
        return Ok(None);
    };
    Ok(Some(decode_item_with(&file, aux.id, 0, options)?))
}

fn decode_all_images<S: Sample>(
    bytes: &[u8],
    options: &Options,
    color: OutputColor<'_>,
) -> Result<Vec<Image<S>>, Error> {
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
    let file = &format::heif(bytes)?;
    // All images are held at once, and many small ones can each take a large decode: their headers
    // tell before the first one is decoded.
    let max_pixels = options.max_canvas_for::<S>();
    let limit = max_pixels.saturating_mul(DERIVED_PIXEL_MULTIPLIER);
    let max_held = options.max_held::<S>();
    let ids = file.top_level_image_ids();
    let cache = HevcConfigCache::new(file);
    let (mut decoded, mut held, mut largest) = (0u64, 0u64, 0u64);
    for &id in &ids {
        let cost = check_derived_graph(file, id, max_pixels, max_held, None, Some(&cache))?;
        let (width, height, ..) = item_core_info_inner(file, id, 1, None, Some(&cache))?;
        decoded = decoded.saturating_add(cost.pixels);
        held = held.saturating_add(u64::from(width) * u64::from(height));
        largest = largest.max(cost.held);
    }
    // The last image to be decoded is also in `held`.
    if decoded > limit.saturating_mul(2) || held > limit || held.max(largest) > max_held {
        return Err(Error::LimitExceeded(
            "images too large to decode together: decode them one by one",
        ));
    }
    let images = ids
        .into_iter()
        .map(|id| decode_item_to_cached(file, id, options, None, color, Some(&cache)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(images)
}

/// Decodes an item and converts it to sRGB. A PQ or HLG item decoded to 8 bits is decoded and
/// tone-mapped at its coded depth first: 8-bit PQ codes would band once linearised.
pub(crate) fn decode_srgb_item<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
) -> Result<Image<S>, Error> {
    decode_srgb_item_controlled(file, id, None, options, None)
}

pub(crate) fn decode_srgb_item_controlled<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    region: Option<Region>,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Image<S>, Error> {
    decode_color_item_controlled(
        file,
        id,
        region,
        options,
        control,
        icc::TargetColorSpace::Srgb,
        None,
    )
}

fn decode_color_item_controlled<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    region: Option<Region>,
    options: &Options,
    control: Option<&DecodeControl>,
    target: icc::TargetColorSpace,
    cache: Option<&HevcConfigCache>,
) -> Result<Image<S>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let hdr = file.icc_profile(id)?.is_none()
        && matches!(nclx_cached(file, id, cache)?, Some((_, 16 | 18)));
    if !hdr || S::depth(16) == 16 {
        let within = InGrid {
            hevc_cache: cache,
            ..InGrid::default()
        };
        let image = match region {
            Some(r) => decode_region_item::<S>(file, id, r, options, control)?,
            None => decode_item_in::<S>(file, id, 0, options, control, within)?,
        };
        return to_target_color_with_options(file, id, image, options, control, target, cache);
    }
    // The 16-bit image, then both 8-bit copies next to it.
    let options = &options.with_memory_share(1, 2);
    let within = InGrid {
        hevc_cache: cache,
        ..InGrid::default()
    };
    let wide_raw = match region {
        Some(r) => decode_region_item::<u16>(file, id, r, options, control)?,
        None => decode_item_in::<u16>(file, id, 0, options, control, within)?,
    };
    let wide = to_target_color_with_options(file, id, wide_raw, options, control, target, cache)?;
    if let Some(c) = control {
        c.check()?;
    }
    // Only `u8` has a depth below 16.
    Ok(Image::new(
        wide.width,
        wide.height,
        8,
        wide.has_alpha,
        wide.to_rgba8()
            .into_iter()
            .map(|v| S::from_u16(v.into()))
            .collect(),
    ))
}

/// Converts a decoded image to sRGB from its ICC profile, else from its `nclx` colour
/// information, else leaves it untouched. When `options.fallback_to_coded_color` is set, an
/// unsupported ICC profile or transfer leaves the decoded image untouched instead of failing.
pub(crate) fn to_srgb_with_options_controlled<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    image: Image<S>,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Image<S>, Error> {
    to_target_color_with_options(
        file,
        id,
        image,
        options,
        control,
        icc::TargetColorSpace::Srgb,
        None,
    )
}

fn to_target_color_with_options<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    mut image: Image<S>,
    options: &Options,
    control: Option<&DecodeControl>,
    target: icc::TargetColorSpace,
    cache: Option<&HevcConfigCache>,
) -> Result<Image<S>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if let Some(icc) = file.icc_profile(id)? {
        return convert_icc_controlled(icc, image, options, OutputColor::Space(target), control);
    }
    let peak_nits = file
        .content_light_level(id)?
        .map(|c| f32::from(c.max_content_light_level))
        .filter(|&v| v > 0.0)
        .or_else(|| {
            file.mastering_display_colour_volume(id)
                .ok()
                .flatten()
                .map(|m| m.max_display_mastering_luminance as f32 / 10_000.0)
                .filter(|&v| v > 0.0)
        });
    match nclx_cached(file, id, cache)? {
        Some((primaries, transfer)) => match icc::from_primaries_to_controlled(
            &mut image,
            primaries,
            transfer,
            peak_nits,
            target,
            options.threads(),
            control,
        ) {
            Ok(()) => Ok(image),
            Err(Error::Unsupported(_)) if options.fallback_to_coded_color => Ok(image),
            Err(e) => Err(e),
        },
        None => Ok(image),
    }
}

#[allow(clippy::too_many_arguments)]
fn to_output_profile_with_options<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    mut image: Image<S>,
    options: &Options,
    control: Option<&DecodeControl>,
    output: &icc::OutputProfile,
    bpc: bool,
    cache: Option<&HevcConfigCache>,
) -> Result<Image<S>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if let Some(icc) = file.icc_profile(id)? {
        return convert_icc_controlled(
            icc,
            image,
            options,
            OutputColor::Profile(output, bpc),
            control,
        );
    }
    let peak_nits = file
        .content_light_level(id)?
        .map(|c| f32::from(c.max_content_light_level))
        .filter(|&v| v > 0.0)
        .or_else(|| {
            file.mastering_display_colour_volume(id)
                .ok()
                .flatten()
                .map(|m| m.max_display_mastering_luminance as f32 / 10_000.0)
                .filter(|&v| v > 0.0)
        });
    match nclx_cached(file, id, cache)? {
        Some((primaries, transfer)) => match icc::from_primaries_to_output_profile_controlled(
            &mut image,
            primaries,
            transfer,
            peak_nits,
            output,
            bpc,
            options.threads(),
            control,
        ) {
            Ok(()) => Ok(image),
            Err(Error::Unsupported(_)) if options.fallback_to_coded_color => Ok(image),
            Err(e) => Err(e),
        },
        None => Ok(image),
    }
}

/// The colour primaries and transfer characteristics of an item, or of the first source of a
/// derived image (a grid's tiles), following the `dimg` references: the `nclx` colour
/// information when present, else the HEVC VUI of a coded item.
pub(crate) fn nclx(file: &HeifFile<'_>, id: ItemId) -> Result<Option<(u16, u16)>, Error> {
    nclx_cached(file, id, None)
}

fn nclx_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<Option<(u16, u16)>, Error> {
    let mut current = Some(id);
    for _ in 0..MAX_DEPTH {
        let Some(item) = current else { return Ok(None) };
        if let Some(colour) = item_nclx(file, item)? {
            return Ok(Some(colour));
        }
        // Phones leave the colours of SDR video (transfer 1, 6, 14, 15) in the stream of the tiles
        // of sRGB photos: without `nclx`, those are sRGB, as MIAF says and macOS shows them.
        if let Some(colour) = vui_colour_cached(file, item, cache)?
            && (item == id || !matches!(colour.1, 1 | 6 | 14 | 15))
        {
            return Ok(Some(colour));
        }
        #[cfg(feature = "avif")]
        if let Some(colour) = av1::colour(file, item)? {
            return Ok(Some(colour));
        }
        current = file
            .referenced_items(item, b"dimg")
            .first()
            .copied()
            .filter(|&first| first != item);
    }
    Ok(None)
}

/// The `nclx` primaries and transfer characteristics of an item, if it has a `colr` property.
fn item_nclx(file: &HeifFile<'_>, id: ItemId) -> Result<Option<(u16, u16)>, Error> {
    Ok(file.item_properties(id)?.find_map(|p| match p {
        Property::Color(ColorInfo::Nclx {
            primaries,
            transfer,
            ..
        }) => Some((*primaries, *transfer)),
        _ => None,
    }))
}

/// The colour primaries and transfer characteristics declared by the HEVC VUI of a coded item,
/// when both are specified (not 2, "unspecified"). Some encoders write them only there, e.g.
/// for HDR HEIC files that have no `nclx` property.
#[cfg(feature = "heic")]
fn vui_colour_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<Option<(u16, u16)>, Error> {
    let item_type = file.item(id)?.item_type;
    if item_type != FourCC(*b"hvc1") && item_type != FourCC(*b"hev1") {
        return Ok(None);
    }
    let cached_hit = if let Some(cache) = cache {
        match cache.get_with_config(file, id, None)? {
            CacheLookup::Hit(_, cached) => {
                if let Some(colour) = cached.meta.vui_colour {
                    return Ok(Some(colour));
                }
                if item_type == FourCC(*b"hvc1") {
                    return Ok(None);
                }
                true
            }
            CacheLookup::Failed(err) => return Err(err.into()),
            CacheLookup::Uncached => false,
        }
    } else {
        false
    };
    if !cached_hit {
        let Some(config) = file.hevc_config(id)? else {
            return Ok(None);
        };
        // Parameter sets are normally in `hvcC`; `hev1` streams may also carry them in-band, in
        // which case the reconstructed Annex B stream is the only place to find the SPS.
        let sets = parse_base_parameter_sets(&config.nal_units)?;
        if let Some(colour) = sps_colour(&sets) {
            return Ok(Some(colour));
        }
        if item_type == FourCC(*b"hvc1") {
            return Ok(None);
        }
    }
    let mut sets = ParameterSets::default();
    sets.add_raw_units(split_annex_b(&file.hevc_bitstream(id)?), true, None)?;
    Ok(sps_colour(&sets))
}

#[cfg(not(feature = "heic"))]
fn vui_colour_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    _cache: Option<&HevcConfigCache>,
) -> Result<Option<(u16, u16)>, Error> {
    vui_colour(file, id)
}

/// The colour primaries and transfer characteristics declared by the VUI of a parsed SPS, when
/// both are specified.
#[cfg(feature = "heic")]
fn sps_colour(sets: &ParameterSets) -> Option<(u16, u16)> {
    sets.sps.iter().flatten().find_map(|sps| {
        let vui = sps.vui.as_ref()?;
        (vui.colour_primaries != 2 && vui.transfer_characteristics != 2).then_some((
            u16::from(vui.colour_primaries),
            u16::from(vui.transfer_characteristics),
        ))
    })
}

/// Decodes the smallest supported thumbnail of the primary image (a `thmb` item, such as the
/// 320×240 preview of iPhone photos), or `None` if the file has none: much faster than decoding
/// the image.
///
/// JPEG thumbnails are used only without others, as in the files of Fujifilm cameras: the smallest
/// one with the shape of the photo, since the others may have black bars. They are turned as the
/// photo is, unless they tell their own rotation. Without the `jpeg` feature, or if no thumbnail
/// has a supported type, this returns [`Error::Unsupported`].
pub fn decode_thumbnail(bytes: &[u8]) -> Result<Option<Image>, Error> {
    decode_thumbnail_with_options(bytes, &Options::default())
}

fn is_decodable_item_type(file: &HeifFile<'_>, id: ItemId) -> bool {
    let Ok(item) = file.item(id) else {
        return false;
    };
    matches!(
        &item.item_type.0,
        b"hvc1" if cfg!(feature = "heic")
    ) || matches!(
        &item.item_type.0,
        b"av01" if cfg!(feature = "avif")
    ) || matches!(&item.item_type.0, b"unci" | b"grid" | b"iovl" | b"iden")
}

pub(crate) fn smallest_thumbnail_id(file: &HeifFile<'_>) -> Option<ItemId> {
    // Prefer the smallest decodable thumbnail (camera HIF files often include a tiny `jpeg`
    // thumbnail with black bars alongside HEVC `hvc1` thumbnails).
    let size = |id| file.image_size(id).ok().flatten();
    let photo = size(file.primary_id);
    let thumbnails = file.referencing_items(file.primary_id, b"thmb");
    thumbnails.iter().copied().min_by_key(|&id| {
        let size = size(id);
        let rank = if is_decodable_item_type(file, id) {
            0
        } else if !cfg!(feature = "jpeg") || !is_jpeg(file, id) {
            3
        } else if photo.zip(size).is_some_and(|(a, b)| same_shape(a, b)) {
            1
        } else {
            2
        };
        let area = size.map_or(u64::MAX, |(w, h)| u64::from(w) * u64::from(h));
        (rank, area)
    })
}

fn is_jpeg(file: &HeifFile<'_>, id: ItemId) -> bool {
    file.item(id).is_ok_and(|item| item.item_type.0 == *b"jpeg")
}

/// Whether two sizes have the same ratio, within 2%: thumbnails are rounded to whole pixels.
fn same_shape(a: (u32, u32), b: (u32, u32)) -> bool {
    let (x, y) = (
        u64::from(a.0) * u64::from(b.1),
        u64::from(a.1) * u64::from(b.0),
    );
    x.abs_diff(y) <= x / 50
}

/// Decodes the thumbnail of the primary image that [`decode_thumbnail`] tells, in sRGB if `srgb`.
pub(crate) fn decode_thumbnail_item<S: Sample>(
    file: &HeifFile<'_>,
    options: &Options,
    srgb: bool,
) -> Result<Option<Image<S>>, Error> {
    let Some(id) = smallest_thumbnail_id(file) else {
        return Ok(None);
    };
    #[cfg(feature = "jpeg")]
    if is_jpeg(file, id) {
        let image = crate::jpeg::decode_thumbnail(file, id, options)?;
        return if srgb {
            to_srgb_with_options_controlled(file, id, image, options, None).map(Some)
        } else {
            Ok(Some(image))
        };
    }
    if srgb {
        decode_srgb_item(file, id, options).map(Some)
    } else {
        decode_item_with(file, id, 0, options).map(Some)
    }
}

/// Like [`decode_thumbnail`], with decoding options (such as [`Options::with_max_pixels`],
/// [`Options::with_max_memory_bytes`], and [`Options::with_max_threads`]).
pub fn decode_thumbnail_with_options(
    bytes: &[u8],
    options: &Options,
) -> Result<Option<Image>, Error> {
    let file = format::heif(bytes)?;
    decode_thumbnail_item(&file, options, false)
}

/// Like [`decode_thumbnail`], converting the thumbnail to 8-bit sRGB (half the memory on 10-bit
/// photos, ready for [`Image::into_rgb8`]).
pub fn decode_thumbnail_srgb_rgba8(
    bytes: &[u8],
    options: &Options,
) -> Result<Option<Image<u8>>, Error> {
    let file = format::heif(bytes)?;
    decode_thumbnail_item(&file, options, true)
}

/// Decodes one image item: coded (`hvc1`) or derived (`grid`, `iovl`, `iden`), then applies its
/// transformative properties.
pub fn decode_item(file: &HeifFile<'_>, id: ItemId, options: &Options) -> Result<Image, Error> {
    decode_item_with(file, id, 0, options)
}

/// The alpha plane of an image: an auxiliary item of that type which refers to it.
pub(crate) fn alpha_item(file: &HeifFile<'_>, id: ItemId) -> Result<Option<ItemId>, Error> {
    for aux in file.referencing_items(id, b"auxl") {
        if is_alpha_item(file, aux)? {
            return Ok(Some(aux));
        }
    }
    Ok(None)
}

pub(crate) fn alpha_item_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<Option<ItemId>, Error> {
    match cache {
        Some(cache) => cache.alpha_item(file, id),
        None => alpha_item(file, id),
    }
}

/// The properties that crop and turn an image, in the order in which they apply.
pub(crate) fn transforms<'a>(
    file: &'a HeifFile<'_>,
    id: ItemId,
) -> Result<impl Iterator<Item = &'a Property>, Error> {
    Ok(file.item_properties(id)?.filter(|p| {
        matches!(p, Property::CleanAperture { .. } | Property::Mirror(_))
            || matches!(p, Property::Rotation(q) if *q != 0)
    }))
}

/// Whether `alpha` (already resolved as the alpha auxiliary item of `id`) can be attached directly
/// by the decoder of `id`: a single picture of the same codec and size, cropped and turned with
/// `id`.
fn is_direct_alpha_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    alpha: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<bool, Error> {
    let kind = file.item(id)?.item_type;
    if file.item(alpha)?.item_type != kind || !file.referenced_items(alpha, b"pred").is_empty() {
        return Ok(false);
    }
    let size = |item_id| match &kind.0 {
        b"hvc1" => hvc1_info_cached(file, item_id, cache).map(|(w, h, ..)| (w, h)),
        b"av01" => av01_info(file, item_id).map(|(w, h, ..)| (w, h)),
        _ => unreachable!(),
    };
    if !matches!(&kind.0, b"hvc1" | b"av01") {
        return Ok(false);
    }
    let mut own = transforms(file, alpha)?.peekable();
    let same = own.peek().is_none() || own.eq(transforms(file, id)?);
    Ok(same && size(id)? == size(alpha)?)
}

/// The alpha plane of a coded image, if the decoder of the image attaches it: a single picture of
/// the same codec and size, which the transforms of the image crop and turn. Any other plane is an
/// image to decode on its own.
fn direct_alpha_item_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    cache: Option<&HevcConfigCache>,
) -> Result<Option<ItemId>, Error> {
    let Some(alpha) = alpha_item_cached(file, id, cache)? else {
        return Ok(None);
    };
    Ok(is_direct_alpha_cached(file, id, alpha, cache)?.then_some(alpha))
}

/// Whether the pixels of an image and of its alpha plane match once both are cropped and turned,
/// so that a part of the image only needs the same part of the plane.
pub(crate) fn alpha_is_aligned_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    alpha: ItemId,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<bool, Error> {
    let size = |id| item_core_info_inner(file, id, 1, control, cache).map(|(w, h, ..)| (w, h));
    Ok(
        (transforms(file, id)?.next().is_none() || transforms(file, alpha)?.next().is_some())
            && size(id)? == size(alpha)?,
    )
}

/// The tiles of a grid.
pub(crate) struct GridTiles<'a> {
    pub(crate) items: &'a [ItemId],
    pub(crate) columns: u32,
    pub(crate) rows: u32,
    /// Size of each tile, and of the grid.
    pub(crate) tile: (u32, u32),
    pub(crate) output: (u32, u32),
    pub(crate) bit_depth: u8,
    /// Whether the picture of each tile can be used as is, see [`is_plain_coded_image`].
    pub(crate) plain: bool,
    /// Whether the tiles leave no part of the grid empty.
    pub(crate) cover: bool,
}

/// The tiles of a grid, from the headers of the first one: all have its size and bit depth.
pub(crate) fn grid_tiles_cached<'a>(
    file: &'a HeifFile<'_>,
    id: ItemId,
    depth: u32,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<GridTiles<'a>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let grid = file.grid(id)?;
    let items = file.referenced_items(id, b"dimg");
    let (columns, rows) = (u32::from(grid.columns), u32::from(grid.rows));
    if items.is_empty() || items.len() != rows as usize * columns as usize {
        return Err(Error::Invalid(
            "grid tile count does not match its rows and columns",
        ));
    }
    let mut seen = HashSet::new();
    let plain = items
        .iter()
        .all(|&tile| !seen.insert(tile) || is_plain_coded_image(file, tile).unwrap_or(false));
    let size = file.image_size(items[0])?.filter(|_| plain);
    let coded_depth = if plain {
        coded_item_depth_cached(file, items[0], cache)?
    } else {
        None
    };
    let (tile, bit_depth) = match (size, coded_depth) {
        (Some(size), Some(bit_depth)) => (size, bit_depth),
        // Its size once cropped and turned.
        _ => {
            let (w, h, bit_depth, _) =
                item_core_info_inner(file, items[0], depth + 1, control, cache)?;
            ((w, h), bit_depth)
        }
    };
    if tile.0 == 0 || tile.1 == 0 {
        return Err(Error::Invalid("grid tile size is zero"));
    }
    // Tile positions (column × tile width) are computed in u32.
    let span = [(columns, tile.0), (rows, tile.1)].map(|(n, size)| u64::from(n) * u64::from(size));
    if span.iter().any(|&span| span > u64::from(u32::MAX)) {
        return Err(Error::Invalid("grid tiles span more than 2^32 samples"));
    }
    let output = (grid.output_width, grid.output_height);
    Ok(GridTiles {
        items,
        columns,
        rows,
        tile,
        output,
        bit_depth,
        plain,
        cover: span[0] >= u64::from(output.0) && span[1] >= u64::from(output.1),
    })
}

/// The part of a grid, and of its alpha plane if any, that a region needs.
pub(crate) struct GridRegionPlan {
    pub(crate) crop: (u32, u32, u32, u32),
    pub(crate) xform: GridTransform,
    pub(crate) roi_size: (u32, u32),
    pub(crate) bit_depth: u8,
    pub(crate) tile_ids: Vec<ItemId>,
    /// The alpha plane, of which the same region is needed.
    pub(crate) alpha: Option<ItemId>,
}

pub(crate) fn grid_region_plan(
    file: &HeifFile<'_>,
    id: ItemId,
    region: Region,
) -> Result<Option<GridRegionPlan>, Error> {
    grid_region_plan_cached(file, id, region, None, None)
}

fn grid_region_plan_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    region: Region,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<Option<GridRegionPlan>, Error> {
    if file.item(id)?.item_type.0 != *b"grid" {
        return Ok(None);
    }
    let alpha = alpha_item_cached(file, id, cache)?;
    if let Some(alpha) = alpha
        && !alpha_is_aligned_cached(file, id, alpha, control, cache)?
    {
        return Ok(None);
    }
    let (base_crop, xform) = grid_transforms(file, id)?;
    let grid = grid_tiles_cached(file, id, 0, control, cache)?;
    if !grid.cover {
        return Ok(None);
    }
    let (tw, th) = grid.tile;
    let (base_x, base_y, base_w, base_h) =
        base_crop.unwrap_or((0, 0, grid.output.0, grid.output.1));
    let (disp_w, disp_h) = xform.output_size(base_w, base_h);
    let rx = region.x.min(disp_w);
    let ry = region.y.min(disp_h);
    let rw = region.width.min(disp_w - rx);
    let rh = region.height.min(disp_h - ry);
    let (fx0, fx1, fy0, fy1) = if xform.swap_xy {
        (ry, ry + rh, rx, rx + rw)
    } else {
        (rx, rx + rw, ry, ry + rh)
    };
    let sx0 = if xform.flip_x { base_w - fx1 } else { fx0 };
    let sy0 = if xform.flip_y { base_h - fy1 } else { fy0 };
    let (cw, ch) = (fx1 - fx0, fy1 - fy0);
    let (cx, cy) = (base_x + sx0, base_y + sy0);
    let mut tile_ids = Vec::new();
    if cw > 0 && ch > 0 {
        for r in 0..grid.rows {
            let y0 = r * th;
            let iy0 = y0.max(cy);
            let iy1 = (y0 + th).min(grid.output.1).min(cy + ch);
            if iy0 >= iy1 {
                continue;
            }
            for c in 0..grid.columns {
                let x0 = c * tw;
                let ix0 = x0.max(cx);
                let ix1 = (x0 + tw).min(grid.output.0).min(cx + cw);
                if ix0 < ix1 {
                    tile_ids.push(grid.items[(r * grid.columns + c) as usize]);
                }
            }
        }
    }
    Ok(Some(GridRegionPlan {
        crop: (cx, cy, cw, ch),
        xform,
        roi_size: (rw, rh),
        bit_depth: grid.bit_depth,
        tile_ids,
        alpha,
    }))
}

pub(crate) fn decode_region_item<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    region: Region,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Image<S>, Error> {
    decode_region_at(file, id, 0, region, options, control, false)
}

fn decode_region_at<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    region: Region,
    options: &Options,
    control: Option<&DecodeControl>,
    is_alpha: bool,
) -> Result<Image<S>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("derived images nested too deeply"));
    }
    let is_alpha = is_alpha || is_alpha_item(file, id)?;
    let cache = HevcConfigCache::new(file);
    let Some(plan) = grid_region_plan_cached(file, id, region, control, Some(&cache))? else {
        let within = InGrid {
            alpha: is_alpha,
            hevc_cache: Some(&cache),
            ..InGrid::default()
        };
        // An alpha plane, which the check of the tiles of the image did not count.
        if depth > 0 {
            let max_pixels = options.max_canvas_for::<S>();
            let max_held = options.max_held::<S>();
            check_derived_graph(file, id, max_pixels, max_held, control, Some(&cache))?;
        }
        let full = decode_item_in::<S>(file, id, depth, options, control, within)?;
        return Ok(full.crop(region.x, region.y, region.width, region.height));
    };
    let max_pixels = options.max_canvas_for::<S>();
    let bit_depth = S::depth(plan.bit_depth);
    if plan.roi_size.0 == 0 || plan.roi_size.1 == 0 {
        let mut empty = Image::filled_samples(0, 0, bit_depth, [S::default(); 4]);
        empty.has_alpha = item_has_alpha_inner(file, id, depth, control, Some(&cache))?;
        return Ok(empty);
    }
    check_size(plan.roi_size.0, plan.roi_size.1, max_pixels)?;
    check_tiles(
        file,
        plan.tile_ids.iter().copied(),
        depth,
        max_pixels,
        control,
        Some(&cache),
    )?;
    let (mut image, applied) = decode_grid_controlled(
        file,
        id,
        depth,
        options,
        Some(plan.crop),
        plan.xform,
        control,
        true,
        None,
        is_alpha,
        &cache,
    )?;
    debug_assert!(applied);
    if let Some(alpha) = plan.alpha {
        let alpha = decode_region_at::<S>(file, alpha, depth + 1, region, options, control, true);
        let size = (image.width, image.height);
        if let Some(alpha) = Damage::alpha(control, alpha)? {
            attach_alpha_image(&mut image, &alpha, size)?;
        }
    }
    if image.has_alpha && !file.referenced_items(id, b"prem").is_empty() {
        unpremultiply(&mut image);
    }
    Ok(image)
}

pub(crate) fn decode_item_with<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    options: &Options,
) -> Result<Image<S>, Error> {
    decode_item_controlled(file, id, depth, options, None)
}

pub(crate) fn decode_item_controlled<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Image<S>, Error> {
    decode_item_in(file, id, depth, options, control, InGrid::default())
}

/// What the tile of a grid takes from it, or the source of an `iden` item from this one.
#[derive(Clone, Copy, Default)]
pub(crate) struct InGrid<'a> {
    /// Part of the tile that shows: chroma is not interpolated with the samples past it. The
    /// decoded image may end there.
    pub(crate) visible: Option<(u32, u32)>,
    /// The `nclx` colours of the derived image, and its item.
    pub(crate) colour: Option<(ItemId, ColorParams)>,
    /// Whether this item belongs to an alpha auxiliary plane (which honours its own signal range).
    pub(crate) alpha: bool,
    /// Shared per-`ipco` parsed `hvcC` cache across a derived-image decode.
    pub(crate) hevc_cache: Option<&'a HevcConfigCache>,
}

impl InGrid<'_> {
    pub(crate) const fn alpha() -> Self {
        Self {
            visible: None,
            colour: None,
            alpha: true,
            hevc_cache: None,
        }
    }
}

pub(crate) fn decode_item_in<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    options: &Options,
    control: Option<&DecodeControl>,
    within: InGrid<'_>,
) -> Result<Image<S>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("derived images nested too deeply"));
    }
    let own_cache = within
        .hevc_cache
        .is_none()
        .then(|| HevcConfigCache::new(file));
    let cache = within
        .hevc_cache
        .or(own_cache.as_ref())
        .expect("cache initialized");
    let mut within = InGrid {
        hevc_cache: Some(cache),
        ..within
    };
    let max_pixels = options.max_canvas_for::<S>();
    if depth == 0 {
        check_derived_graph(
            file,
            id,
            max_pixels,
            options.max_held::<S>(),
            control,
            Some(cache),
        )?;
    }
    let item = file.item(id)?;
    let is_alpha = within.alpha || is_alpha_item(file, id)?;
    within.alpha = is_alpha;
    if transforms(file, id)?.next().is_some() {
        within.visible = None;
    }
    let alpha = match alpha_item_cached(file, id, Some(cache))? {
        // Attached by the decoder of the image when direct; otherwise decoded separately below.
        Some(aux) if is_direct_alpha_cached(file, id, aux, Some(cache))? => None,
        other => other,
    };
    // A plane that is cropped or turned on its own goes with the image once that is done too.
    let alpha_is_last = match alpha {
        Some(alpha) => transforms(file, alpha)?.next().is_some(),
        None => false,
    };
    let mut fused_transforms = false;
    // Size before the leading `clap`, of an image that ends where the aperture does.
    let mut full_size = None;
    let mut cut = |(image, size): (Image<S>, (u32, u32))| {
        full_size = Some(size);
        image
    };
    let mut image = match &item.item_type.0 {
        b"hvc1" => cut(decode_hvc1(file, id, options, control, within)?),
        b"av01" => cut(decode_av01(file, id, options, control, within)?),
        b"unci" => cut(uncompressed::decode(file, id, options)?),
        b"grid" => {
            let grid = file.grid(id)?;
            full_size = Some((grid.output_width, grid.output_height));
            let (crop, xform) = if alpha.is_none() || alpha_is_last {
                grid_transforms(file, id)?
            } else {
                Default::default()
            };
            let (image, applied) = decode_grid_controlled(
                file,
                id,
                depth,
                options,
                crop,
                xform,
                control,
                false,
                within.colour,
                is_alpha,
                cache,
            )?;
            fused_transforms = applied;
            image
        }
        b"iovl" => decode_overlay(file, id, depth, options, control, is_alpha, cache)?,
        b"iden" => match file.referenced_items(id, b"dimg")[..] {
            [source] => {
                let colour = colour_for_inputs(file, id, within.colour)?;
                let within = InGrid {
                    visible: None,
                    colour,
                    alpha: is_alpha,
                    hevc_cache: Some(cache),
                };
                decode_item_in(file, source, depth + 1, options, control, within)?
            }
            _ => return Err(Error::Invalid("iden item without exactly one source")),
        },
        _ => {
            return Err(Error::Unsupported(format!(
                "image item type `{}`",
                item.item_type
            )));
        }
    };
    let attach_alpha = |image: &mut Image<S>, size| -> Result<(), Error> {
        let Some(alpha) = alpha else { return Ok(()) };
        let alpha = decode_item_in(
            file,
            alpha,
            depth + 1,
            options,
            control,
            InGrid {
                hevc_cache: Some(cache),
                ..InGrid::alpha()
            },
        );
        match Damage::alpha(control, alpha)? {
            Some(alpha) => attach_alpha_image(image, &alpha, size),
            None => Ok(()),
        }
    };
    if !alpha_is_last {
        let size = full_size.unwrap_or((image.width, image.height));
        attach_alpha(&mut image, size)?;
    }
    if !fused_transforms {
        let size = full_size.unwrap_or((image.width, image.height));
        let (crop, xform) = fold_transforms(size, transforms(file, id)?)?;
        if let Some((x, y, w, h)) = crop {
            image = image.into_cropped(x, y, w, h);
        }
        image = xform.apply(image);
    }
    if alpha_is_last {
        let size = (image.width, image.height);
        attach_alpha(&mut image, size)?;
    }
    if image.has_alpha && !file.referenced_items(id, b"prem").is_empty() {
        unpremultiply(&mut image);
    }
    Ok(image)
}

/// The `nclx` colours that the inputs of a derived image have when they do not tell their own.
pub(crate) fn colour_for_inputs(
    file: &HeifFile<'_>,
    id: ItemId,
    outer: Option<(ItemId, ColorParams)>,
) -> Result<Option<(ItemId, ColorParams)>, Error> {
    Ok(nclx_params(file, id)?
        .map(|params| (id, params))
        // YCgCo-Re and YCgCo-Ro change the bit depth, which only the headers of the input tell.
        .filter(|(_, params)| !matches!(params.matrix, 16 | 17))
        .or(outer))
}

/// The matrix and range of the `nclx` property of an item.
fn nclx_params(file: &HeifFile<'_>, id: ItemId) -> Result<Option<ColorParams>, Error> {
    Ok(file.item_properties(id)?.find_map(|p| match p {
        Property::Color(ColorInfo::Nclx {
            matrix, full_range, ..
        }) => Some(ColorParams {
            matrix: *matrix,
            full_range: *full_range,
        }),
        _ => None,
    }))
}

/// Colour parameters of an item: its `colr` (nclx) property if present, otherwise those of the
/// HEVC stream (ISO/IEC 23008-12 defers to the coded bitstream), otherwise those of the derived
/// image it is an input of. With the transfer code point when ICtCp (matrix 14) needs it.
fn color_params_view(
    file: &HeifFile<'_>,
    id: ItemId,
    view: &DecodedFrameView<'_>,
    outer: Option<(ItemId, ColorParams)>,
    cache: Option<&HevcConfigCache>,
) -> Result<(ColorParams, Option<u16>), Error> {
    let coded = ColorParams::from_view(view);
    let (owner, mut params) = match (nclx_params(file, id)?, outer) {
        (Some(params), _) => (id, params),
        (None, Some((owner, params))) if coded.matrix == 2 => {
            let full_range = params.full_range || coded.full_range;
            (
                owner,
                ColorParams {
                    full_range,
                    ..params
                },
            )
        }
        _ => (id, coded),
    };
    // "Unspecified" does not hide what the stream says.
    if params.matrix == 2 {
        params.matrix = coded.matrix;
    }
    if view.chroma_format() == 0 {
        return Ok((params, None));
    }
    let params = resolve_matrix_cached(file, owner, params, cache)?;
    let transfer = if params.matrix == 14 {
        nclx_cached(file, owner, cache)?.map(|(_, t)| t)
    } else {
        None
    };
    Ok((params, transfer))
}

/// Refuses colour matrices heifer cannot decode accurately.
///
/// Matrices 11 (YDzDx), 14 (ICtCp), 16 (YCgCo-Re) and 17 (YCgCo-Ro) are converted. Matrix 15
/// (IPT-C2, Dolby Vision Profile 5) stays refused because it requires proprietary RPU reshaping
/// metadata not carried in `nclx` and is reserved in ITU-T H.273.
pub(crate) fn check_matrix(matrix: u16) -> Result<(), Error> {
    match matrix {
        15 => Err(Error::Unsupported(format!("colour matrix {matrix}"))),
        _ => Ok(()),
    }
}

/// Replaces a matrix derived from the colour primaries, and refuses those heifer lacks.
pub(crate) fn resolve_matrix(
    file: &HeifFile<'_>,
    id: ItemId,
    params: ColorParams,
) -> Result<ColorParams, Error> {
    resolve_matrix_cached(file, id, params, None)
}

fn resolve_matrix_cached(
    file: &HeifFile<'_>,
    id: ItemId,
    mut params: ColorParams,
    cache: Option<&HevcConfigCache>,
) -> Result<ColorParams, Error> {
    match params.matrix {
        // Derived from the primaries, whose codes match those of their usual matrix.
        12 | 13 => {
            params.matrix = match nclx_cached(file, id, cache)? {
                Some((primaries @ (1 | 4..=7 | 9 | 12), _)) => primaries,
                _ => 2,
            }
        }
        matrix => check_matrix(matrix)?,
    }
    Ok(params)
}

/// Decodes an `hvc1` item, up to its [`aperture_end`], and gives its whole size.
fn decode_hvc1<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    control: Option<&DecodeControl>,
    within: InGrid<'_>,
) -> Result<(Image<S>, (u32, u32)), Error> {
    let max_pixels = options.max_canvas_for::<S>();
    let mut workspace = DecodeWorkspace::default();
    let (mut image, size) = decode_hvc1_rows(
        file,
        id,
        options,
        max_pixels,
        &mut workspace,
        control,
        within,
        |(width, height), bit_depth| {
            Ok(Image::<S>::filled_samples(
                width,
                height,
                S::depth(bit_depth),
                [S::default(); 4],
            ))
        },
        |image, part| part.convert_on(image, options.threads(), control, within.alpha),
    )?;

    if let Some(alpha) = direct_alpha_item_cached(file, id, within.hevc_cache)? {
        let view = decode_hevc_item_cached(
            file,
            alpha,
            hvc1_options(file, alpha, options, max_pixels, control, within)?,
            &mut workspace,
            within.hevc_cache,
            control,
        );
        if let Some(view) = Damage::alpha(control, view)? {
            // The alpha plane is the luma of the auxiliary image, with its own range.
            let (range, _) = color_params_view(file, alpha, &view, None, within.hevc_cache)?;
            attach_alpha_view(&mut image, &view, range.full_range)?;
        }
    }
    Ok((image, size))
}

fn hvc1_options(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    max_pixels: u64,
    control: Option<&DecodeControl>,
    within: InGrid<'_>,
) -> Result<DecodeOptions, Error> {
    let max_pixels = coded_pixels_cached(file, id, max_pixels, within.hevc_cache, control)?;
    Ok(DecodeOptions::new()
        .with_max_pixels(max_pixels)
        .with_max_threads(options.threads()))
}

/// Decodes an `hvc1` item without its alpha plane, and gives its rows from the top down to `take`,
/// with what `start` makes of the size up to its [`aperture_end`] and of its bit depth. Gives that
/// back, and the whole size.
#[allow(clippy::too_many_arguments)] // As many as an image and who takes it have.
pub(crate) fn decode_hvc1_rows<T: Send + Sync>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    max_pixels: u64,
    workspace: &mut DecodeWorkspace,
    control: Option<&DecodeControl>,
    within: InGrid<'_>,
    start: impl FnOnce((u32, u32), u8) -> Result<T, Error> + Send + Sync,
    mut take: impl FnMut(&mut T, &TileRows<'_, '_>) + Send + Sync,
) -> Result<(T, (u32, u32)), Error> {
    let (info_w, info_h, info_bd, _) = hvc1_info_cached(file, id, within.hevc_cache)?;
    check_size(info_w, info_h, max_pixels)?;
    if let Some(control) = control {
        workspace.set_cancel(control.cancel_flag());
    }
    // From the first rows, which come with the size of the picture.
    let mut started: Option<Result<_, Error>> = None;
    let mut start = Some(start);
    let mut begin = |view: &DecodedFrameView<'_>| {
        // `ispe` is authoritative; HEVC may code a slightly larger picture.
        let (width, height) = match file.image_size(id)? {
            Some((w, h)) => (w.min(view.width()), h.min(view.height())),
            None => (view.width(), view.height()),
        };
        let (params, transfer) =
            color_params_view(file, id, view, within.colour, within.hevc_cache)?;
        let [luma, chroma, ..] = view.bit_depth();
        let bit_depth = effective_rgb_depth(luma.max(chroma), params.matrix);
        // Parameter sets in the data of the item, where they are not allowed, can contradict it.
        if (width, height, bit_depth) != (info_w, info_h, info_bd) {
            return Err(Error::Invalid(
                "HEVC bitstream dimensions or bit depth do not match container header",
            ));
        }
        let end = match within.visible {
            Some((w, h)) => (w.min(width), h.min(height)),
            None => aperture_end(file, id, width, height)?,
        };
        let start = start.take().expect("only the first rows begin");
        Ok((start(end, bit_depth)?, params, transfer))
    };
    let mut taken = 0;
    let mut rows = |view: &DecodedFrameView<'_>, count: u32| {
        let Ok((to, params, transfer)) = started.get_or_insert_with(|| begin(view)) else {
            return false;
        };
        let part = TileRows {
            view,
            params: *params,
            transfer: *transfer,
            rows: taken..taken + count as usize,
        };
        take(to, &part);
        taken = part.rows.end;
        true
    };
    let result = match file.referenced_items(id, b"pred") {
        [] => decode_hevc_item_by_rows(
            file,
            id,
            hvc1_options(file, id, options, max_pixels, control, within)?,
            workspace,
            within.hevc_cache,
            control,
            &mut rows,
        ),
        refs => {
            let options = hvc1_options(file, id, options, max_pixels, control, within)?;
            let frame = decode_predicted(file, refs, id, options, control, within.hevc_cache)?;
            let crop = CropWindow::full(frame.widths, frame.heights);
            rows(&DecodedFrameView::U16(&frame, crop), crop.heights[0]);
            Ok(())
        }
    };
    if let Some(control) = control {
        control.check()?;
    }
    let to = match started {
        Some(started) => started?.0,
        None => return Err(result.err().unwrap_or(Error::Invalid("no picture"))),
    };
    result?;
    Ok((to, (info_w, info_h)))
}

/// Decodes an `av01` item (AVIF), with its alpha plane if any, like [`decode_hvc1`].
#[cfg(feature = "avif")]
fn decode_av01<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    control: Option<&DecodeControl>,
    within: InGrid<'_>,
) -> Result<(Image<S>, (u32, u32)), Error> {
    let max_pixels = options.max_canvas_for::<S>();
    let (info_w, info_h, info_bd, _) = av01_info(file, id)?;
    check_size(info_w, info_h, max_pixels)?;
    let alpha = direct_alpha_item_cached(file, id, within.hevc_cache)?;
    let decode = |id| av1::decode_frame(file, id, options, max_pixels);
    // WebAssembly without threads cannot spawn; `options.threads()` returns 1 there.
    let (frame, alpha) = match alpha {
        Some(alpha) if options.threads() > 1 => std::thread::scope(|s| {
            let worker = s.spawn(move || decode(alpha));
            let frame = decode(id);
            let plane = worker
                .join()
                .map_err(|_| Error::Invalid("AV1 alpha worker panicked"))?;
            Ok::<_, Error>((frame?, Some((alpha, plane))))
        })?,
        Some(alpha) => (decode(id)?, Some((alpha, decode(alpha)))),
        None => (decode(id)?, None),
    };
    let view = frame.as_view();
    // `ispe` is authoritative, within the decoded picture.
    let (width, height) = match file.image_size(id)? {
        Some((w, h)) => (w.min(view.width()), h.min(view.height())),
        None => (view.width(), view.height()),
    };
    let (params, transfer) = color_params_view(file, id, &view, within.colour, within.hevc_cache)?;
    let bit_depth = effective_rgb_depth(view.bit_depth()[0].max(8), params.matrix);
    if (width, height, bit_depth) != (info_w, info_h, info_bd) {
        return Err(Error::Invalid(
            "AV1 bitstream dimensions or bit depth do not match container header",
        ));
    }
    let (end_x, end_y) = match within.visible {
        Some((w, h)) => (w.min(width), h.min(height)),
        None => aperture_end(file, id, width, height)?,
    };
    let mut image = frame_view_to_rgba_sized_with_transfer(
        &view,
        params,
        transfer,
        end_x,
        end_y,
        options.threads(),
        None,
        within.alpha,
    );
    if let Some((id, alpha)) = alpha
        && let Some(alpha) = Damage::alpha(control, alpha)?
    {
        let view = alpha.as_view();
        // The alpha plane is the luma of the auxiliary image, with its own range.
        let (range, _) = color_params_view(file, id, &view, None, within.hevc_cache)?;
        attach_alpha_view(&mut image, &view, range.full_range)?;
    }
    Ok((image, (width, height)))
}

#[cfg(not(feature = "avif"))]
fn decode_av01<S: Sample>(
    _file: &HeifFile<'_>,
    _id: ItemId,
    _options: &Options,
    _control: Option<&DecodeControl>,
    _within: InGrid<'_>,
) -> Result<(Image<S>, (u32, u32)), Error> {
    Err(Error::Unsupported(
        "AVIF decoding requires the `avif` feature".into(),
    ))
}

/// A predictively coded image item (`pred` references, ISO/IEC 23008-12 §6.4.12): the items it
/// references, listed in decoding order, then the item itself, decoded as one HEVC sequence.
fn decode_predicted(
    file: &HeifFile<'_>,
    refs: &[ItemId],
    id: ItemId,
    options: DecodeOptions,
    control: Option<&DecodeControl>,
    cache: Option<&HevcConfigCache>,
) -> Result<Frame, Error> {
    let mut decoder = SequenceDecoder::new(options);
    if let Some(control) = control {
        decoder.set_cancel(control.cancel_flag());
    }
    #[cfg(feature = "heic")]
    let mut decode_one = |item: ItemId| -> Result<Frame, Error> {
        if let Some(cache) = cache {
            match cache.get_with_config(file, item, control)? {
                CacheLookup::Hit(config, cached) if cached.sets.is_some() => {
                    let data = file.item_data(item)?;
                    let units = hevc_sample_nal_units(config.nal_length_size, &data)?;
                    return Ok(decoder.decode_units(cached.sets.as_deref(), units)?);
                }
                CacheLookup::Failed(err) => return Err(err.into()),
                _ => {}
            }
        }
        let missing = heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC"));
        let config = file.hevc_config(item)?.ok_or(missing)?;
        let data = file.item_data(item)?;
        Ok(decoder.decode_units(None, hevc_nal_units(config, &data)?)?)
    };
    #[cfg(not(feature = "heic"))]
    let mut decode_one = |item: ItemId| -> Result<Frame, Error> {
        let _ = cache;
        Ok(decoder.decode(&file.hevc_bitstream(item)?)?)
    };
    for &item in refs {
        decode_one(item)?;
    }
    decode_one(id)
}

/// The parts of an image that do not decode, which [`DecodeControl::with_damaged_tiles`] accepts.
#[derive(Default)]
pub(crate) struct Damage<'a> {
    control: Option<&'a DecodeControl>,
    tiles: std::sync::atomic::AtomicUsize,
    first: std::sync::Mutex<Option<Error>>,
}

impl<'a> Damage<'a> {
    pub(crate) fn new(control: Option<&'a DecodeControl>) -> Self {
        Self {
            control: control.filter(|c| c.accepts_damaged_tiles()),
            ..Self::default()
        }
    }

    /// Counts a tile that failed with `error`, or gives the error back if it ends the decoding.
    pub(crate) fn accept(&self, error: Error) -> Result<(), Error> {
        if self.control.is_none() || matches!(error, Error::Cancelled | Error::LimitExceeded(_)) {
            return Err(error);
        }
        self.tiles
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut first = self.first.lock().unwrap_or_else(|e| e.into_inner());
        first.get_or_insert(error);
        Ok(())
    }

    /// Reports the damaged tiles out of `total`. An error if none is left.
    pub(crate) fn report(self, total: usize) -> Result<(), Error> {
        let tiles = self.tiles.into_inner();
        match self.first.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(error) if tiles >= total => Err(error),
            _ => {
                if let Some(control) = self.control {
                    control.report_damaged_tiles(tiles);
                }
                Ok(())
            }
        }
    }

    /// The alpha plane of an image, or `None` for a damaged one: the image stays opaque.
    pub(crate) fn alpha<T>(
        control: Option<&'a DecodeControl>,
        plane: Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let damage = Self::new(control);
        plane.map(Some).or_else(|error| {
            damage.accept(error)?;
            damage.report(usize::MAX)?;
            Ok(None)
        })
    }
}

/// What damaged tiles of a grid show: black, or opaque in an alpha plane.
pub(crate) fn damaged_pixel<S: Sample>(
    file: &HeifFile<'_>,
    grid: ItemId,
    bit_depth: u8,
) -> Result<[S; 4], Error> {
    let max = S::from_u16(((1u32 << bit_depth) - 1) as u16);
    let colour = if is_alpha_item(file, grid)? {
        max
    } else {
        S::default()
    };
    Ok([colour, colour, colour, max])
}

/// Decodes the picture of an `hvc1` item, whose data are only copied if the file scatters them.
fn decode_hevc_item_cached<'w>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: DecodeOptions,
    workspace: &'w mut DecodeWorkspace,
    cache: Option<&HevcConfigCache>,
    control: Option<&DecodeControl>,
) -> Result<DecodedFrameView<'w>, Error> {
    #[cfg(feature = "heic")]
    if let Some(cache) = cache {
        match cache.get_with_config(file, id, control)? {
            CacheLookup::Hit(config, cached) if cached.sets.is_some() => {
                let sets = cached.sets.as_deref().expect("checked");
                let data = file.item_data(id)?;
                let units = hevc_sample_nal_units(config.nal_length_size, &data)?;
                return Ok(decode_units_with_sets_view_into(sets, units, options, workspace)?.0);
            }
            CacheLookup::Failed(err) => return Err(err.into()),
            _ => {}
        }
    }
    #[cfg(not(feature = "heic"))]
    let _ = (cache, control);
    decode_hevc_item(file, id, options, workspace)
}

/// Like [`decode_hevc_item_cached`], giving the picture to `rows` from the top down, some of it
/// before the rest is decoded: see [`decode_units_by_rows`].
fn decode_hevc_item_by_rows(
    file: &HeifFile<'_>,
    id: ItemId,
    options: DecodeOptions,
    workspace: &mut DecodeWorkspace,
    cache: Option<&HevcConfigCache>,
    control: Option<&DecodeControl>,
    rows: &mut TakeRows<'_>,
) -> Result<(), Error> {
    #[cfg(feature = "heic")]
    if let Some(cache) = cache {
        match cache.get_with_config(file, id, control)? {
            CacheLookup::Hit(config, cached) if cached.sets.is_some() => {
                let data = file.item_data(id)?;
                let units = hevc_sample_nal_units(config.nal_length_size, &data)?;
                let sets = cached.sets.as_deref();
                return Ok(decode_units_by_rows(sets, units, options, workspace, rows)?);
            }
            CacheLookup::Failed(err) => return Err(err.into()),
            _ => {}
        }
    }
    #[cfg(not(feature = "heic"))]
    let _ = (cache, control);
    let missing = heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC"));
    let config = file.hevc_config(id)?.ok_or(missing)?;
    let data = file.item_data(id)?;
    let units = hevc_nal_units(config, &data)?;
    Ok(decode_units_by_rows(None, units, options, workspace, rows)?)
}

fn decode_hevc_item<'w>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: DecodeOptions,
    workspace: &'w mut DecodeWorkspace,
) -> Result<DecodedFrameView<'w>, Error> {
    let missing = heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC"));
    let config = file.hevc_config(id)?.ok_or(missing)?;
    let data = file.item_data(id)?;
    let units = hevc_nal_units(config, &data)?;
    Ok(decode_units_view_into(units, options, workspace)?.0)
}

/// Whether an `auxC` / `auxi` type denotes an alpha plane.
pub(crate) fn is_alpha_urn(urn: &str) -> bool {
    matches!(
        urn,
        "urn:mpeg:hevc:2015:auxid:1" | "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
    )
}

/// Whether an `auxC` type denotes a depth map.
fn is_depth_urn(urn: &str) -> bool {
    matches!(
        urn,
        "urn:mpeg:hevc:2015:auxid:2" | "urn:mpeg:mpegB:cicp:systems:auxiliary:depth"
    )
}

/// Whether an item is an auxiliary image of type alpha.
pub(crate) fn is_alpha_item(file: &HeifFile<'_>, id: ItemId) -> Result<bool, Error> {
    Ok(file
        .item_properties(id)?
        .any(|p| matches!(p, Property::AuxiliaryType(t) if is_alpha_urn(t))))
}

fn copy_alpha_plane<P: Copy + Into<f64>, S: Sample>(
    image: &mut Image<S>,
    plane: &[P],
    stride: usize,
    crop: CropWindow,
    bd: u8,
    full_range: bool,
) {
    let (offset, span) = if full_range {
        (0.0, f64::from((1u32 << bd) - 1))
    } else {
        let unit = 2f64.powi(i32::from(bd) - 8);
        (16.0 * unit, 219.0 * unit)
    };
    let max = f64::from(image.max_value());
    let img_w = image.width as usize;
    let img_h = image.height as usize;
    let (ax0, ay0) = (crop.x[0] as usize, crop.y[0] as usize);
    for y in 0..img_h {
        let src_row = &plane[(ay0 + y) * stride + ax0..];
        for x in 0..img_w {
            let a = src_row[x].into();
            let a = ((a - offset) / span * max).round().clamp(0.0, max);
            image.data[(y * img_w + x) * 4 + 3] = S::from_u16(a as u16);
        }
    }
}

/// Attaches the luma plane of a decoded auxiliary `alpha` view to `image`.
pub(crate) fn attach_alpha_view<S: Sample>(
    image: &mut Image<S>,
    alpha: &DecodedFrameView<'_>,
    full_range: bool,
) -> Result<(), Error> {
    let crop = alpha.crop();
    // The alpha plane must cover the image: anything smaller would be read out of bounds.
    if crop.widths[0] < image.width || crop.heights[0] < image.height {
        return Err(Error::Unsupported(
            "alpha plane smaller than the image".into(),
        ));
    }
    let bd = alpha.bit_depth()[0];
    match *alpha {
        DecodedFrameView::U8(f, _) => {
            copy_alpha_plane(
                image,
                &f.planes[0],
                f.widths[0] as usize,
                crop,
                bd,
                full_range,
            );
        }
        DecodedFrameView::U16(f, _) => {
            copy_alpha_plane(
                image,
                &f.planes[0],
                f.widths[0] as usize,
                crop,
                bd,
                full_range,
            );
        }
    }
    image.has_alpha = true;
    Ok(())
}

/// Divides the colours by alpha, for files that store them multiplied by it (`prem` references).
pub(crate) fn unpremultiply<S: Sample>(image: &mut Image<S>) {
    let max = u32::from(image.max_value());
    for pixel in image.data.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3].to_u16());
        if alpha == max {
            continue;
        }
        for sample in &mut pixel[..3] {
            let color = u32::from(sample.to_u16()) * max + alpha / 2;
            // Nothing is left of the colour of a transparent pixel.
            *sample = S::from_u16(color.checked_div(alpha).unwrap_or(0).min(max) as u16);
        }
    }
}

/// Uses the first channel of a decoded alpha image (e.g. a grid of monochrome tiles) as the
/// alpha channel of `image`, the top left part of an image of `size` to which the plane is scaled.
pub(crate) fn attach_alpha_image<S: Sample>(
    image: &mut Image<S>,
    alpha: &Image<S>,
    size: (u32, u32),
) -> Result<(), Error> {
    if alpha.width == 0 || alpha.height == 0 {
        return Err(Error::Invalid("alpha plane without pixels"));
    }
    let (from, to) = (u32::from(alpha.max_value()), u32::from(image.max_value()));
    let to_depth = |a: u32| S::from_u16(((a * to + from / 2) / from) as u16);
    let width = image.width as usize;
    let rows = image.data.chunks_exact_mut((width * 4).max(1));
    let sample = |x: usize, y: usize| alpha.data[(y * alpha.width as usize + x) * 4].to_u16();
    if (alpha.width, alpha.height) == size {
        for (y, row) in rows.enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                pixel[3] = to_depth(u32::from(sample(x, y)));
            }
        }
    } else {
        // Bilinear, between the centres of the samples: the two on each side and the weight of
        // the second, out of 256.
        let around = |i: usize, from: u32, to: u32| {
            let (from, to) = (i64::from(from), i64::from(to));
            let at = ((2 * i as i64 + 1) * from - to) * 128 / to;
            let at = at.clamp(0, (from - 1) * 256) as usize;
            let next = (at / 256 + 1).min(from as usize - 1);
            (at / 256, next, at as u64 % 256)
        };
        let columns: Vec<_> = (0..width).map(|x| around(x, alpha.width, size.0)).collect();
        for (y, row) in rows.enumerate() {
            let (above, below, down) = around(y, alpha.height, size.1);
            for (pixel, &(left, right, across)) in row.chunks_exact_mut(4).zip(&columns) {
                let mix = |a: u64, b: u64, weight: u64| a * (256 - weight) + b * weight;
                let on_row = |y| mix(sample(left, y).into(), sample(right, y).into(), across);
                let a = mix(on_row(above), on_row(below), down);
                pixel[3] = to_depth(((a + (1 << 15)) >> 16) as u32);
            }
        }
    }
    image.has_alpha = true;
    Ok(())
}

pub(crate) fn check_size(w: u32, h: u32, max_pixels: u64) -> Result<(), Error> {
    if w == 0 || h == 0 {
        return Err(Error::Invalid("image size is zero"));
    }
    if u64::from(w) * u64::from(h) > max_pixels {
        return Err(Error::LimitExceeded("image exceeds size limit"));
    }
    Ok(())
}

/// Left, top, width and height.
pub(crate) type Crop = (u32, u32, u32, u32);

/// Any composition of 90° rotations and reflections (`D4`) applied as flip-then-swap from
/// source `(sx, sy)` to destination `(dx, dy)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GridTransform {
    pub(crate) swap_xy: bool,
    pub(crate) flip_x: bool,
    pub(crate) flip_y: bool,
}

impl GridTransform {
    pub(crate) fn is_identity(self) -> bool {
        !self.swap_xy && !self.flip_x && !self.flip_y
    }

    fn then_rotate_ccw(&mut self, quarters: u8) {
        for _ in 0..quarters % 4 {
            if !self.swap_xy {
                self.swap_xy = true;
                self.flip_x = !self.flip_x;
            } else {
                self.swap_xy = false;
                self.flip_y = !self.flip_y;
            }
        }
    }

    fn then_mirror(&mut self, top_bottom: bool) {
        if top_bottom ^ self.swap_xy {
            self.flip_y = !self.flip_y;
        } else {
            self.flip_x = !self.flip_x;
        }
    }

    /// Turns a whole image, in at most two copies.
    pub(crate) fn apply<S: Sample>(self, image: Image<S>) -> Image<S> {
        match (self.swap_xy, self.flip_x, self.flip_y) {
            (false, false, false) => image,
            (false, true, false) => image.mirror(false),
            (false, false, true) => image.mirror(true),
            (false, true, true) => image.rotate_ccw(2),
            (true, true, false) => image.rotate_ccw(1),
            (true, false, true) => image.rotate_ccw(3),
            (true, false, false) => image.rotate_ccw(1).mirror(true),
            (true, true, true) => image.rotate_ccw(1).mirror(false),
        }
    }

    pub(crate) fn output_size(self, w: u32, h: u32) -> (u32, u32) {
        if self.swap_xy { (h, w) } else { (w, h) }
    }
}

/// The transforms of an image of `size` as one crop, if any, then one turn: a file can ask for
/// hundreds of them, which would each copy the image.
pub(crate) fn fold_transforms<'a>(
    size: (u32, u32),
    transforms: impl Iterator<Item = &'a Property>,
) -> Result<(Option<Crop>, GridTransform), Error> {
    let mut crop = None;
    let mut xform = GridTransform::default();
    for property in transforms {
        match *property {
            Property::CleanAperture {
                width,
                height,
                horiz_offset,
                vert_offset,
            } => {
                let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, size.0, size.1));
                let (w, h) = xform.output_size(cw, ch);
                let (x, y, w, h) = clap_rect(w, h, width, height, horiz_offset, vert_offset)?;
                // The same rectangle before the turns.
                let (x, y, w, h) = if xform.swap_xy {
                    (y, x, h, w)
                } else {
                    (x, y, w, h)
                };
                let x = if xform.flip_x { cw - x - w } else { x };
                let y = if xform.flip_y { ch - y - h } else { y };
                crop = Some((cx + x, cy + y, w, h));
            }
            Property::Rotation(q) => xform.then_rotate_ccw(q),
            Property::Mirror(top_bottom) => xform.then_mirror(top_bottom),
            _ => {}
        }
    }
    Ok((crop, xform))
}

/// The crop and the turn of a grid item.
pub(crate) fn grid_transforms(
    file: &HeifFile<'_>,
    id: ItemId,
) -> Result<(Option<Crop>, GridTransform), Error> {
    let grid = file.grid(id)?;
    fold_transforms(
        (grid.output_width, grid.output_height),
        transforms(file, id)?,
    )
}

/// Reusable per-worker decode buffers for plain grid tiles (`48`–`768` tiles per photo).
#[derive(Default)]
pub(crate) struct TileDecodeWorkspace {
    pub(crate) hevc: DecodeWorkspace,
    #[cfg(feature = "avif")]
    pub(crate) av1: Option<crate::color::NativeFrame>,
}

/// Reusable per-worker buffers for plain grid tiles (`48`–`768` tiles per photo).
pub(crate) struct GridWorkspace<S> {
    pub(crate) decode: TileDecodeWorkspace,
    pub(crate) color: ColorScratch,
    pub(crate) tile_rgba: Vec<S>,
}

impl<S> Default for GridWorkspace<S> {
    fn default() -> Self {
        Self {
            decode: TileDecodeWorkspace::default(),
            color: ColorScratch::default(),
            tile_rgba: Vec::new(),
        }
    }
}

/// Converts the `w × h` pixels at `(tx0, ty0)` of a tile and writes them with `xform` applied into
/// `dst_rows`, the row segments of the final image that the tile owns. Chroma is interpolated
/// inside the first `visible` columns and rows of the tile. Those of them that are in `part` are.
///
/// Rows go through a small buffer, so that they are still in the first cache when they become
/// columns.
#[allow(clippy::too_many_arguments)]
fn convert_tile_transformed<S: Sample>(
    part: &TileRows<'_, '_>,
    (tx0, ty0): (usize, usize),
    (w, h): (usize, usize),
    visible: (usize, usize),
    dst_rows: &mut [&mut [S]],
    xform: GridTransform,
    color: &mut ColorScratch,
    buffer: &mut Vec<S>,
    alpha_plane: bool,
) {
    const BAND: usize = 32;
    // The next chroma sample pair is all that interpolation needs past the pixels.
    let src_w = (tx0 + w + 2).min(visible.0);
    let src_h = (ty0 + h + 2).min(visible.1);
    let stride = src_w * 4;
    buffer.resize(stride * BAND, S::default());
    let [start, end] = [part.rows.start, part.rows.end].map(|row| row.saturating_sub(ty0).min(h));
    for y in (start..end).step_by(BAND) {
        let rows = BAND.min(end - y);
        let band = &mut buffer[..stride * rows];
        let out = band.chunks_exact_mut(stride);
        part.convert(out, ty0 + y, (src_w, src_h), color, alpha_plane);
        // Where the band goes among the rows of the tile, or columns once swapped.
        let at = if xform.flip_y { h - y - rows } else { y };
        copy_transformed(band, stride, (tx0, w), dst_rows, at, xform);
    }
}

/// Writes the rows of `src` (`w` pixels from column `x0` on) with `xform` applied into `dst_rows`,
/// from row `at` on, or from column `at` on when `xform` swaps the axes.
fn copy_transformed<S: Sample>(
    src: &[S],
    stride: usize,
    (x0, w): (usize, usize),
    dst_rows: &mut [&mut [S]],
    at: usize,
    xform: GridTransform,
) {
    let rows = src.len() / stride;
    let row = |y: usize| {
        let y = if xform.flip_y { rows - 1 - y } else { y };
        src[y * stride..][x0 * 4..(x0 + w) * 4].as_chunks::<4>().0
    };
    if !xform.swap_xy {
        for (y, dst) in dst_rows[at..at + rows].iter_mut().enumerate() {
            let dst = dst[..w * 4].as_chunks_mut::<4>().0;
            dst.copy_from_slice(row(y));
            if xform.flip_x {
                dst.reverse();
            }
        }
        return;
    }
    // Squares of N pixels, which the compiler transposes in vectors.
    const N: usize = 8;
    let source_x = |y: usize| if xform.flip_x { w - 1 - y } else { y };
    for by in (0..w).step_by(N) {
        let dst_rows = &mut dst_rows[by..w.min(by + N)];
        for bx in (0..rows).step_by(N) {
            if dst_rows.len() == N && bx + N <= rows {
                let x = source_x(by).min(source_x(by + N - 1));
                let square: [&[[S; 4]; N]; N] = std::array::from_fn(|i| {
                    row(bx + i)[x..]
                        .first_chunk()
                        .expect("the square is inside")
                });
                for (y, dst) in dst_rows.iter_mut().enumerate() {
                    let dst = &mut dst[(at + bx) * 4..(at + bx + N) * 4];
                    let dst: &mut [[S; 4]; N] =
                        dst.as_chunks_mut().0.first_chunk_mut().expect("N pixels");
                    let sx = source_x(by + y) - x;
                    *dst = std::array::from_fn(|i| square[i][sx]);
                }
                continue;
            }
            for (y, dst) in dst_rows.iter_mut().enumerate() {
                let dst = dst[(at + bx) * 4..].as_chunks_mut::<4>().0;
                for (i, px) in dst.iter_mut().enumerate().take(N.min(rows - bx)) {
                    *px = row(bx + i)[source_x(by + y)];
                }
            }
        }
    }
}

/// Rows of a plain tile that are ready to be converted.
pub(crate) struct TileRows<'v, 'f> {
    /// What the tile has from the first of these rows on.
    view: &'v DecodedFrameView<'f>,
    pub(crate) params: ColorParams,
    pub(crate) transfer: Option<u16>,
    /// Where they are in the tile.
    pub(crate) rows: std::ops::Range<usize>,
}

impl TileRows<'_, '_> {
    /// Converts the rows from `first` on, which is one of [`rows`](Self::rows), into `out`. The
    /// tile counts as `width × height` pixels.
    pub(crate) fn convert<'o, S: Sample + 'o>(
        &self,
        out: impl Iterator<Item = &'o mut [S]>,
        first: usize,
        (width, height): (usize, usize),
        scratch: &mut ColorScratch,
        alpha_plane: bool,
    ) {
        let above = self.rows.start;
        view_to_rgba_rows(
            self.view,
            self.params,
            self.transfer,
            out.take(self.rows.end - first),
            first - above,
            width,
            height.saturating_sub(above),
            scratch,
            alpha_plane,
        );
    }

    /// Converts the rows into their place in `image`.
    fn convert_on<S: Sample>(
        &self,
        image: &mut Image<S>,
        threads: usize,
        control: Option<&DecodeControl>,
        alpha_plane: bool,
    ) {
        let (width, height) = (image.width as usize, image.height as usize);
        let [start, end] = [self.rows.start, self.rows.end].map(|row| row.min(height));
        view_to_rgba_bands(
            self.view,
            self.params,
            self.transfer,
            &mut image.data[start * width * 4..end * width * 4],
            (width, height - start),
            threads,
            control,
            alpha_plane,
        );
    }
}

/// Decodes a tile and gives its rows from the top down to `take`, some of them before the rest is
/// decoded: an error may come after some, unless `whole`.
#[allow(clippy::too_many_arguments)] // As many as a tile and its grid have.
pub(crate) fn decode_plain_tile(
    file: &HeifFile<'_>,
    tile_id: ItemId,
    tw: u32,
    th: u32,
    bit_depth: u8,
    sample_depth: fn(u8) -> u8,
    colour: Option<(ItemId, ColorParams)>,
    mut hevc_options: DecodeOptions,
    ws: &mut TileDecodeWorkspace,
    cache: &HevcConfigCache,
    control: Option<&DecodeControl>,
    whole: bool,
    take: &mut (dyn FnMut(&TileRows<'_, '_>) + Send + Sync),
) -> Result<(), Error> {
    hevc_options.max_pixels =
        coded_pixels_cached(file, tile_id, hevc_options.max_pixels, Some(cache), control)?;
    let colours = |view: &DecodedFrameView<'_>| {
        let (params, transfer) = color_params_view(file, tile_id, view, colour, Some(cache))?;
        if file
            .image_size(tile_id)?
            .is_some_and(|size| size != (tw, th))
            || view.width() < tw
            || view.height() < th
            || sample_depth(effective_rgb_depth(
                view.bit_depth()[0].max(view.bit_depth()[1]),
                params.matrix,
            )) != bit_depth
        {
            return Err(Error::Invalid(
                "grid tiles have different sizes or bit depths",
            ));
        }
        Ok((params, transfer))
    };
    // From the first rows, which come with the size of the tile.
    let mut known = None;
    let mut taken = 0;
    let mut rows = |view: &DecodedFrameView<'_>, count: u32| {
        let known = known.get_or_insert_with(|| colours(view));
        let Ok((params, transfer)) = *known else {
            return false;
        };
        let end = taken + count as usize;
        take(&TileRows {
            view,
            params,
            transfer,
            rows: taken..end,
        });
        taken = end;
        true
    };
    #[cfg(feature = "avif")]
    if file.item(tile_id)?.item_type.0 == *b"av01" {
        // Grid tiles are decoded in parallel already.
        let options = Options::new()
            .with_max_pixels(hevc_options.max_pixels)
            .with_max_threads(1);
        let frame = ws.av1.insert(av1::decode_frame(
            file,
            tile_id,
            &options,
            hevc_options.max_pixels,
        )?);
        let view = frame.as_view();
        rows(&view, view.height());
        return known.map_or(Ok(()), |known| known.map(drop));
    }
    let (hevc, cache) = (&mut ws.hevc, Some(cache));
    let result = if whole {
        decode_hevc_item_cached(file, tile_id, hevc_options, hevc, cache, control).map(|view| {
            rows(&view, view.height());
        })
    } else {
        decode_hevc_item_by_rows(file, tile_id, hevc_options, hevc, cache, control, &mut rows)
    };
    // Rows that were refused stopped the decoder.
    known.map_or(Ok(()), |known| known.map(drop))?;
    result
}

#[allow(clippy::too_many_arguments)]
fn decode_grid_controlled<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    options: &Options,
    crop: Option<(u32, u32, u32, u32)>,
    xform: GridTransform,
    control: Option<&DecodeControl>,
    allow_large_grid_roi: bool,
    colour: Option<(ItemId, ColorParams)>,
    alpha_plane: bool,
    cache: &HevcConfigCache,
) -> Result<(Image<S>, bool), Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let grid = grid_tiles_cached(file, id, depth, control, Some(cache))?;
    let (tiles, columns, rows, plain) = (grid.items, grid.columns, grid.rows, grid.plain);
    let ((tw, th), (output_width, output_height)) = (grid.tile, grid.output);
    let bit_depth = S::depth(grid.bit_depth);
    let colour = colour_for_inputs(file, id, colour)?;
    let max_pixels = options.max_canvas_for::<S>();
    if allow_large_grid_roi {
        if let Some((_, _, cw, ch)) = crop {
            if cw > 0 && ch > 0 {
                check_size(cw, ch, max_pixels)?;
            }
        } else {
            check_size(output_width, output_height, max_pixels)?;
        }
    } else {
        check_size(output_width, output_height, max_pixels)?;
    }

    // The tile size comes from the file: reject values no real picture could have, and keep the
    // row stride within the canvas so that it cannot overflow on 32-bit targets.
    let tile_pixels = u64::from(tw) * u64::from(th);
    let (end_x, end_y) = aperture_end(file, id, output_width, output_height)?;
    if tile_pixels == 0 || tile_pixels > max_pixels {
        return Err(Error::Invalid("grid tile has an invalid size"));
    }
    let apply_xform = grid.cover && (!xform.is_identity() || crop.is_some());
    let damage = Damage::new(control);
    let accept_damage = |error: Error, tile: &std::sync::Mutex<Vec<&mut [S]>>| {
        damage.accept(error)?;
        let damaged_pixel = damaged_pixel::<S>(file, id, bit_depth)?;
        for row in tile.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            for pixel in row.chunks_exact_mut(4) {
                pixel.copy_from_slice(&damaged_pixel);
            }
        }
        Ok(())
    };
    let has_alpha = std::sync::atomic::AtomicBool::new(false);
    // Plain tiles are converted straight into the canvas; others need an intermediate image, which
    // may stop at the part that shows. When this grid already fans out across multiple worker
    // threads, child tiles run single-threaded so nested grids cannot multiply `max_threads`.
    let decode_tile = |tile_id: ItemId,
                       visible: (usize, usize),
                       tile_options: &Options|
     -> Result<Image<S>, Error> {
        let visible = (visible.0 as u32, visible.1 as u32);
        let within = InGrid {
            visible: Some(visible),
            colour,
            alpha: alpha_plane,
            hevc_cache: Some(cache),
        };
        let tile: Image<S> =
            decode_item_in(file, tile_id, depth + 1, tile_options, control, within)?;
        let size = (tile.width, tile.height);
        if (size != (tw, th) && size != visible) || tile.bit_depth != bit_depth {
            return Err(Error::Invalid(
                "grid tiles have different sizes or bit depths",
            ));
        }
        if tile.has_alpha {
            has_alpha.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(tile)
    };
    if apply_xform {
        let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, output_width, output_height));
        let (final_w, final_h) = xform.output_size(cw, ch);
        if final_w == 0 || final_h == 0 {
            return Ok((
                Image::filled_samples(final_w, final_h, bit_depth, [S::default(); 4]),
                true,
            ));
        }
        let mut canvas = Image::filled_samples(final_w, final_h, bit_depth, [S::default(); 4]);
        let stride = final_w as usize * 4;

        let active_cols: Vec<(u32, usize, usize)> = (0..columns)
            .filter_map(|c| {
                let x0 = c * tw;
                let ix0 = x0.max(cx);
                let ix1 = (x0 + tw).min(output_width).min(cx + cw);
                (ix0 < ix1).then(|| (c, (ix0 - x0) as usize, (ix1 - ix0) as usize))
            })
            .collect();
        let active_rows: Vec<(u32, usize, usize)> = (0..rows)
            .filter_map(|r| {
                let y0 = r * th;
                let iy0 = y0.max(cy);
                let iy1 = (y0 + th).min(output_height).min(cy + ch);
                (iy0 < iy1).then(|| (r, (iy0 - y0) as usize, (iy1 - iy0) as usize))
            })
            .collect();
        let (n_c, n_r) = (active_cols.len(), active_rows.len());
        struct TileJob {
            tile_id: ItemId,
            tx0: usize,
            ty0: usize,
            w: usize,
            h: usize,
            vis_w: usize,
            vis_h: usize,
            slot: usize,
        }
        let mut jobs = Vec::with_capacity(n_c * n_r);
        let n_xb = if xform.swap_xy { n_r } else { n_c };
        for (r_idx, &(r, ty0, h)) in active_rows.iter().enumerate() {
            let py_idx = if xform.flip_y { n_r - 1 - r_idx } else { r_idx };
            let vis_h = th.min(end_y - r * th) as usize;
            for (c_idx, &(c, tx0, w)) in active_cols.iter().enumerate() {
                let px_idx = if xform.flip_x { n_c - 1 - c_idx } else { c_idx };
                let vis_w = tw.min(end_x - c * tw) as usize;
                let (dst_xb, dst_yb) = if xform.swap_xy {
                    (py_idx, px_idx)
                } else {
                    (px_idx, py_idx)
                };
                jobs.push(TileJob {
                    tile_id: tiles[r as usize * columns as usize + c as usize],
                    tx0,
                    ty0,
                    w,
                    h,
                    vis_w,
                    vis_h,
                    slot: dst_yb * n_xb + dst_xb,
                });
            }
        }
        let hevc_options = DecodeOptions::new().with_max_pixels(max_pixels);
        let total = jobs.len();
        let threads = options.threads().min(total);
        let tile_options = if threads > 1 {
            options.with_max_threads(1)
        } else {
            *options
        };
        let col_widths: Vec<usize> = if xform.swap_xy {
            if xform.flip_y {
                active_rows.iter().rev().map(|t| t.2).collect()
            } else {
                active_rows.iter().map(|t| t.2).collect()
            }
        } else if xform.flip_x {
            active_cols.iter().rev().map(|t| t.2).collect()
        } else {
            active_cols.iter().map(|t| t.2).collect()
        };
        let row_heights: Vec<usize> = if xform.swap_xy {
            if xform.flip_x {
                active_cols.iter().rev().map(|t| t.2).collect()
            } else {
                active_cols.iter().map(|t| t.2).collect()
            }
        } else if xform.flip_y {
            active_rows.iter().rev().map(|t| t.2).collect()
        } else {
            active_rows.iter().map(|t| t.2).collect()
        };
        let mut segments: Vec<Vec<&mut [S]>> = (0..jobs.len())
            .map(|slot| Vec::with_capacity(row_heights[slot / n_xb]))
            .collect();
        let mut canvas_rows = canvas.data.chunks_exact_mut(stride);
        for (dst_yb, &band_h) in row_heights.iter().enumerate() {
            let base_slot = dst_yb * n_xb;
            for _ in 0..band_h {
                let mut rest = canvas_rows
                    .next()
                    .expect("row heights sum to canvas height");
                for (dst_xb, &band_w) in col_widths.iter().enumerate() {
                    let (seg, tail) = rest.split_at_mut(band_w * 4);
                    rest = tail;
                    segments[base_slot + dst_xb].push(seg);
                }
            }
        }
        let segments: Vec<std::sync::Mutex<Vec<&mut [S]>>> =
            segments.into_iter().map(std::sync::Mutex::new).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let completed = std::sync::atomic::AtomicUsize::new(0);
        let error = std::sync::Mutex::new(None);
        let work = || {
            let mut ws = GridWorkspace::<S>::default();
            if let Some(c) = control {
                ws.decode.hevc.set_cancel(c.cancel_flag());
            }
            loop {
                if let Some(c) = control
                    && c.is_cancelled()
                {
                    error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert(Error::Cancelled);
                    next.store(total, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= total {
                    break;
                }
                let job = &jobs[i];
                let step = (|| -> Result<(), Error> {
                    if !plain {
                        let tile = decode_tile(job.tile_id, (job.vis_w, job.vis_h), &tile_options)?;
                        let stride = tile.width as usize * 4;
                        let rows = &tile.data[job.ty0 * stride..(job.ty0 + job.h) * stride];
                        let mut out = segments[job.slot].lock().unwrap_or_else(|e| e.into_inner());
                        copy_transformed(rows, stride, (job.tx0, job.w), &mut out, 0, xform);
                        return Ok(());
                    }
                    let mut rows = segments[job.slot].lock().unwrap_or_else(|e| e.into_inner());
                    let out = &mut rows[..];
                    let untouched = xform.is_identity()
                        && (job.tx0, job.ty0) == (0, 0)
                        && (job.w, job.h) == (job.vis_w, job.vis_h);
                    decode_plain_tile(
                        file,
                        job.tile_id,
                        tw,
                        th,
                        bit_depth,
                        S::depth,
                        colour,
                        hevc_options,
                        &mut ws.decode,
                        cache,
                        control,
                        false,
                        &mut |part| {
                            if untouched {
                                let first = part.rows.start;
                                let out = out.iter_mut().skip(first).map(|row| &mut **row);
                                let size = (job.w, job.h);
                                part.convert(out, first, size, &mut ws.color, alpha_plane);
                            } else {
                                convert_tile_transformed(
                                    part,
                                    (job.tx0, job.ty0),
                                    (job.w, job.h),
                                    (job.vis_w, job.vis_h),
                                    out,
                                    xform,
                                    &mut ws.color,
                                    &mut ws.tile_rgba,
                                    alpha_plane,
                                );
                            }
                        },
                    )?;
                    Ok(())
                })()
                .or_else(|e| accept_damage(e, &segments[job.slot]));
                match step {
                    Ok(()) => {
                        if let Some(c) = control {
                            let done =
                                completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                            c.report(done, total);
                        }
                    }
                    Err(e) => {
                        error
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(e);
                        next.store(total, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        };
        if threads <= 1 {
            work();
        } else {
            std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(work);
                }
            });
        }
        drop(segments);
        if let Some(e) = error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        damage.report(total)?;
        let mut grid_alpha = has_alpha.into_inner();
        if !grid_alpha && !plain && crop.is_some() {
            let mut seen = HashSet::new();
            grid_alpha = tiles.iter().any(|&t| {
                seen.insert(t)
                    && item_has_alpha_inner(file, t, depth + 1, control, Some(cache))
                        .unwrap_or(false)
            });
        }
        canvas.has_alpha = grid_alpha;
        return Ok((canvas, true));
    }

    if allow_large_grid_roi {
        check_size(output_width, output_height, max_pixels)?;
    }

    let mut canvas = Image::filled_samples(end_x, end_y, bit_depth, [S::default(); 4]);
    let (canvas_w, canvas_h) = (canvas.width, canvas.height);
    let stride = canvas_w as usize * 4;
    let total = tiles.len();
    let threads = options.threads().min(total);
    if threads <= 1 && plain && !control.is_some_and(DecodeControl::accepts_damaged_tiles) {
        let mut ws = GridWorkspace::<S>::default();
        if let Some(c) = control {
            ws.decode.hevc.set_cancel(c.cancel_flag());
        }
        let hevc_options = DecodeOptions::new().with_max_pixels(max_pixels);
        for (i, &tile_id) in tiles.iter().enumerate() {
            if let Some(c) = control {
                c.check()?;
            }
            let x0 =
                (u64::from(i as u32 % columns) * u64::from(tw)).min(u64::from(u32::MAX)) as u32;
            let y0 =
                (u64::from(i as u32 / columns) * u64::from(th)).min(u64::from(u32::MAX)) as u32;
            let (w, h) = (
                tw.min(canvas_w.saturating_sub(x0)) as usize,
                th.min(canvas_h.saturating_sub(y0)) as usize,
            );
            // Nothing shows of a tile outside the image.
            if w == 0 || h == 0 {
                if let Some(c) = control {
                    c.report(i + 1, total);
                }
                continue;
            }
            decode_plain_tile(
                file,
                tile_id,
                tw,
                th,
                bit_depth,
                S::depth,
                colour,
                hevc_options,
                &mut ws.decode,
                cache,
                control,
                false,
                &mut |part| {
                    let first = part.rows.start;
                    let out = canvas.data.chunks_exact_mut(stride);
                    let out = out.skip(y0 as usize + first);
                    let out = out.map(|row| &mut row[x0 as usize * 4..]);
                    part.convert(out, first, (w, h), &mut ws.color, alpha_plane);
                },
            )?;
            if let Some(c) = control {
                c.report(i + 1, total);
            }
        }
        return Ok((canvas, false));
    }

    let tile_stride = tw.min(canvas_w) as usize * 4;
    let tile_rows = (th as usize).min(canvas_h as usize);
    // Each tile gets its own row segments of the canvas, so tiles are written concurrently.
    let mut segments: Vec<Vec<&mut [S]>> = (0..tiles.len())
        .map(|_| Vec::with_capacity(tile_rows))
        .collect();
    for (y, row) in canvas.data.chunks_exact_mut(stride).enumerate() {
        let first = (y / th as usize).saturating_mul(columns as usize);
        // The canvas can be wider than its tiles: the rest stays empty.
        let row_segments = row.chunks_mut(tile_stride).take(columns as usize);
        for (column, segment) in row_segments.enumerate() {
            if let Some(rows) = segments.get_mut(first.saturating_add(column)) {
                rows.push(segment);
            }
        }
    }
    let segments: Vec<std::sync::Mutex<Vec<&mut [S]>>> =
        segments.into_iter().map(std::sync::Mutex::new).collect();
    let tile_options = if threads > 1 {
        options.with_max_threads(1)
    } else {
        *options
    };
    let place = |i: usize, ws: Option<&mut GridWorkspace<S>>| -> Result<(), Error> {
        let x0 = (u64::from(i as u32 % columns) * u64::from(tw)).min(u64::from(u32::MAX)) as u32;
        let y0 = (u64::from(i as u32 / columns) * u64::from(th)).min(u64::from(u32::MAX)) as u32;
        let (w, h) = (
            tw.min(canvas_w.saturating_sub(x0)) as usize,
            th.min(canvas_h.saturating_sub(y0)) as usize,
        );
        // Nothing shows of a tile outside the image.
        if w == 0 || h == 0 {
            return Ok(());
        }
        // Workers have a workspace when the tiles are plain.
        if let Some(ws) = ws {
            let hevc_options = DecodeOptions::new().with_max_pixels(max_pixels);
            let mut rows = segments[i].lock().unwrap_or_else(|e| e.into_inner());
            let out = &mut rows[..];
            decode_plain_tile(
                file,
                tiles[i],
                tw,
                th,
                bit_depth,
                S::depth,
                colour,
                hevc_options,
                &mut ws.decode,
                cache,
                control,
                false,
                &mut |part| {
                    let first = part.rows.start;
                    let out = out.iter_mut().skip(first).map(|row| &mut **row);
                    part.convert(out, first, (w, h), &mut ws.color, alpha_plane);
                },
            )?;
            drop(rows);
            return Ok(());
        }
        let tile = decode_tile(tiles[i], (w, h), &tile_options)?;
        let mut out = segments[i].lock().unwrap_or_else(|e| e.into_inner());
        // Copy rows (no blending): tiles are opaque unless they carry alpha.
        for (dst, src) in out
            .iter_mut()
            .zip(tile.data.chunks_exact(tile.width as usize * 4))
            .take(h)
        {
            dst[..w * 4].copy_from_slice(&src[..w * 4]);
        }
        Ok(())
    };
    let place = |i: usize, ws: Option<&mut GridWorkspace<S>>| {
        place(i, ws).or_else(|e| accept_damage(e, &segments[i]))
    };
    // Tiles are independent HEVC streams: decode them on several threads.
    if threads <= 1 {
        let mut ws = plain.then(|| {
            let mut ws = GridWorkspace::<S>::default();
            if let Some(c) = control {
                ws.decode.hevc.set_cancel(c.cancel_flag());
            }
            ws
        });
        for i in 0..total {
            if let Some(c) = control {
                c.check()?;
            }
            place(i, ws.as_mut())?;
            if let Some(c) = control {
                c.report(i + 1, total);
            }
        }
    } else {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let completed = std::sync::atomic::AtomicUsize::new(0);
        let error = std::sync::Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let mut ws = plain.then(|| {
                        let mut ws = GridWorkspace::<S>::default();
                        if let Some(c) = control {
                            ws.decode.hevc.set_cancel(c.cancel_flag());
                        }
                        ws
                    });
                    loop {
                        if let Some(c) = control
                            && c.is_cancelled()
                        {
                            error
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(Error::Cancelled);
                            next.store(total, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= total {
                            break;
                        }
                        match place(i, ws.as_mut()) {
                            Ok(()) => {
                                if let Some(c) = control {
                                    let done = completed
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                        + 1;
                                    c.report(done, total);
                                }
                            }
                            Err(e) => {
                                error
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get_or_insert(e);
                                next.store(total, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                });
            }
        });
        if let Some(e) = error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
    }
    drop(segments);
    damage.report(total)?;
    canvas.has_alpha = has_alpha.into_inner();
    Ok((canvas, false))
}

/// Whether `id` is a coded image without transformative properties or alpha plane, so that
/// its decoded picture can be used as is.
pub(crate) fn is_plain_coded_image(file: &HeifFile<'_>, id: ItemId) -> Result<bool, Error> {
    let kind = file.item(id)?.item_type.0;
    let supported = kind == *b"hvc1" || (cfg!(feature = "avif") && kind == *b"av01");
    if !supported
        || !file.referencing_items(id, b"auxl").is_empty()
        || !file.referenced_items(id, b"pred").is_empty()
    {
        return Ok(false);
    }
    Ok(!file.item_properties(id)?.any(|p| {
        matches!(
            p,
            Property::CleanAperture { .. } | Property::Rotation(_) | Property::Mirror(_)
        )
    }))
}

struct IovlHeader {
    width: u32,
    height: u32,
    fill: [u16; 4],
    offsets: Vec<(i64, i64)>,
}

fn parse_iovl_header(data: &[u8], input_count: usize) -> Result<IovlHeader, Error> {
    let mut r = data.iter().copied();
    let mut next = || r.next().ok_or(Error::Invalid("truncated iovl data"));
    if next()? != 0 {
        return Err(Error::Unsupported("iovl version".into()));
    }
    let large = next()? & 1 != 0;
    let mut u16v = || -> Result<u16, Error> { Ok(u16::from_be_bytes([next()?, next()?])) };
    let fill = [u16v()?, u16v()?, u16v()?, u16v()?];
    drop(u16v);
    let mut field = |signed: bool| -> Result<i64, Error> {
        Ok(if large {
            let v = [next()?, next()?, next()?, next()?];
            if signed {
                i64::from(i32::from_be_bytes(v))
            } else {
                i64::from(u32::from_be_bytes(v))
            }
        } else {
            let v = [next()?, next()?];
            if signed {
                i64::from(i16::from_be_bytes(v))
            } else {
                i64::from(u16::from_be_bytes(v))
            }
        })
    };
    let (width, height) = (field(false)? as u32, field(false)? as u32);
    let offsets = (0..input_count)
        .map(|_| Ok((field(true)?, field(true)?)))
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(IovlHeader {
        width,
        height,
        fill,
        offsets,
    })
}

fn decode_overlay<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    options: &Options,
    control: Option<&DecodeControl>,
    alpha_plane: bool,
    cache: &HevcConfigCache,
) -> Result<Image<S>, Error> {
    let data = file.item_data(id)?;
    let inputs = file.referenced_items(id, b"dimg");
    let header = parse_iovl_header(&data, inputs.len())?;
    let max_pixels = options.max_canvas_for::<S>();
    check_size(header.width, header.height, max_pixels)?;
    // 16-bit samples count double against the same allowance.
    let cost = derived_cost(
        file,
        id,
        depth,
        max_pixels,
        &HashMap::new(),
        &mut HashMap::new(),
        control,
        cache,
    )?;
    if cost.pixels.saturating_mul(size_of::<S>() as u64)
        > options
            .max_pixels_for::<u8>()
            .saturating_mul(DERIVED_PIXEL_MULTIPLIER)
    {
        return Err(Error::LimitExceeded("overlay needs too much memory"));
    }

    let within = InGrid {
        visible: None,
        colour: None,
        alpha: alpha_plane,
        hevc_cache: Some(cache),
    };
    // The depth of the deepest input, before any is decoded: they are held one at a time.
    let mut bit_depth = 0;
    let mut seen = HashSet::new();
    for &input in inputs {
        if seen.insert(input) {
            let info = item_core_info_inner(file, input, depth + 1, control, Some(cache))?;
            bit_depth = bit_depth.max(S::depth(info.2));
        }
    }
    let bit_depth = if bit_depth == 0 { 8 } else { bit_depth };
    // canvas_fill_value is given on 16 bits.
    let scale = |v: u16| ((u32::from(v) * ((1u32 << bit_depth) - 1) + 32767) / 65535) as u16;
    let mut canvas = Image::filled_samples(
        header.width,
        header.height,
        bit_depth,
        header.fill.map(|v| S::from_u16(scale(v))),
    );
    canvas.has_alpha = header.fill[3] != 65535;
    for (&input, (x, y)) in inputs.iter().zip(header.offsets) {
        let image = decode_item_in::<S>(file, input, depth + 1, options, control, within)?;
        canvas.draw(&image, x, y);
    }
    let opaque = canvas.max_value();
    canvas.has_alpha = canvas.data.chunks_exact(4).any(|p| p[3].to_u16() != opaque);
    Ok(canvas)
}

fn clap_rect(
    img_w: u32,
    img_h: u32,
    width: (u32, u32),
    height: (u32, u32),
    horiz: (i32, u32),
    vert: (i32, u32),
) -> Result<(u32, u32, u32, u32), Error> {
    if width.1 == 0 || height.1 == 0 || horiz.1 == 0 || vert.1 == 0 {
        return Err(Error::Invalid("clap with a zero denominator"));
    }
    let cw = f64::from(width.0) / f64::from(width.1);
    let ch = f64::from(height.0) / f64::from(height.1);
    let cx = f64::from(horiz.0) / f64::from(horiz.1) + (f64::from(img_w) - 1.0) / 2.0;
    let cy = f64::from(vert.0) / f64::from(vert.1) + (f64::from(img_h) - 1.0) / 2.0;
    let left_f = (cx - (cw - 1.0) / 2.0).round();
    let top_f = (cy - (ch - 1.0) / 2.0).round();
    let cw_r = cw.round();
    let ch_r = ch.round();
    if cw_r <= 0.0 || ch_r <= 0.0 || left_f + cw_r <= 0.0 || top_f + ch_r <= 0.0 {
        return Err(Error::Invalid("clean aperture leaves no pixels"));
    }
    let x = (left_f.max(0.0) as u32).min(img_w);
    let y = (top_f.max(0.0) as u32).min(img_h);
    let w = (cw_r as u32).min(img_w - x);
    let h = (ch_r as u32).min(img_h - y);
    if w == 0 || h == 0 {
        return Err(Error::Invalid("clean aperture leaves no pixels"));
    }
    Ok((x, y, w, h))
}

/// Right and bottom edges of the clean aperture that an item of `width`×`height` starts its
/// transforms with, or its size. Colours are converted up to there and no further: chroma must
/// not be interpolated with samples that the aperture leaves out. The left and top edges need no
/// such care, as chroma is interpolated from the samples at the left and above.
pub(crate) fn aperture_end(
    file: &HeifFile<'_>,
    id: ItemId,
    width: u32,
    height: u32,
) -> Result<(u32, u32), Error> {
    let first = file.item_properties(id)?.find(|p| {
        matches!(p, Property::CleanAperture { .. } | Property::Mirror(_))
            || matches!(p, Property::Rotation(q) if *q != 0)
    });
    if let Some(&Property::CleanAperture {
        width: w,
        height: h,
        horiz_offset,
        vert_offset,
    }) = first
    {
        let (x, y, w, h) = clap_rect(width, height, w, h, horiz_offset, vert_offset)?;
        return Ok((x + w, y + h));
    }
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found by review: 17 columns of 2^28 × 1 tiles overflowed the u32 tile position
    /// (`c * tw`) on the transformed grid path, then panicked in `split_at_mut`.
    #[test]
    fn grid_tile_positions_beyond_u32_are_rejected() {
        use heifer_isobmff::boxes::HevcConfig;
        use heifer_isobmff::writer::{HeifWriter, ImageSpec};
        let config = HevcConfig::new(1, 90, 1, 8, Vec::new());
        let mut writer = HeifWriter::new();
        let tile = writer.add_image(&ImageSpec::new(1 << 28, 1, config, &[]));
        let grid = writer.add_grid(1, 17, 100, 1, &[tile; 17], None, None);
        writer.set_primary(grid);
        let data = writer.finish();
        let file = HeifFile::parse(&data).unwrap();
        let xform = GridTransform {
            flip_x: true,
            ..GridTransform::default()
        };
        let cache = HevcConfigCache::new(&file);
        let result = decode_grid_controlled::<u16>(
            &file,
            grid,
            0,
            &Options::default(),
            None,
            xform,
            None,
            false,
            None,
            false,
            &cache,
        );
        assert!(matches!(result, Err(Error::Invalid(_))));
    }

    /// `Options::max_pixels` can allow more than the default limit, so the headers must be readable.
    #[test]
    fn info_of_images_beyond_the_default_limit() {
        use heifer_isobmff::boxes::HevcConfig;
        use heifer_isobmff::writer::{HeifWriter, ImageSpec};
        let mut writer = HeifWriter::new();
        let tiles = [0; 3].map(|_| {
            let config = HevcConfig::new(1, 90, 1, 8, Vec::new());
            writer.add_image(&ImageSpec::new(16384, 16384, config, &[]))
        });
        let grid = writer.add_grid(1, 3, 3 * 16384, 16384, &tiles, None, None);
        writer.set_primary(grid);
        let data = writer.finish();
        let info = read_info(&data).unwrap();
        assert_eq!((info.width, info.height), (3 * 16384, 16384));
        assert!(matches!(
            decode_rgba8(&data, &Options::default()),
            Err(Error::LimitExceeded(_))
        ));
    }

    #[cfg(feature = "heic")]
    #[test]
    fn hevc_config_cache_is_zero_for_unshared_configs_and_caps_stored_sets() {
        use heifer_isobmff::boxes::HevcConfig;
        use heifer_isobmff::writer::{HeifWriter, ImageSpec};

        // 200 distinct unshared `hvcC` boxes (> MAX_CACHED_HVCC_SETS): cache allocates 0 slots.
        let mut writer = HeifWriter::new();
        let mut first = None;
        for i in 0..200u16 {
            let mut config = HevcConfig::new(1, 90, 1, 8, vec![vec![0x40, 0x01, i as u8]]);
            config.level_idc = (i % 250) as u8;
            let id = writer.add_image(&ImageSpec::new(16, 16, config, &[]));
            first.get_or_insert(id);
        }
        writer.set_primary(first.unwrap());
        let data = writer.finish();
        let file = HeifFile::parse(&data).unwrap();
        let cache = HevcConfigCache::new(&file);
        assert_eq!(cache.slots.len(), 0);
        let meta_cache = HevcConfigCache::new_meta_only(&file);
        assert_eq!(meta_cache.slots.len(), 0);
    }

    /// Reported by Lockbook: hundreds of transforms each copied the image.
    #[test]
    fn folded_transforms_match_one_after_the_other() {
        let base = Image::<u8>::new(
            61,
            47,
            8,
            false,
            (0..61 * 47u32)
                .flat_map(|i| [i as u8, (i >> 8) as u8, 40, 255])
                .collect(),
        );
        let mut seed = 1u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % n
        };
        for _ in 0..500 {
            let (mut image, mut properties) = (base.clone(), Vec::new());
            for _ in 0..random(9) {
                match random(4) {
                    0 => {
                        let q = random(4) as u8;
                        properties.push(Property::Rotation(q));
                        image = image.rotate_ccw(q);
                    }
                    1 | 2 => {
                        let top_bottom = random(2) == 0;
                        properties.push(Property::Mirror(top_bottom));
                        image = image.mirror(top_bottom);
                    }
                    _ => {
                        // Off centre, and past the edges at times.
                        let width = (image.width.saturating_sub(random(9)).max(1), 1);
                        let height = (image.height.saturating_sub(random(9)).max(1), 1);
                        let horiz_offset = (random(9) as i32 - 4, 2);
                        let vert_offset = (random(9) as i32 - 4, 2);
                        properties.push(Property::CleanAperture {
                            width,
                            height,
                            horiz_offset,
                            vert_offset,
                        });
                        let (w, h) = (image.width, image.height);
                        let kept = clap_rect(w, h, width, height, horiz_offset, vert_offset);
                        let (x, y, w, h) = kept.unwrap();
                        image = image.crop(x, y, w, h);
                    }
                }
            }
            let (crop, xform) = fold_transforms((61, 47), properties.iter()).unwrap();
            let (x, y, w, h) = crop.unwrap_or((0, 0, 61, 47));
            assert_eq!(xform.apply(base.crop(x, y, w, h)), image, "{properties:?}");
        }
    }

    #[test]
    fn grid_transform_matches_image_ops_over_d4() {
        let base = Image::<u8>::new(
            21,
            19,
            8,
            false,
            (0..21 * 19u32)
                .flat_map(|i| [i as u8, (i >> 8) as u8, 40, 255])
                .collect(),
        );
        // In two bands, as tiles are.
        let apply = |xform: GridTransform, out: &mut Image<u8>| {
            let stride = out.width as usize * 4;
            let mut rows: Vec<&mut [u8]> = out.data.chunks_exact_mut(stride).collect();
            let (first, second) = base.data.split_at(17 * 21 * 4);
            let (y0, y1) = if xform.flip_y { (2, 0) } else { (0, 17) };
            copy_transformed(first, 21 * 4, (0, 21), &mut rows, y0, xform);
            copy_transformed(second, 21 * 4, (0, 21), &mut rows, y1, xform);
        };
        let all_d4 = [false, true].into_iter().flat_map(|swap_xy| {
            [false, true].into_iter().flat_map(move |flip_x| {
                [false, true].into_iter().map(move |flip_y| GridTransform {
                    swap_xy,
                    flip_x,
                    flip_y,
                })
            })
        });
        for start in all_d4 {
            let mut img = Image::filled_samples(
                start.output_size(base.width, base.height).0,
                start.output_size(base.width, base.height).1,
                8,
                [0u8; 4],
            );
            apply(start, &mut img);
            for op in 0..5 {
                let mut xf = start;
                let expected = match op {
                    0 => {
                        xf.then_rotate_ccw(1);
                        img.rotate_ccw(1)
                    }
                    1 => {
                        xf.then_rotate_ccw(2);
                        img.rotate_ccw(2)
                    }
                    2 => {
                        xf.then_rotate_ccw(3);
                        img.rotate_ccw(3)
                    }
                    3 => {
                        xf.then_mirror(true);
                        img.mirror(true)
                    }
                    _ => {
                        xf.then_mirror(false);
                        img.mirror(false)
                    }
                };
                let (ow, oh) = xf.output_size(base.width, base.height);
                let mut got = Image::filled_samples(ow, oh, 8, [0u8; 4]);
                apply(xf, &mut got);
                assert_eq!(got, expected, "start={start:?}, op={op}");
            }
        }
    }
}
