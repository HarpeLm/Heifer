//! Image metadata: EXIF, XMP, IPTC and ICC profile, plus a minimal EXIF (TIFF) reader for the
//! most common fields.

pub(crate) mod iptc;

#[cfg(all(feature = "_heif", feature = "metadata"))]
use std::io::SeekFrom;
#[cfg(feature = "_heif")]
use std::io::{Read, Seek, Write};

#[cfg(all(feature = "_heif", feature = "metadata"))]
use heifer_isobmff::MetadataUpdate;
#[cfg(feature = "_heif")]
use heifer_isobmff::{
    CleanAperture, HeifFile, ItemId, MetadataAction, RemuxError, TransformAction,
};

use crate::Error;
use crate::format::{self, ContentLightLevel, MasteringDisplayColourVolume};
#[cfg(all(feature = "metadata", feature = "png"))]
use crate::png;
#[cfg(all(feature = "metadata", feature = "tiff"))]
use crate::tiff;
#[cfg(all(feature = "metadata", feature = "webp"))]
use crate::webp;

/// Metadata attached to an image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metadata {
    /// Raw EXIF data (TIFF structure, starting with `II*\0` or `MM\0*`).
    pub exif: Option<Vec<u8>>,
    /// XMP packet (XML).
    pub xmp: Option<Vec<u8>>,
    /// IPTC-IIM block, from an `iptc` item. IPTC stored inside the EXIF data stays there; use
    /// [`read_iptc`] to find either.
    pub iptc: Option<Vec<u8>>,
    /// Embedded ICC colour profile.
    pub icc_profile: Option<Vec<u8>>,
    /// Content light level information (`clli`), if present.
    pub content_light_level: Option<ContentLightLevel>,
    /// Mastering display colour volume (`mdcv`), if present.
    pub mastering_display_colour_volume: Option<MasteringDisplayColourVolume>,
}

impl Metadata {
    /// Empty metadata (no EXIF, XMP, IPTC, ICC profile or HDR light-level boxes).
    pub const fn new() -> Self {
        Self {
            exif: None,
            xmp: None,
            iptc: None,
            icc_profile: None,
            content_light_level: None,
            mastering_display_colour_volume: None,
        }
    }

    /// Sets the raw EXIF data (TIFF structure, starting with `II*\0` or `MM\0*`).
    #[must_use]
    pub fn with_exif(mut self, exif: Vec<u8>) -> Self {
        self.exif = Some(exif);
        self
    }

    /// Sets the XMP metadata packet.
    #[must_use]
    pub fn with_xmp(mut self, xmp: Vec<u8>) -> Self {
        self.xmp = Some(xmp);
        self
    }

    /// Sets the IPTC-IIM block, e.g. one read by [`read_iptc`].
    #[must_use]
    pub fn with_iptc(mut self, iptc: Vec<u8>) -> Self {
        self.iptc = Some(iptc);
        self
    }

    /// Sets the embedded ICC colour profile.
    #[must_use]
    pub fn with_icc_profile(mut self, icc_profile: Vec<u8>) -> Self {
        self.icc_profile = Some(icc_profile);
        self
    }

    /// Sets the content light level information (`clli`).
    #[must_use]
    pub const fn with_content_light_level(mut self, clli: ContentLightLevel) -> Self {
        self.content_light_level = Some(clli);
        self
    }

    /// Sets the mastering display colour volume (`mdcv`).
    #[must_use]
    pub const fn with_mastering_display_colour_volume(
        mut self,
        mdcv: MasteringDisplayColourVolume,
    ) -> Self {
        self.mastering_display_colour_volume = Some(mdcv);
        self
    }

    /// Parsed view of the EXIF data, if any.
    pub fn exif_fields(&self) -> Option<Exif<'_>> {
        self.exif.as_deref().and_then(Exif::parse)
    }
}

/// Reads the metadata of the primary image of a HEIF file, without decoding pixels.
pub fn read_metadata(bytes: &[u8]) -> Result<Metadata, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = bytes;
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        #[cfg(feature = "webp")]
        if format::is_webp(bytes) {
            return webp::read_metadata(bytes);
        }
        #[cfg(feature = "tiff")]
        if format::is_tiff(bytes) {
            return tiff::read_metadata(bytes);
        }
        #[cfg(feature = "png")]
        if format::is_png(bytes) {
            return png::read_metadata(bytes);
        }
        #[cfg(feature = "_heif")]
        {
            let file = format::heif(bytes)?;
            item_metadata(&file, file.primary_id)
        }
        #[cfg(not(feature = "_heif"))]
        Err(format::no_heif(bytes))
    }
}

/// Reads the metadata of one image item.
#[cfg(feature = "_heif")]
pub fn item_metadata(file: &HeifFile<'_>, id: ItemId) -> Result<Metadata, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (file, id);
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    Ok(Metadata {
        exif: file.exif(id)?,
        xmp: file.xmp(id)?,
        iptc: file.iptc(id)?,
        icc_profile: file.icc_profile(id)?.map(<[u8]>::to_vec),
        content_light_level: file.content_light_level(id)?.map(Into::into),
        mastering_display_colour_volume: file.mastering_display_colour_volume(id)?.map(Into::into),
    })
}

/// One region item of an image: its regions (faces, objects, ...) and their descriptions.
#[cfg(feature = "_heif")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Regions {
    /// ID of the region item.
    pub item: ItemId,
    /// Reference size and geometries; scale them from the reference size to the image size.
    pub regions: heifer_isobmff::region::RegionItem,
    /// Names, descriptions and tags (`udes`) attached to the region item.
    pub descriptions: Vec<heifer_isobmff::region::UserDescription>,
}

/// Reads the region annotations (`rgan` items) of the primary image, without decoding pixels.
#[cfg(feature = "_heif")]
pub fn read_regions(bytes: &[u8]) -> Result<Vec<Regions>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = bytes;
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        let file = format::heif(bytes)?;
        item_regions(&file, file.primary_id)
    }
}

/// Like [`read_regions`], for one image item.
#[cfg(feature = "_heif")]
pub fn item_regions(file: &HeifFile<'_>, id: ItemId) -> Result<Vec<Regions>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (file, id);
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    file.region_items(id)
        .into_iter()
        .map(|item| {
            Ok(Regions {
                item,
                regions: file.region_item(item)?,
                descriptions: file.user_descriptions(item)?,
            })
        })
        .collect()
}

/// Reads the IPTC-IIM block of the primary image, unparsed: from its `iptc` item or, failing
/// that, from its EXIF data. Parse it with [`Iptc::parse`](crate::Iptc::parse).
pub fn read_iptc(bytes: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = bytes;
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        #[cfg(feature = "webp")]
        if format::is_webp(bytes) {
            return Ok(exif_iptc(webp::read_metadata(bytes)?.exif));
        }
        #[cfg(feature = "tiff")]
        if format::is_tiff(bytes) {
            return Ok(exif_iptc(tiff::read_metadata(bytes)?.exif));
        }
        #[cfg(feature = "png")]
        if format::is_png(bytes) {
            return Ok(exif_iptc(png::read_metadata(bytes)?.exif));
        }
        #[cfg(feature = "_heif")]
        {
            let file = format::heif(bytes)?;
            item_iptc(&file, file.primary_id)
        }
        #[cfg(not(feature = "_heif"))]
        Err(format::no_heif(bytes))
    }
}

/// Like [`read_iptc`], for one image item.
#[cfg(feature = "_heif")]
pub fn item_iptc(file: &HeifFile<'_>, id: ItemId) -> Result<Option<Vec<u8>>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (file, id);
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        if let Some(iptc) = file.iptc(id)? {
            return Ok(Some(iptc));
        }
        Ok(exif_iptc(file.exif(id)?))
    }
}

#[cfg(all(
    feature = "metadata",
    any(feature = "_heif", feature = "webp", feature = "tiff", feature = "png")
))]
fn exif_iptc(exif: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let exif = exif.as_deref().and_then(Exif::parse)?;
    exif.iptc().map(<[u8]>::to_vec)
}

#[cfg(any(
    all(feature = "metadata", feature = "image"),
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder",
    feature = "tiff-encoder",
    feature = "png-encoder",
))]
/// A copy of EXIF data whose orientation tag, if any, says "upright" (1): for images whose
/// pixels are already upright, so that no viewer rotates them again.
pub(crate) fn exif_upright(exif: &[u8]) -> Vec<u8> {
    let mut out = exif.to_vec();
    if let Some(e) = Exif::parse_internal(exif)
        && let Some(at) = e.orientation_position()
    {
        let one = if e.big_endian { [0, 1] } else { [1, 0] };
        out[at..at + 2].copy_from_slice(&one);
    }
    out
}

/// Reads EXIF orientation for encoder paths even when the `metadata` feature is disabled.
#[cfg(all(
    feature = "image",
    any(
        feature = "heic-encoder",
        feature = "avif-encoder",
        feature = "webp-encoder",
        feature = "tiff-encoder",
        feature = "png-encoder",
    )
))]
pub(crate) fn exif_orientation_if_writable(exif: &[u8]) -> Option<u16> {
    let parsed = Exif::parse_internal(exif)?;
    parsed.orientation_position()?;
    parsed.orientation()
}

/// A minimal, bounds-checked reader for EXIF (TIFF) data.
#[derive(Debug, Clone, Copy)]
pub struct Exif<'a> {
    data: &'a [u8],
    big_endian: bool,
    ifd0: usize,
}

/// EXIF tag numbers used by [`Exif`].
mod tag {
    pub const MAKE: u16 = 0x010F;
    pub const MODEL: u16 = 0x0110;
    pub const ORIENTATION: u16 = 0x0112;
    pub const SOFTWARE: u16 = 0x0131;
    pub const DATE_TIME: u16 = 0x0132;
    pub const EXIF_IFD: u16 = 0x8769;
    pub const GPS_IFD: u16 = 0x8825;
    pub const DATE_TIME_ORIGINAL: u16 = 0x9003;
    pub const MAKER_NOTE: u16 = 0x927C;
    pub const INTEROP_IFD: u16 = 0xA005;
    pub const SUB_IFDS: u16 = 0x014A;
    pub const STRIP_OFFSETS: u16 = 0x0111;
    pub const TILE_OFFSETS: u16 = 0x0144;
    /// Position and length of the JPEG thumbnail.
    pub const THUMBNAIL: u16 = 0x0201;
    pub const THUMBNAIL_LEN: u16 = 0x0202;
    /// XMP packet, written into IFD0 by some tools (`0x02BC`).
    #[cfg(all(feature = "metadata", feature = "_heif"))]
    pub const XMP: u16 = 0x02BC;
    /// IPTC-NAA block, written into IFD0 by some tools.
    pub const IPTC_NAA: u16 = 0x83BB;
    /// Apple MakerNote tags used to compute the HDR headroom.
    pub const APPLE_HDR_33: u16 = 33;
    pub const APPLE_HDR_48: u16 = 48;
}

impl<'a> Exif<'a> {
    /// Parses the TIFF header. Returns `None` if the data is not valid TIFF.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        #[cfg(feature = "metadata")]
        {
            Self::parse_internal(data)
        }
        #[cfg(not(feature = "metadata"))]
        {
            let _ = data;
            None
        }
    }

    #[cfg(any(
        feature = "metadata",
        all(feature = "hdr", feature = "_heif"),
        feature = "heic-encoder",
        feature = "avif-encoder",
        feature = "webp-encoder",
        feature = "tiff-encoder",
        feature = "png-encoder"
    ))]
    pub(crate) fn parse_internal(data: &'a [u8]) -> Option<Self> {
        let big_endian = match data.get(..4)? {
            b"II*\0" => false,
            b"MM\0*" => true,
            _ => return None,
        };
        let mut e = Self {
            data,
            big_endian,
            ifd0: 0,
        };
        e.ifd0 = e.u32(4)? as usize;
        Some(e)
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let b: [u8; 2] = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.big_endian {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let b: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    }

    /// Finds a tag in the IFD at `ifd`: returns (type, count, value offset field position).
    fn find(&self, ifd: usize, wanted: u16) -> Option<(u16, u32, usize)> {
        let n = self.u16(ifd)? as usize;
        (0..n.min(1024)).find_map(|i| {
            let entry = ifd.checked_add(2 + 12 * i)?;
            (self.u16(entry)? == wanted)
                .then(|| Some((self.u16(entry + 2)?, self.u32(entry + 4)?, entry + 8)))?
        })
    }

    #[cfg(any(
        feature = "heic-encoder",
        feature = "avif-encoder",
        feature = "webp-encoder",
        feature = "tiff-encoder",
        feature = "png-encoder",
    ))]
    /// Position of the orientation tag's value in IFD0, if it is a single SHORT.
    pub(crate) fn orientation_position(&self) -> Option<usize> {
        match self.find(self.ifd0, tag::ORIENTATION)? {
            (3, 1, at) => self.u16(at).map(|_| at),
            _ => None,
        }
    }

    fn short(&self, ifd: usize, wanted: u16) -> Option<u16> {
        let (kind, _, at) = self.find(ifd, wanted)?;
        match kind {
            3 => self.u16(at),
            4 => self.u32(at).and_then(|v| u16::try_from(v).ok()),
            _ => None,
        }
    }

    fn long(&self, ifd: usize, wanted: u16) -> Option<u32> {
        let (kind, _, at) = self.find(ifd, wanted)?;
        match kind {
            4 | 13 => self.u32(at),
            3 => self.u16(at).map(u32::from),
            _ => None,
        }
    }

    fn ascii(&self, ifd: usize, wanted: u16) -> Option<&'a str> {
        let (kind, count, at) = self.find(ifd, wanted)?;
        if kind != 2 {
            return None;
        }
        let count = count as usize;
        let start = if count <= 4 {
            at
        } else {
            self.u32(at)? as usize
        };
        let bytes = self.data.get(start..start.checked_add(count)?)?;
        let bytes = bytes.split(|&b| b == 0).next()?;
        std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Raw bytes of a `BYTE`, `UNDEFINED` or `LONG` tag.
    fn bytes(&self, ifd: usize, wanted: u16) -> Option<&'a [u8]> {
        let (kind, count, at) = self.find(ifd, wanted)?;
        let unit = match kind {
            1 | 7 => 1,
            4 => 4,
            _ => return None,
        };
        let len = (count as usize).checked_mul(unit)?;
        let start = if len <= 4 { at } else { self.u32(at)? as usize };
        self.data.get(start..start.checked_add(len)?)
    }

    /// Value of a rational (`RATIONAL`, `SRATIONAL`) or `FLOAT` tag.
    fn real(&self, ifd: usize, wanted: u16) -> Option<f64> {
        let (kind, _, at) = self.find(ifd, wanted)?;
        match kind {
            11 => self.u32(at).map(|b| f64::from(f32::from_bits(b))),
            5 | 10 => {
                let off = self.u32(at)? as usize;
                let (n, d) = (self.u32(off)?, self.u32(off.checked_add(4)?)?);
                let (n, d) = if kind == 10 {
                    (f64::from(n as i32), f64::from(d as i32))
                } else {
                    (f64::from(n), f64::from(d))
                };
                (d != 0.0).then_some(n / d)
            }
            _ => None,
        }
    }

    /// The Apple MakerNote (`Apple iOS` signature), as a reader of its own IFD. Its offsets
    /// are relative to the start of the MakerNote.
    fn apple_maker_note(&self) -> Option<Exif<'a>> {
        let (kind, count, at) = self.find(self.exif_ifd()?, tag::MAKER_NOTE)?;
        if kind != 7 || count <= 4 {
            return None;
        }
        let start = self.u32(at)? as usize;
        let data = self.data.get(start..start.checked_add(count as usize)?)?;
        if !data.starts_with(b"Apple iOS\0") {
            return None;
        }
        let big_endian = match data.get(12..14)? {
            b"MM" => true,
            b"II" => false,
            _ => return None,
        };
        Some(Exif {
            data,
            big_endian,
            ifd0: 14,
        })
    }

    /// HDR headroom of an Apple photo: the ratio of its brightest white to SDR white, computed
    /// from MakerNote tags 33 and 48 with Apple's published formula ("Applying Apple HDR effect
    /// to your photos"). `None` if the photo does not carry both tags.
    pub fn apple_hdr_headroom(&self) -> Option<f32> {
        let (m33, m48) = self.apple_hdr_tags()?;
        Some(apple_headroom(m33, m48))
    }

    /// MakerNote tags 33 and 48 of an Apple photo.
    pub(crate) fn apple_hdr_tags(&self) -> Option<(f32, f32)> {
        let note = self.apple_maker_note()?;
        let real = |tag| note.real(note.ifd0, tag).map(|v| v as f32);
        Some((real(tag::APPLE_HDR_33)?, real(tag::APPLE_HDR_48)?))
    }

    fn exif_ifd(&self) -> Option<usize> {
        self.long(self.ifd0, tag::EXIF_IFD).map(|v| v as usize)
    }

    /// EXIF orientation (1 to 8). Informative only in HEIF: heifer already applies the
    /// `irot`/`imir` transforms, so do not rotate the decoded image again. WebP has no such
    /// transforms: heifer returns its pixels as stored, for the caller to rotate.
    pub fn orientation(&self) -> Option<u16> {
        self.short(self.ifd0, tag::ORIENTATION)
            .filter(|v| (1..=8).contains(v))
    }

    /// Camera manufacturer.
    pub fn make(&self) -> Option<&'a str> {
        self.ascii(self.ifd0, tag::MAKE)
    }

    /// Camera model.
    pub fn model(&self) -> Option<&'a str> {
        self.ascii(self.ifd0, tag::MODEL)
    }

    /// Software that produced the file.
    pub fn software(&self) -> Option<&'a str> {
        self.ascii(self.ifd0, tag::SOFTWARE)
    }

    /// Capture date and time (`DateTimeOriginal`, else `DateTime`), as `YYYY:MM:DD HH:MM:SS`.
    pub fn date_time(&self) -> Option<&'a str> {
        self.exif_ifd()
            .and_then(|ifd| self.ascii(ifd, tag::DATE_TIME_ORIGINAL))
            .or_else(|| self.ascii(self.ifd0, tag::DATE_TIME))
    }

    /// The IPTC-IIM block stored in IFD0 (tag `0x83BB`), as some tools write it.
    pub fn iptc(&self) -> Option<&'a [u8]> {
        self.bytes(self.ifd0, tag::IPTC_NAA)
    }

    /// Whether the image has GPS information.
    pub fn has_gps(&self) -> bool {
        self.long(self.ifd0, tag::GPS_IFD).is_some()
    }

    /// Length of the data up to the last byte that its tags refer to. What comes after it can be
    /// cut, to fit in a JPEG file for example: some cameras leave tens of kilobytes there.
    ///
    /// `None` if a tag refers to missing data, or to data that this method does not follow.
    pub fn referenced_len(&self) -> Option<usize> {
        let mut ifds = vec![self.ifd0];
        let (mut end, mut at) = (0, 0);
        while let Some(&ifd) = ifds.get(at) {
            let entries = usize::from(self.u16(ifd)?);
            let entries_end = ifd.checked_add(2 + 12 * entries)?;
            end = end.max(entries_end + 4);
            // The one after the main image is for the thumbnail.
            if at == 0 {
                ifds.extend(Some(self.u32(entries_end)? as usize).filter(|&next| next != 0));
            }
            let (mut thumbnail, mut thumbnail_len) = (0, 0);
            for entry in (ifd + 2..entries_end).step_by(12) {
                let kind = self.u16(entry + 2)?;
                let len = (self.u32(entry + 4)? as usize).checked_mul(tiff_type_size(kind))?;
                let value = self.u32(entry + 8)? as usize;
                if len > 4 {
                    end = end.max(value.checked_add(len)?);
                }
                match self.u16(entry)? {
                    tag::EXIF_IFD | tag::GPS_IFD | tag::INTEROP_IFD => ifds.push(value),
                    tag::THUMBNAIL => thumbnail = value,
                    tag::THUMBNAIL_LEN => thumbnail_len = value,
                    tag::STRIP_OFFSETS | tag::TILE_OFFSETS | tag::SUB_IFDS => return None,
                    _ if tiff_type_size(kind) == 0 => return None,
                    _ => {}
                }
            }
            end = end.max(thumbnail.checked_add(thumbnail_len)?);
            at += 1;
            // A file has five at most: malformed data could refer to them without end.
            if ifds.len() > 8 {
                return None;
            }
        }
        (end <= self.data.len()).then_some(end)
    }
}

/// Apple's headroom formula from MakerNote tags 33 and 48.
pub(crate) fn apple_headroom(m33: f32, m48: f32) -> f32 {
    let stops = match (m33 < 1.0, m48 <= 0.01) {
        (true, true) => -20.0 * m48 + 1.8,
        (true, false) => -0.101 * m48 + 1.601,
        (false, true) => -70.0 * m48 + 3.0,
        (false, false) => -0.303 * m48 + 2.303,
    };
    2f32.powf(stops.max(0.0))
}

/// Edits to apply losslessly to an image's metadata via [`remux_metadata`] without re-encoding
/// any pixel bitstream.
#[cfg(feature = "_heif")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetadataPatch<'a> {
    /// How to update EXIF (`Exif` items). Provide raw TIFF data (`II*\0...` or `MM\0*...`), or
    /// optionally with a JPEG `Exif\0\0` prefix; the 4-byte HEIF offset prefix is added
    /// automatically.
    pub exif: MetadataAction<'a>,
    /// How to update XMP (`mime` items with `application/rdf+xml`).
    pub xmp: MetadataAction<'a>,
    /// How to update IPTC (`iptc` or `application/x-iptc` items).
    pub iptc: MetadataAction<'a>,
    /// When `true` and [`exif`](Self::exif) is [`MetadataAction::Keep`], strips the `GPSInfo` IFD
    /// (`0x8825`) and scrubs its bytes from the existing EXIF while preserving camera tags and
    /// MakerNotes.
    pub strip_gps: bool,
    /// Lossless rotation (`irot`) update: `0` (0°), `1` (90° CCW), `2` (180°), `3` (270° CCW).
    pub rotation: TransformAction<u8>,
    /// Lossless mirror (`imir`) update: `true` exchanges top and bottom, `false` left and
    /// right.
    pub mirror: TransformAction<bool>,
    /// Lossless clean aperture (`clap`) crop update.
    pub clean_aperture: TransformAction<CleanAperture>,
}

#[cfg(feature = "_heif")]
impl<'a> MetadataPatch<'a> {
    /// A patch that leaves all metadata untouched.
    pub const fn new() -> Self {
        Self {
            exif: MetadataAction::Keep,
            xmp: MetadataAction::Keep,
            iptc: MetadataAction::Keep,
            strip_gps: false,
            rotation: TransformAction::Keep,
            mirror: TransformAction::Keep,
            clean_aperture: TransformAction::Keep,
        }
    }

    /// Sets the EXIF update action.
    #[must_use]
    pub const fn with_exif(mut self, exif: MetadataAction<'a>) -> Self {
        self.exif = exif;
        self
    }

    /// Sets the XMP update action.
    #[must_use]
    pub const fn with_xmp(mut self, xmp: MetadataAction<'a>) -> Self {
        self.xmp = xmp;
        self
    }

    /// Sets the IPTC update action.
    #[must_use]
    pub const fn with_iptc(mut self, iptc: MetadataAction<'a>) -> Self {
        self.iptc = iptc;
        self
    }

    /// Enables or disables stripping GPS tags from existing EXIF metadata when
    /// [`exif`](Self::exif) is [`MetadataAction::Keep`].
    #[must_use]
    pub const fn with_strip_gps(mut self, strip_gps: bool) -> Self {
        self.strip_gps = strip_gps;
        self
    }

    /// Sets the lossless rotation (`irot`) action.
    #[must_use]
    pub const fn with_rotation(mut self, rotation: TransformAction<u8>) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets the lossless mirror (`imir`) action.
    #[must_use]
    pub const fn with_mirror(mut self, mirror: TransformAction<bool>) -> Self {
        self.mirror = mirror;
        self
    }

    /// Sets the lossless clean aperture (`clap`) action.
    #[must_use]
    pub const fn with_clean_aperture(
        mut self,
        clean_aperture: TransformAction<CleanAperture>,
    ) -> Self {
        self.clean_aperture = clean_aperture;
        self
    }
}

fn tiff_type_size(kind: u16) -> usize {
    match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

/// Removes the specified IFD0 tags (for example `0x8825` GPSInfo, `0x02BC` XMP, `0x83BB` IPTC)
/// and zeroes their out-of-line payload bytes in a raw TIFF/EXIF buffer while leaving all other
/// IFD0 entries, `ExifIFD`, MakerNotes, and offsets intact.
pub fn strip_exif_tags(tiff: &[u8], tags_to_strip: &[u16]) -> Result<Vec<u8>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (tiff, tags_to_strip);
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        let raw = tiff.strip_prefix(b"Exif\0\0").unwrap_or(tiff);
        let e = Exif::parse(raw).ok_or(Error::Invalid("invalid EXIF TIFF header"))?;
        let count = e.u16(e.ifd0).ok_or(Error::Invalid("truncated EXIF IFD0"))? as usize;
        let ifd0_len = 2 + count * 12 + 4;
        if e.ifd0 + ifd0_len > raw.len() {
            return Err(Error::Invalid("truncated EXIF IFD0 table"));
        }
        if tags_to_strip.is_empty() {
            return Ok(raw.to_vec());
        }

        let mut indices: Vec<usize> = (0..count.min(1024))
            .filter(|&i| {
                e.u16(e.ifd0 + 2 + 12 * i)
                    .is_some_and(|t| tags_to_strip.contains(&t))
            })
            .collect();
        if indices.is_empty() {
            return Ok(raw.to_vec());
        }

        let mut out = raw.to_vec();
        let ifd0_range = e.ifd0..e.ifd0 + ifd0_len;
        for &idx in &indices {
            let entry = e.ifd0 + 2 + idx * 12;
            let tag_id = e.u16(entry).unwrap_or(0);
            if tag_id == tag::GPS_IFD
                && let Some(gps_ifd) = e.long(e.ifd0, tag::GPS_IFD).map(|v| v as usize)
                && gps_ifd >= 8
                && gps_ifd + 2 <= out.len()
                && let Some(gps_n) = e.u16(gps_ifd).map(usize::from)
            {
                let gps_table_end = (gps_ifd + 2 + gps_n.min(256) * 12 + 4).min(out.len());
                let overlaps_ifd0 = gps_ifd < ifd0_range.end && gps_table_end > ifd0_range.start;
                if !overlaps_ifd0 {
                    for i in 0..gps_n.min(256) {
                        let Some(ge) = gps_ifd.checked_add(2 + i * 12) else {
                            break;
                        };
                        if ge + 12 > out.len() {
                            break;
                        }
                        let unit = tiff_type_size(e.u16(ge + 2).unwrap_or(0));
                        let val_count = e.u32(ge + 4).unwrap_or(0) as usize;
                        let byte_len = val_count.saturating_mul(unit);
                        if byte_len > 4
                            && let Some(off) = e.u32(ge + 8).map(|v| v as usize)
                            && off >= 8
                            && off + byte_len <= out.len()
                            && (off >= ifd0_range.end || off + byte_len <= ifd0_range.start)
                        {
                            out[off..off + byte_len].fill(0);
                        }
                    }
                    out[gps_ifd..gps_table_end].fill(0);
                }
            } else {
                let unit = tiff_type_size(e.u16(entry + 2).unwrap_or(0));
                let val_count = e.u32(entry + 4).unwrap_or(0) as usize;
                let byte_len = val_count.saturating_mul(unit);
                if byte_len > 4
                    && let Some(off) = e.u32(entry + 8).map(|v| v as usize)
                    && off >= 8
                    && off + byte_len <= out.len()
                    && (off >= ifd0_range.end || off + byte_len <= ifd0_range.start)
                {
                    out[off..off + byte_len].fill(0);
                }
            }
        }

        // Remove matched entries from IFD0 in-place without shifting any other TIFF offsets.
        indices.sort_unstable();
        let mut kept = 0usize;
        for i in 0..count.min(1024) {
            if indices.binary_search(&i).is_ok() {
                continue;
            }
            if kept != i {
                let src = e.ifd0 + 2 + i * 12;
                let dst = e.ifd0 + 2 + kept * 12;
                out.copy_within(src..src + 12, dst);
            }
            kept += 1;
        }
        let next_ifd_off = e.ifd0 + 2 + count * 12;
        let new_next_ifd_off = e.ifd0 + 2 + kept * 12;
        out.copy_within(next_ifd_off..next_ifd_off + 4, new_next_ifd_off);
        out[new_next_ifd_off + 4..e.ifd0 + ifd0_len].fill(0);
        let new_count = kept as u16;
        let count_bytes = if e.big_endian {
            new_count.to_be_bytes()
        } else {
            new_count.to_le_bytes()
        };
        out[e.ifd0..e.ifd0 + 2].copy_from_slice(&count_bytes);
        Ok(out)
    }
}

/// Removes the `GPSInfo` IFD (`0x8825`) and zeroes its GPS tag values in a raw TIFF/EXIF buffer
/// while leaving all other IFD0 entries, `ExifIFD`, MakerNotes, and offsets intact.
pub fn strip_exif_gps(tiff: &[u8]) -> Result<Vec<u8>, Error> {
    strip_exif_tags(tiff, &[tag::GPS_IFD])
}

#[cfg(all(feature = "_heif", feature = "metadata"))]
fn encode_heif_exif_block(tiff: &[u8]) -> Result<Vec<u8>, Error> {
    let raw = tiff.strip_prefix(b"Exif\0\0").unwrap_or(tiff);
    if !raw.starts_with(b"II*\0") && !raw.starts_with(b"MM\0*") {
        return Err(Error::Invalid("invalid EXIF TIFF header"));
    }
    let mut block = Vec::with_capacity(4 + raw.len());
    block.extend_from_slice(&0u32.to_be_bytes());
    block.extend_from_slice(raw);
    Ok(block)
}

/// Losslessly edits or strips EXIF, GPS, XMP, and IPTC metadata on the primary image of a
/// HEIF/AVIF file (still images, grids, HDR gain-map files, and `.heics`/`.avis` sequences)
/// without re-encoding pixels.
#[cfg(feature = "_heif")]
pub fn remux_metadata(bytes: &[u8], patch: &MetadataPatch<'_>) -> Result<Vec<u8>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (bytes, patch);
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        let file = format::heif(bytes)?;
        remux_item_metadata(bytes, file.primary_id, patch)
    }
}

#[cfg(all(feature = "_heif", feature = "metadata"))]
fn exif_tags_to_strip(patch: &MetadataPatch<'_>) -> Vec<u16> {
    let mut tags = Vec::new();
    if patch.strip_gps {
        tags.push(tag::GPS_IFD);
    }
    if matches!(patch.xmp, MetadataAction::Remove) {
        tags.push(tag::XMP);
    }
    if matches!(patch.iptc, MetadataAction::Remove) {
        tags.push(tag::IPTC_NAA);
    }
    tags
}

/// Like [`remux_metadata`], targeting a specific image item `id`.
#[cfg(feature = "_heif")]
pub fn remux_item_metadata(
    bytes: &[u8],
    id: ItemId,
    patch: &MetadataPatch<'_>,
) -> Result<Vec<u8>, Error> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (bytes, id, patch);
        Err(format::no_metadata())
    }
    #[cfg(feature = "metadata")]
    {
        format::refuse(bytes)?;
        let tags = exif_tags_to_strip(patch);
        let exif_block = match patch.exif {
            MetadataAction::Keep if !tags.is_empty() => {
                let file = HeifFile::parse(bytes)?;
                if let Some(existing) = file.exif(id)? {
                    let stripped = strip_exif_tags(&existing, &tags)?;
                    if stripped != existing {
                        Some(encode_heif_exif_block(&stripped)?)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            MetadataAction::Replace(tiff) => Some(encode_heif_exif_block(tiff)?),
            MetadataAction::Keep | MetadataAction::Remove => None,
        };
        let exif_action = match (patch.exif, exif_block.as_deref()) {
            (MetadataAction::Remove, _) => MetadataAction::Remove,
            (_, Some(block)) => MetadataAction::Replace(block),
            (_, None) => MetadataAction::Keep,
        };
        let update = MetadataUpdate::new()
            .with_exif(exif_action)
            .with_xmp(patch.xmp)
            .with_iptc(patch.iptc)
            .with_rotation(patch.rotation)
            .with_mirror(patch.mirror)
            .with_clean_aperture(patch.clean_aperture);
        Ok(heifer_isobmff::remux_item_metadata(bytes, id, &update)?)
    }
}

#[cfg(all(feature = "_heif", feature = "metadata"))]
fn read_exif_from_reader<R: Read + Seek>(reader: &mut R) -> Result<Option<Vec<u8>>, RemuxError> {
    let end = reader.seek(SeekFrom::End(0))?;
    let mut at = 0u64;
    let mut header_buf = Vec::new();
    while at < end {
        reader.seek(SeekFrom::Start(at))?;
        let mut hdr = [0u8; 16];
        let n = reader.read(&mut hdr[..8])?;
        if n == 0 {
            break;
        }
        if n < 8 {
            return Err(heifer_isobmff::Error::UnexpectedEof.into());
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_size) = if size32 == 1 {
            reader.read_exact(&mut hdr[8..16])?;
            (u64::from_be_bytes(hdr[8..16].try_into().unwrap()), 16u64)
        } else if size32 == 0 {
            (end - at, 8u64)
        } else {
            (u64::from(size32), 8u64)
        };
        if box_size < hdr_size || at + box_size > end {
            return Err(heifer_isobmff::Error::UnexpectedEof.into());
        }
        if &box_type == b"ftyp" || &box_type == b"meta" {
            let len = usize::try_from(box_size).map_err(|_| heifer_isobmff::Error::InvalidBox {
                box_type: heifer_isobmff::FourCC(box_type),
                reason: "header box too large",
            })?;
            let start = header_buf.len();
            header_buf.resize(start + len, 0);
            header_buf[start..start + hdr_size as usize].copy_from_slice(&hdr[..hdr_size as usize]);
            reader.read_exact(&mut header_buf[start + hdr_size as usize..])?;
        }
        at += box_size;
    }
    let file = HeifFile::parse(&header_buf)?;
    let Some(exif_item) = file
        .referencing_items(file.primary_id, b"cdsc")
        .into_iter()
        .filter_map(|id| file.item(id).ok())
        .find(|i| i.item_type.0 == *b"Exif")
    else {
        return Ok(None);
    };
    let Some(loc) = &exif_item.location else {
        return Ok(None);
    };
    let mut raw = Vec::new();
    match loc.construction_method {
        heifer_isobmff::boxes::ConstructionMethod::Idat => {
            let bytes = file.exif(file.primary_id)?;
            return Ok(bytes);
        }
        heifer_isobmff::boxes::ConstructionMethod::File => {
            for ext in &loc.extents {
                let len =
                    usize::try_from(ext.length).map_err(|_| heifer_isobmff::Error::InvalidBox {
                        box_type: heifer_isobmff::FourCC(*b"iloc"),
                        reason: "EXIF extent too large",
                    })?;
                let start = raw.len();
                raw.resize(start + len, 0);
                reader.seek(SeekFrom::Start(ext.offset))?;
                reader.read_exact(&mut raw[start..])?;
            }
        }
        heifer_isobmff::boxes::ConstructionMethod::Item | _ => return Ok(None),
    }
    if raw.len() < 4 {
        return Ok(None);
    }
    let offset = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if 4 + offset > raw.len() {
        return Ok(None);
    }
    let tiff = heifer_isobmff::exif_tiff(&raw).unwrap_or(&raw[4 + offset..]);
    Ok(Some(tiff.to_vec()))
}

/// Streaming variant of [`remux_metadata`] that reads top-level headers (`ftyp`, `meta`, `moov`)
/// and copies `mdat` payloads in 64 KiB chunks from `reader` to `writer` without buffering the
/// entire file in memory.
#[cfg(feature = "_heif")]
pub fn remux_metadata_reader<R: Read + Seek, W: Write>(
    mut reader: R,
    writer: W,
    patch: &MetadataPatch<'_>,
) -> Result<(), RemuxError> {
    #[cfg(not(feature = "metadata"))]
    {
        let _ = (&mut reader, writer, patch);
        Err(heifer_isobmff::Error::Unimplemented(
            "metadata support requires the `metadata` feature",
        )
        .into())
    }
    #[cfg(feature = "metadata")]
    {
        if let Some(why) = format::refused(&format::peek(&mut reader)?) {
            return Err(heifer_isobmff::Error::Unimplemented(why).into());
        }
        let tags = exif_tags_to_strip(patch);
        let exif_block = match patch.exif {
            MetadataAction::Keep if !tags.is_empty() => {
                if let Some(existing) = read_exif_from_reader(&mut reader)? {
                    let stripped = strip_exif_tags(&existing, &tags).map_err(|e| {
                        heifer_isobmff::Error::InvalidBox {
                            box_type: heifer_isobmff::FourCC(*b"Exif"),
                            reason: match e {
                                Error::Invalid(s) => s,
                                _ => "invalid EXIF",
                            },
                        }
                    })?;
                    if stripped != existing {
                        Some(encode_heif_exif_block(&stripped).map_err(|_| {
                            heifer_isobmff::Error::InvalidBox {
                                box_type: heifer_isobmff::FourCC(*b"Exif"),
                                reason: "invalid EXIF TIFF header",
                            }
                        })?)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            MetadataAction::Replace(tiff) => Some(encode_heif_exif_block(tiff).map_err(|_| {
                heifer_isobmff::Error::InvalidBox {
                    box_type: heifer_isobmff::FourCC(*b"Exif"),
                    reason: "invalid EXIF TIFF header",
                }
            })?),
            MetadataAction::Keep | MetadataAction::Remove => None,
        };
        let exif_action = match (patch.exif, exif_block.as_deref()) {
            (MetadataAction::Remove, _) => MetadataAction::Remove,
            (_, Some(block)) => MetadataAction::Replace(block),
            (_, None) => MetadataAction::Keep,
        };
        reader.seek(SeekFrom::Start(0))?;
        let update = MetadataUpdate::new()
            .with_exif(exif_action)
            .with_xmp(patch.xmp)
            .with_iptc(patch.iptc)
            .with_rotation(patch.rotation)
            .with_mirror(patch.mirror)
            .with_clean_aperture(patch.clean_aperture);
        heifer_isobmff::remux_metadata_reader(reader, writer, &update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "metadata", feature = "hdr"))]
    #[test]
    fn apple_headroom_formula() {
        // Values of an iPhone 12 Pro photo: 2.58 stops.
        assert!((apple_headroom(1.686, 0.006_016) - 5.975).abs() < 1e-3);
        assert!((apple_headroom(0.5, 0.0) - 2f32.powf(1.8)).abs() < 1e-5);
        assert!((apple_headroom(0.5, 1.0) - 2f32.powf(1.5)).abs() < 1e-5);
        assert!((apple_headroom(2.0, 1.0) - 2f32.powf(2.0)).abs() < 1e-5);
        // Never below 1 (no darkening).
        assert_eq!(apple_headroom(2.0, 100.0), 1.0);
    }

    /// Little-endian TIFF with IFD0: Make (ASCII, out of line), Orientation = 6.
    fn sample() -> Vec<u8> {
        let mut d = b"II*\0".to_vec();
        d.extend_from_slice(&8u32.to_le_bytes());
        d.extend_from_slice(&2u16.to_le_bytes());
        // Make: type 2, count 7, offset 38
        d.extend_from_slice(&tag::MAKE.to_le_bytes());
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&7u32.to_le_bytes());
        d.extend_from_slice(&38u32.to_le_bytes());
        // Orientation: type 3, count 1, value 6
        d.extend_from_slice(&tag::ORIENTATION.to_le_bytes());
        d.extend_from_slice(&3u16.to_le_bytes());
        d.extend_from_slice(&1u32.to_le_bytes());
        d.extend_from_slice(&[6, 0, 0, 0]);
        d.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        d.extend_from_slice(b"Apple\0\0");
        d
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn reads_fields() {
        let data = sample();
        let e = Exif::parse(&data).unwrap();
        assert_eq!(e.orientation(), Some(6));
        assert_eq!(e.make(), Some("Apple"));
        assert_eq!(e.model(), None);
        assert!(!e.has_gps());
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn data_after_the_tags_is_not_referenced() {
        // IFD0: a text of 6 bytes at 50, and the EXIF IFD at 56. Then an IFD with a thumbnail.
        let mut t = b"II*\0\x08\0\0\0\x02\0".to_vec();
        t.extend(b"\x0F\x01\x02\0\x06\0\0\0\x32\0\0\0\x69\x87\x04\0\x01\0\0\0\x38\0\0\0");
        t.extend(b"\x4A\0\0\0");
        t.resize(50, 0);
        t.extend(b"Maker\0\x01\0\0\x90\x07\0\x04\0\0\x000230\xFF\xFF\xFF\xFF");
        t.extend(b"\x02\0\x01\x02\x04\0\x01\0\0\0\x64\0\0\0\x02\x02\x04\0\x01\0\0\0\x0A\0\0\0");
        t.extend([0; 4]);
        t.resize(300, 0xAA);
        let len = |t: &[u8]| Exif::parse(t).unwrap().referenced_len();
        assert_eq!(len(&t), Some(110));
        assert_eq!(len(&t[..110]), Some(110));
        assert_eq!(len(&t[..109]), None);
        // Loops, and tags that are not followed.
        let mut looped = t.clone();
        looped[30] = 8;
        assert_eq!(len(&looped), None);
        t[10..12].copy_from_slice(&tag::STRIP_OFFSETS.to_le_bytes());
        assert_eq!(len(&t), None);
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn iptc_in_exif_ifd0() {
        // Little-endian TIFF, IFD0 with one IPTC-NAA entry (UNDEFINED) pointing after the IFD.
        let iim = [0x1C, 2, 25, 0, 3, b'a', b'b', b'c'];
        let mut t = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0x83BBu16.to_le_bytes());
        t.extend_from_slice(&7u16.to_le_bytes());
        t.extend_from_slice(&(iim.len() as u32).to_le_bytes());
        t.extend_from_slice(&26u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&iim);
        let exif = Exif::parse(&t).unwrap();
        assert_eq!(exif.iptc(), Some(&iim[..]));
        // An offset past the end is ignored, not a panic.
        t[18..22].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(Exif::parse(&t).unwrap().iptc(), None);
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert!(Exif::parse(b"JUNK").is_none());
        let data = sample();
        for len in 0..data.len() {
            if let Some(e) = Exif::parse(&data[..len]) {
                let _ = (e.orientation(), e.make(), e.date_time(), e.has_gps());
            }
        }
    }

    /// Found by review: an orientation entry cut before its value panicked when encoding.
    #[cfg(any(
        all(feature = "metadata", feature = "image"),
        feature = "heic-encoder",
        feature = "avif-encoder",
        feature = "webp-encoder",
        feature = "tiff-encoder",
        feature = "png-encoder",
    ))]
    #[test]
    fn truncated_orientation_is_kept_as_is() {
        let exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0";
        for len in 0..=exif.len() {
            assert_eq!(exif_upright(&exif[..len]), exif[..len]);
        }
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn strip_exif_tags_removes_iptc_and_xmp() {
        let iim = [0x1C, 2, 25, 0, 3, b'a', b'b', b'c'];
        let xmp = b"<x:xmpmeta/>";
        // Little-endian TIFF with 3 IFD0 entries: Make (out of line), XMP (0x02BC), IPTC (0x83BB).
        // IFD0 at 8: 2 + 3*12 + 4 = 42 bytes (ends at 50).
        let mut t = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&3u16.to_le_bytes());
        // 0x010F Make at offset 50
        t.extend_from_slice(&tag::MAKE.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        t.extend_from_slice(&6u32.to_le_bytes());
        t.extend_from_slice(&50u32.to_le_bytes());
        // 0x02BC XMP at offset 56
        t.extend_from_slice(&0x02BCu16.to_le_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&(xmp.len() as u32).to_le_bytes());
        t.extend_from_slice(&56u32.to_le_bytes());
        // 0x83BB IPTC at offset 56 + xmp.len()
        t.extend_from_slice(&tag::IPTC_NAA.to_le_bytes());
        t.extend_from_slice(&7u16.to_le_bytes());
        t.extend_from_slice(&(iim.len() as u32).to_le_bytes());
        t.extend_from_slice(&((56 + xmp.len()) as u32).to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(b"Canon\0");
        t.extend_from_slice(xmp);
        t.extend_from_slice(&iim);

        let stripped = strip_exif_tags(&t, &[0x02BC, tag::IPTC_NAA]).unwrap();
        let e = Exif::parse(&stripped).unwrap();
        assert_eq!(e.make(), Some("Canon"));
        assert!(e.iptc().is_none());
        assert_eq!(e.u16(e.ifd0), Some(1));
        assert!(!stripped.windows(xmp.len()).any(|w| w == xmp));
        assert!(!stripped.windows(iim.len()).any(|w| w == iim));
    }

    #[cfg(all(feature = "metadata", feature = "heic", feature = "heic-encoder"))]
    #[test]
    fn remux_transforms_and_reader_work() {
        let pixels = vec![128u8; 4 * 4 * 3];
        let encoded = crate::encode_rgb8(4, 4, &pixels, &crate::EncodeOptions::default()).unwrap();
        let patch = MetadataPatch::new()
            .with_rotation(TransformAction::Set(1))
            .with_mirror(TransformAction::Set(true))
            .with_clean_aperture(TransformAction::Set(CleanAperture {
                width: (2, 1),
                height: (2, 1),
                horiz_offset: (0, 1),
                vert_offset: (0, 1),
            }));
        let remuxed = remux_metadata(&encoded, &patch).unwrap();
        let mut streamed = Vec::new();
        remux_metadata_reader(std::io::Cursor::new(&encoded), &mut streamed, &patch).unwrap();
        assert_eq!(remuxed, streamed);
        let file = HeifFile::parse(&remuxed).unwrap();
        let mut has_rot = false;
        let mut has_mir = false;
        let mut has_clap = false;
        for p in file.item_properties(file.primary_id).unwrap() {
            match p {
                heifer_isobmff::boxes::Property::Rotation(r) => {
                    assert_eq!(*r, 1);
                    has_rot = true;
                }
                heifer_isobmff::boxes::Property::Mirror(m) => {
                    assert!(*m);
                    has_mir = true;
                }
                heifer_isobmff::boxes::Property::CleanAperture { width, .. } => {
                    assert_eq!(*width, (2, 1));
                    has_clap = true;
                }
                _ => {}
            }
        }
        assert!(has_rot && has_mir && has_clap);
    }
}
