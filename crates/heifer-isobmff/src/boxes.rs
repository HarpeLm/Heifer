//! Typed parsers for the boxes used by HEIF (ISO/IEC 23008-12) and ISOBMFF (ISO/IEC 14496-12).
//!
//! Each `parse` function takes the box *content* (everything after the box header).

use std::collections::BTreeMap;

use crate::reader::Reader;
use crate::{Error, FourCC};

fn invalid(box_type: &[u8; 4], reason: &'static str) -> Error {
    Error::InvalidBox {
        box_type: FourCC(*box_type),
        reason,
    }
}

/// `ftyp`: file type and compatible brands.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileType {
    /// Main brand, e.g. `heic` or `mif1`.
    pub major_brand: FourCC,
    /// Version of the major brand.
    pub minor_version: u32,
    /// Other brands the file conforms to.
    pub compatible_brands: Vec<FourCC>,
}

impl FileType {
    /// Parses the content of an `ftyp` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        let major_brand = r.fourcc()?;
        let minor_version = r.u32()?;
        let mut compatible_brands = Vec::new();
        while r.remaining() >= 4 {
            compatible_brands.push(r.fourcc()?);
        }
        Ok(Self {
            major_brand,
            minor_version,
            compatible_brands,
        })
    }

    /// Whether the file declares `brand` as major or compatible brand.
    pub fn has_brand(&self, brand: &[u8; 4]) -> bool {
        self.major_brand.0 == *brand || self.compatible_brands.iter().any(|b| b.0 == *brand)
    }
}

/// `hdlr`: returns the handler type (`pict` for HEIF images).
pub fn parse_handler(content: &[u8]) -> Result<FourCC, Error> {
    let mut r = Reader::new(content);
    r.full_box()?;
    r.u32()?; // pre_defined
    r.fourcc()
}

/// `pitm`: returns the primary item ID.
pub fn parse_primary_item(content: &[u8]) -> Result<u32, Error> {
    let mut r = Reader::new(content);
    let (version, _) = r.full_box()?;
    if version == 0 {
        r.u16().map(u32::from)
    } else {
        r.u32()
    }
}

/// One `infe` entry of the `iinf` box.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ItemInfo {
    /// Item ID.
    pub id: u32,
    /// Item type, e.g. `hvc1`, `grid`, `Exif`, `mime`.
    pub item_type: FourCC,
    /// Human-readable name (often empty).
    pub name: String,
    /// MIME content type, only for `mime` items.
    pub content_type: Option<String>,
    /// Whether the item is hidden (not meant to be displayed on its own).
    pub hidden: bool,
}

/// `iinf`: parses all `infe` entries (versions 0, 1, 2, and 3).
pub fn parse_item_infos(content: &[u8]) -> Result<Vec<ItemInfo>, Error> {
    let mut r = Reader::new(content);
    let (version, _) = r.full_box()?;
    let count = if version == 0 {
        u32::from(r.u16()?)
    } else {
        r.u32()?
    };
    let children = r.rest();
    let mut items = Vec::with_capacity(count.min(4096) as usize);
    for child in crate::BoxIter::new(children) {
        let child = child?;
        if child.header.box_type.0 == *b"infe" {
            items.push(parse_item_info_entry(child.content)?);
        }
    }
    Ok(items)
}

fn parse_item_info_entry(content: &[u8]) -> Result<ItemInfo, Error> {
    let mut r = Reader::new(content);
    let (version, flags) = r.full_box()?;
    if version < 2 {
        let id = u32::from(r.u16()?);
        r.u16()?; // item_protection_index
        let name = r.cstring();
        let content_type_str = r.cstring();
        let _content_encoding = r.cstring();
        let item_type = if !content_type_str.is_empty() {
            FourCC(*b"mime")
        } else if name.eq_ignore_ascii_case("exif") {
            FourCC(*b"Exif")
        } else {
            FourCC(*b"data")
        };
        let content_type = (!content_type_str.is_empty()).then_some(content_type_str);
        return Ok(ItemInfo {
            id,
            item_type,
            name,
            content_type,
            hidden: flags & 1 != 0,
        });
    }
    let id = match version {
        2 => u32::from(r.u16()?),
        3 => r.u32()?,
        _ => return Err(Error::Unimplemented("infe version > 3")),
    };
    r.u16()?; // item_protection_index
    let item_type = r.fourcc()?;
    let name = r.cstring();
    let content_type = (item_type.0 == *b"mime").then(|| r.cstring());
    Ok(ItemInfo {
        id,
        item_type,
        name,
        content_type,
        hidden: flags & 1 != 0,
    })
}

/// Where the bytes of an item are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConstructionMethod {
    /// Offsets are relative to the start of the file.
    File,
    /// Offsets are relative to the content of the `idat` box.
    Idat,
    /// Offsets are relative to the data of other items, the `iloc` references of the item.
    Item,
}

/// One contiguous chunk of an item's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// Absolute offset (base offset already added).
    pub offset: u64,
    /// Length in bytes. 0 means "until the end of the file / idat / source item".
    pub length: u64,
    /// `extent_index`: with [`ConstructionMethod::Item`], 1-based index of the source item
    /// among the item's `iloc` references. 0 when the box does not store it (meaning 1).
    pub index: u64,
}

/// One entry of the `iloc` box.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ItemLocation {
    /// Item ID.
    pub id: u32,
    /// Where offsets point to.
    pub construction_method: ConstructionMethod,
    /// Data chunks, to be concatenated in order.
    pub extents: Vec<Extent>,
}

/// Maximum number of extents accepted in one `iloc` box.
///
/// Each extent costs 24 bytes in memory, so this bounds the metadata of a maliciously large
/// box to a few tens of megabytes while staying far above anything a real file uses.
const MAX_ILOC_EXTENTS: usize = 1 << 20;

/// `iloc`: item locations. Field sizes are declared in the box header (4-bit values: 0, 4 or 8 bytes).
pub fn parse_item_locations(content: &[u8]) -> Result<Vec<ItemLocation>, Error> {
    let mut r = Reader::new(content);
    let (version, _) = r.full_box()?;
    if version > 2 {
        return Err(invalid(b"iloc", "unknown version"));
    }
    let sizes = r.u8()?;
    let (offset_size, length_size) = (sizes >> 4, sizes & 0x0F);
    let sizes = r.u8()?;
    let base_offset_size = sizes >> 4;
    let index_size = if version >= 1 { sizes & 0x0F } else { 0 };
    let count = if version < 2 {
        u32::from(r.u16()?)
    } else {
        r.u32()?
    };

    // Every item takes at least the ID, the construction method (when present), the data
    // reference index, the base offset and the extent count. A count that cannot fit in the
    // box, as a malicious file may declare, must not make us loop over it.
    let item_header_size = (if version < 2 { 2 } else { 4 })
        + (if version >= 1 { 2 } else { 0 })
        + 2
        + usize::from(base_offset_size)
        + 2;
    if !usize::try_from(count).is_ok_and(|n| n <= r.remaining() / item_header_size) {
        return Err(invalid(b"iloc", "item count exceeds box size"));
    }

    // Bytes each extent consumes. With all field sizes at 0 an extent carries no information
    // at all, so a box could otherwise declare hundreds of thousands of empty extents in a few
    // bytes each and exhaust memory.
    let extent_size = usize::from(index_size) + usize::from(offset_size) + usize::from(length_size);
    let mut total_extents = 0usize;

    let mut items = Vec::with_capacity(count.min(4096) as usize);
    for _ in 0..count {
        let id = if version < 2 {
            u32::from(r.u16()?)
        } else {
            r.u32()?
        };
        let construction_method = if version >= 1 {
            match r.u16()? & 0x0F {
                0 => ConstructionMethod::File,
                1 => ConstructionMethod::Idat,
                2 => ConstructionMethod::Item,
                _ => return Err(invalid(b"iloc", "unknown construction method")),
            }
        } else {
            ConstructionMethod::File
        };
        r.u16()?; // data_reference_index: 0 = this file
        let base_offset = r.uint(base_offset_size)?;
        let extent_count = r.u16()?;
        if extent_size == 0 {
            if extent_count > 1 {
                return Err(invalid(b"iloc", "extents without any field"));
            }
        } else if usize::from(extent_count) > r.remaining() / extent_size {
            return Err(invalid(b"iloc", "extent count exceeds box size"));
        }
        total_extents = total_extents
            .checked_add(usize::from(extent_count))
            .filter(|&n| n <= MAX_ILOC_EXTENTS)
            .ok_or_else(|| invalid(b"iloc", "too many extents"))?;
        let mut extents = Vec::with_capacity(usize::from(extent_count));
        for _ in 0..extent_count {
            let index = r.uint(index_size)?;
            let offset = r.uint(offset_size)?;
            let length = r.uint(length_size)?;
            let offset = base_offset
                .checked_add(offset)
                .ok_or_else(|| invalid(b"iloc", "offset overflow"))?;
            extents.push(Extent {
                offset,
                length,
                index,
            });
        }
        items.push(ItemLocation {
            id,
            construction_method,
            extents,
        });
    }
    Ok(items)
}

/// One reference of the `iref` box: `from` points to each item of `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ItemReference {
    /// Reference type: `dimg` (derived image), `thmb` (thumbnail), `cdsc` (metadata), `auxl` (auxiliary)...
    pub ref_type: FourCC,
    /// Referencing item.
    pub from: u32,
    /// Referenced items, in order (tile order for grids).
    pub to: Vec<u32>,
}

/// `iref`: item references.
pub fn parse_item_references(content: &[u8]) -> Result<Vec<ItemReference>, Error> {
    let mut r = Reader::new(content);
    let (version, _) = r.full_box()?;
    let mut refs = Vec::new();
    for child in crate::BoxIter::new(r.rest()) {
        let child = child?;
        let mut c = Reader::new(child.content);
        let id = |c: &mut Reader<'_>| {
            if version == 0 {
                c.u16().map(u32::from)
            } else {
                c.u32()
            }
        };
        let from = id(&mut c)?;
        let count = c.u16()?;
        // Every referenced ID needs its full width; a malicious count must not make the
        // collector reserve for entries that the box cannot hold.
        let id_size = if version == 0 { 2 } else { 4 };
        if usize::from(count) > c.remaining() / id_size {
            return Err(invalid(b"iref", "reference count exceeds box size"));
        }
        let to = (0..count)
            .map(|_| id(&mut c))
            .collect::<Result<Vec<_>, _>>()?;
        refs.push(ItemReference {
            ref_type: child.header.box_type,
            from,
            to,
        });
    }
    Ok(refs)
}

/// One association of the `ipma` box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PropertyAssociation {
    /// 1-based index into the `ipco` property list (0 means "no property").
    pub index: u16,
    /// Whether a reader must understand this property to display the item.
    pub essential: bool,
}

/// `ipma`: for each item ID, the list of associated properties.
pub fn parse_property_associations(
    content: &[u8],
) -> Result<Vec<(u32, Vec<PropertyAssociation>)>, Error> {
    let mut r = Reader::new(content);
    let (version, flags) = r.full_box()?;
    let count = r.u32()?;
    // Each entry holds at least the item ID and its association count. Bound the loop by the
    // bytes that are actually there, like `iloc` does.
    let entry_size = (if version < 1 { 2usize } else { 4 }) + 1;
    if !usize::try_from(count).is_ok_and(|n| n <= r.remaining() / entry_size) {
        return Err(invalid(b"ipma", "association count exceeds box size"));
    }
    let mut out = Vec::with_capacity(count.min(4096) as usize);
    for _ in 0..count {
        let id = if version < 1 {
            u32::from(r.u16()?)
        } else {
            r.u32()?
        };
        let n = r.u8()?;
        let assoc_size = if flags & 1 != 0 { 2 } else { 1 };
        if usize::from(n) > r.remaining() / assoc_size {
            return Err(invalid(b"ipma", "association list exceeds box size"));
        }
        let mut assocs = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            let (essential, index) = if flags & 1 != 0 {
                let v = r.u16()?;
                (v & 0x8000 != 0, v & 0x7FFF)
            } else {
                let v = r.u8()?;
                (v & 0x80 != 0, u16::from(v & 0x7F))
            };
            assocs.push(PropertyAssociation { index, essential });
        }
        out.push((id, assocs));
    }
    Ok(out)
}

/// `hvcC`: HEVC decoder configuration (ISO/IEC 14496-15 §8.3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HevcConfig {
    /// `general_profile_idc` (1 = Main, 2 = Main 10, 3 = Main Still Picture, 4 = RExt).
    pub profile_idc: u8,
    /// `general_level_idc`.
    pub level_idc: u8,
    /// 0 = monochrome, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4.
    pub chroma_format: u8,
    /// Luma bit depth (8, 10...).
    pub bit_depth_luma: u8,
    /// Chroma bit depth.
    pub bit_depth_chroma: u8,
    /// Size in bytes of the length prefix of each NAL unit in the item data (1, 2 or 4).
    pub nal_length_size: u8,
    /// Parameter sets (VPS, SPS, PPS, SEI...), without start codes, in declaration order.
    pub nal_units: Vec<Vec<u8>>,
}

impl HevcConfig {
    /// A configuration whose luma and chroma have the same `bit_depth`, with 4-byte NAL unit
    /// lengths. `nal_units` holds the parameter sets.
    pub fn new(
        profile_idc: u8,
        level_idc: u8,
        chroma_format: u8,
        bit_depth: u8,
        nal_units: Vec<Vec<u8>>,
    ) -> Self {
        Self {
            profile_idc,
            level_idc,
            chroma_format,
            bit_depth_luma: bit_depth,
            bit_depth_chroma: bit_depth,
            nal_length_size: 4,
            nal_units,
        }
    }

    /// Parses the content of an `hvcC` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        // 0 comes from writers older than the final standard, with the same fields.
        if r.u8()? > 1 {
            return Err(invalid(b"hvcC", "configurationVersion must be 1"));
        }
        let profile_idc = r.u8()? & 0x1F;
        r.bytes(4 + 6)?; // compatibility flags + constraint flags
        let level_idc = r.u8()?;
        r.bytes(2 + 1)?; // min_spatial_segmentation_idc, parallelismType
        let chroma_format = r.u8()? & 0x03;
        let bit_depth_luma = (r.u8()? & 0x07) + 8;
        let bit_depth_chroma = (r.u8()? & 0x07) + 8;
        r.bytes(2)?; // avgFrameRate
        let nal_length_size = (r.u8()? & 0x03) + 1;
        if nal_length_size == 3 {
            return Err(invalid(b"hvcC", "NAL length size of 3 bytes is forbidden"));
        }
        let nal_units = nal_arrays(&mut r)?;
        Ok(Self {
            profile_idc,
            level_idc,
            chroma_format,
            bit_depth_luma,
            bit_depth_chroma,
            nal_length_size,
            nal_units,
        })
    }
}

/// The parameter sets of the layers above the base one, from the content of an `lhvC` box (ISO/IEC
/// 14496-15 §9.6.3): MV-HEVC tracks have one next to `hvcC`.
pub(crate) fn layer_nal_units(content: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut r = Reader::new(content);
    // Version, min_spatial_segmentation_idc, parallelismType, then temporal layers and the length
    // size of `hvcC` again.
    r.bytes(1 + 2 + 1 + 1)?;
    nal_arrays(&mut r)
}

/// The NAL units that end an `hvcC` or `lhvC` box.
fn nal_arrays(r: &mut Reader<'_>) -> Result<Vec<Vec<u8>>, Error> {
    let arrays = r.u8()?;
    let mut nal_units = Vec::new();
    for _ in 0..arrays {
        r.u8()?; // array_completeness + NAL_unit_type
        let n = r.u16()?;
        for _ in 0..n {
            let len = r.u16()?;
            let nal = r.bytes(usize::from(len))?;
            // A NAL unit has at least a 2-byte header (H.265 §7.3.1), so an empty entry is
            // malformed; drop it rather than emit a bare start code for it.
            if !nal.is_empty() {
                nal_units.push(nal.to_vec());
            }
        }
    }
    Ok(nal_units)
}

/// `av1C`: AV1 codec configuration (AV1 Codec ISO Media File Format Binding §2.3).
///
/// Not a [`Property`] variant: [`HeifFile::av1_config`](crate::HeifFile::av1_config) parses it
/// from the raw property.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Av1Config {
    /// `seq_profile` (0 = Main, 1 = High, 2 = Professional).
    pub profile: u8,
    /// `seq_level_idx_0`.
    pub level_idx: u8,
    /// `seq_tier_0`.
    pub tier: u8,
    /// Bits per sample: 8, 10 or 12.
    pub bit_depth: u8,
    /// Whether the image has luma only.
    pub monochrome: bool,
    /// Horizontal chroma subsampling (`true` for 4:2:0 and 4:2:2).
    pub subsampling_x: bool,
    /// Vertical chroma subsampling (`true` for 4:2:0).
    pub subsampling_y: bool,
    /// `chroma_sample_position` (0 = unknown, 1 = vertical, 2 = colocated).
    pub chroma_sample_position: u8,
    /// `configOBUs`: OBUs (normally a sequence header) to decode before the item data.
    pub config_obus: Vec<u8>,
}

impl Av1Config {
    /// The configuration of a stream with tier 0 and an unknown chroma sample position.
    pub fn new(
        profile: u8,
        level_idx: u8,
        bit_depth: u8,
        monochrome: bool,
        subsampling_x: bool,
        subsampling_y: bool,
        config_obus: Vec<u8>,
    ) -> Self {
        Self {
            profile,
            level_idx,
            tier: 0,
            bit_depth,
            monochrome,
            subsampling_x,
            subsampling_y,
            chroma_sample_position: 0,
            config_obus,
        }
    }

    /// The content of an `av1C` box, which [`parse`](Self::parse) reads back.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = vec![
            0x81,
            self.profile << 5 | self.level_idx & 0x1F,
            self.tier << 7
                | u8::from(self.bit_depth > 8) << 6
                | u8::from(self.bit_depth == 12) << 5
                | u8::from(self.monochrome) << 4
                | u8::from(self.subsampling_x) << 3
                | u8::from(self.subsampling_y) << 2
                | self.chroma_sample_position & 3,
            0, // no initial_presentation_delay
        ];
        b.extend_from_slice(&self.config_obus);
        b
    }

    /// Parses the content of an `av1C` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        if r.u8()? != 0x81 {
            return Err(invalid(b"av1C", "marker must be 1 and version 1"));
        }
        let b = r.u8()?;
        let (profile, level_idx) = (b >> 5, b & 0x1F);
        let b = r.u8()?;
        let (high_bitdepth, twelve_bit) = (b & 0x40 != 0, b & 0x20 != 0);
        r.u8()?; // initial_presentation_delay
        Ok(Self {
            profile,
            level_idx,
            tier: b >> 7,
            bit_depth: match (high_bitdepth, twelve_bit) {
                (false, _) => 8,
                (true, false) => 10,
                (true, true) => 12,
            },
            monochrome: b & 0x10 != 0,
            subsampling_x: b & 0x08 != 0,
            subsampling_y: b & 0x04 != 0,
            chroma_sample_position: b & 0x03,
            config_obus: r.rest().to_vec(),
        })
    }
}

/// `colr`: colour information.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColorInfo {
    /// Coded colour parameters (ITU-T H.273 code points).
    Nclx {
        /// Colour primaries (1 = BT.709, 9 = BT.2020, 12 = Display P3).
        primaries: u16,
        /// Transfer characteristics (13 = sRGB, 16 = PQ, 18 = HLG).
        transfer: u16,
        /// Matrix coefficients (1 = BT.709, 5/6 = BT.601, 9 = BT.2020).
        matrix: u16,
        /// Whether sample values use the full range.
        full_range: bool,
    },
    /// Embedded ICC profile (`prof` or `rICC`).
    Icc(Vec<u8>),
}

/// One component of an uncompressed frame (`uncC`, ISO/IEC 23001-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct UncompressedComponent {
    /// Component index in the frame.
    pub index: u16,
    /// Bits used by one sample, from 1 to 256.
    pub bit_depth: u16,
    /// Sample representation: 0 unsigned, 1 float, 2 complex, 3 signed.
    pub format: u8,
    /// Bytes each sample is aligned to, or 0 for no alignment.
    pub align_size: u8,
}

/// One component description of a `cmpd` box (ISO/IEC 23001-17).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ComponentDescription {
    /// Component type code: 0 monochrome, 1 Y, 2 Cb, 3 Cr, 4 red, 5 green, 6 blue, 7 alpha,
    /// 8 depth, 9 disparity, 10 palette, 11 filter array, 12 padded, 13 to 16 CMYK.
    pub component_type: u16,
    /// Type URI when the component type code is 0x8000 or above.
    pub uri: Option<String>,
}

/// `cmpd`: component descriptions of an uncompressed frame (ISO/IEC 23001-17).
///
/// The `uncC` components index into this list to say what each coded component holds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ComponentDescriptions {
    /// Components, in the order `uncC` indexes them.
    pub components: Vec<ComponentDescription>,
}

impl ComponentDescriptions {
    /// Parses the content of a `cmpd` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        let count = r.u32()?;
        if count > 256 {
            return Err(invalid(b"cmpd", "too many components"));
        }
        let mut components = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let component_type = r.u16()?;
            let uri = if component_type >= 0x8000 {
                Some(r.cstring())
            } else {
                None
            };
            components.push(ComponentDescription {
                component_type,
                uri,
            });
        }
        Ok(Self { components })
    }
}

/// `uncC`: configuration of an uncompressed frame (ISO/IEC 23001-17).
///
/// Version 0 describes the components explicitly. Version 1 uses a four-character profile code
/// and leaves `components` empty; heifer only decodes version 0.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UncompressedConfig {
    /// Box version: 0 for explicit components, 1 for a profile code.
    pub version: u8,
    /// Profile four-character code, or 0 when the frame does not follow a profile.
    pub profile: u32,
    /// Components of the frame, in storage order.
    pub components: Vec<UncompressedComponent>,
    /// 0 none, 1 4:2:2, 2 4:2:0, 3 4:1:1.
    pub sampling: u8,
    /// 0 component, 1 pixel, 2 mixed, 3 row, 4 tile-component, 5 multi-Y.
    pub interleave: u8,
    /// Block size in bytes, 0 when components are not grouped in blocks.
    pub block_size: u8,
    /// Whether component samples are little-endian.
    pub components_little_endian: bool,
    /// Whether block padding is in the least significant bits.
    pub block_pad_lsb: bool,
    /// Whether block headers are little-endian.
    pub block_little_endian: bool,
    /// Whether block data is stored in reverse order.
    pub block_reversed: bool,
    /// Whether padding bytes have an unknown value.
    pub pad_unknown: bool,
    /// Bytes per pixel, 0 when pixels are not aligned.
    pub pixel_size: u32,
    /// Bytes each row is aligned to, or 0 for no alignment.
    pub row_align_size: u32,
    /// Bytes each tile is aligned to, or 0 for no alignment.
    pub tile_align_size: u32,
    /// Number of tile columns.
    pub columns: u32,
    /// Number of tile rows.
    pub rows: u32,
}

impl UncompressedConfig {
    /// Parses the content of an `uncC` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        let (version, _) = r.full_box()?;
        let profile = r.u32()?;
        if version == 1 {
            return Ok(Self {
                version,
                profile,
                components: Vec::new(),
                sampling: 0,
                interleave: 1,
                block_size: 0,
                components_little_endian: false,
                block_pad_lsb: false,
                block_little_endian: false,
                block_reversed: false,
                pad_unknown: false,
                pixel_size: 0,
                row_align_size: 0,
                tile_align_size: 0,
                columns: 1,
                rows: 1,
            });
        }
        if version != 0 {
            return Err(invalid(b"uncC", "only versions 0 and 1 are defined"));
        }
        let count = r.u32()?;
        if count > 256 {
            return Err(invalid(b"uncC", "too many components"));
        }
        let mut components = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let index = r.u16()?;
            let bit_depth = u16::from(r.u8()?) + 1;
            let format = r.u8()?;
            let align_size = r.u8()?;
            if format > 3 {
                return Err(invalid(b"uncC", "component format must be 0 to 3"));
            }
            if align_size != 0 && u32::from(align_size) * 8 < u32::from(bit_depth) {
                return Err(invalid(
                    b"uncC",
                    "component alignment is smaller than its bit depth",
                ));
            }
            components.push(UncompressedComponent {
                index,
                bit_depth,
                format,
                align_size,
            });
        }
        let sampling = r.u8()?;
        if sampling > 3 {
            return Err(invalid(b"uncC", "sampling mode must be 0 to 3"));
        }
        let interleave = r.u8()?;
        if interleave > 5 {
            return Err(invalid(b"uncC", "interleave mode must be 0 to 5"));
        }
        let block_size = r.u8()?;
        let flags = r.u8()?;
        let pixel_size = r.u32()?;
        let row_align_size = r.u32()?;
        let tile_align_size = r.u32()?;
        let columns = r
            .u32()?
            .checked_add(1)
            .ok_or_else(|| invalid(b"uncC", "tile column count overflows a 32-bit integer"))?;
        let rows = r
            .u32()?
            .checked_add(1)
            .ok_or_else(|| invalid(b"uncC", "tile row count overflows a 32-bit integer"))?;
        Ok(Self {
            version,
            profile,
            components,
            sampling,
            interleave,
            block_size,
            components_little_endian: flags & 0x80 != 0,
            block_pad_lsb: flags & 0x40 != 0,
            block_little_endian: flags & 0x20 != 0,
            block_reversed: flags & 0x10 != 0,
            pad_unknown: flags & 0x08 != 0,
            pixel_size,
            row_align_size,
            tile_align_size,
            columns,
            rows,
        })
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

    /// Parses the content of a `clli` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        Ok(Self {
            max_content_light_level: r.u16()?,
            max_pic_average_light_level: r.u16()?,
        })
    }

    /// Encodes this `clli` payload (4 bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4);
        out.extend_from_slice(&self.max_content_light_level.to_be_bytes());
        out.extend_from_slice(&self.max_pic_average_light_level.to_be_bytes());
        out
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

    /// Parses the content of an `mdcv` box.
    pub fn parse(content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        let p0 = (r.u16()?, r.u16()?);
        let p1 = (r.u16()?, r.u16()?);
        let p2 = (r.u16()?, r.u16()?);
        let white_point = (r.u16()?, r.u16()?);
        let max_display_mastering_luminance = r.u32()?;
        let min_display_mastering_luminance = r.u32()?;
        Ok(Self {
            display_primaries: [p0, p1, p2],
            white_point,
            max_display_mastering_luminance,
            min_display_mastering_luminance,
        })
    }

    /// Encodes this `mdcv` payload (24 bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        for &(x, y) in &self.display_primaries {
            out.extend_from_slice(&x.to_be_bytes());
            out.extend_from_slice(&y.to_be_bytes());
        }
        out.extend_from_slice(&self.white_point.0.to_be_bytes());
        out.extend_from_slice(&self.white_point.1.to_be_bytes());
        out.extend_from_slice(&self.max_display_mastering_luminance.to_be_bytes());
        out.extend_from_slice(&self.min_display_mastering_luminance.to_be_bytes());
        out
    }
}

/// An item property, from the `ipco` box.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Property {
    /// `hvcC`: HEVC decoder configuration.
    HevcConfig(HevcConfig),
    /// `ispe`: image width and height.
    ImageSize {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// `colr`: colour information.
    Color(ColorInfo),
    /// `pixi`: bits per channel.
    PixelInfo(Vec<u8>),
    /// `uncC`: configuration of an uncompressed frame (ISO/IEC 23001-17).
    UncompressedConfig(UncompressedConfig),
    /// `cmpd`: component descriptions of an uncompressed frame (ISO/IEC 23001-17).
    ComponentDescriptions(ComponentDescriptions),
    /// `irot`: anti-clockwise rotation, in multiples of 90°.
    Rotation(u8),
    /// `imir`: mirroring. `true` exchanges top and bottom (coded 0), `false` left and right (coded 1).
    Mirror(bool),
    /// `clap`: clean aperture (crop), as fractions.
    CleanAperture {
        /// Width numerator / denominator.
        width: (u32, u32),
        /// Height numerator / denominator.
        height: (u32, u32),
        /// Horizontal offset numerator / denominator.
        horiz_offset: (i32, u32),
        /// Vertical offset numerator / denominator.
        vert_offset: (i32, u32),
    },
    /// `auxC`: auxiliary image type, e.g. `urn:mpeg:hevc:2015:auxid:1` (alpha).
    AuxiliaryType(String),
    /// `clli`: content light level information.
    ContentLightLevel(ContentLightLevel),
    /// `mdcv`: mastering display colour volume.
    MasteringDisplayColourVolume(MasteringDisplayColourVolume),
    /// Any other property, kept raw.
    Unknown(FourCC, Vec<u8>),
}

impl Property {
    /// Parses one property box.
    pub fn parse(box_type: FourCC, content: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(content);
        Ok(match &box_type.0 {
            b"hvcC" => Self::HevcConfig(HevcConfig::parse(content)?),
            b"ispe" => {
                r.full_box()?;
                Self::ImageSize {
                    width: r.u32()?,
                    height: r.u32()?,
                }
            }
            b"colr" => match &r.fourcc()?.0 {
                b"nclx" => Self::Color(ColorInfo::Nclx {
                    primaries: r.u16()?,
                    transfer: r.u16()?,
                    matrix: r.u16()?,
                    full_range: r.u8()? & 0x80 != 0,
                }),
                b"prof" | b"rICC" => Self::Color(ColorInfo::Icc(r.rest().to_vec())),
                _ => Self::Unknown(box_type, content.to_vec()),
            },
            b"pixi" => {
                r.full_box()?;
                let n = r.u8()?;
                Self::PixelInfo(r.bytes(usize::from(n))?.to_vec())
            }
            b"uncC" => Self::UncompressedConfig(UncompressedConfig::parse(content)?),
            b"cmpd" => Self::ComponentDescriptions(ComponentDescriptions::parse(content)?),
            b"irot" => Self::Rotation(r.u8()? & 0x03),
            b"imir" => Self::Mirror(r.u8()? & 0x01 == 0),
            b"clap" => Self::CleanAperture {
                width: (r.u32()?, r.u32()?),
                height: (r.u32()?, r.u32()?),
                horiz_offset: (r.i32()?, r.u32()?),
                vert_offset: (r.i32()?, r.u32()?),
            },
            b"auxC" => Self::AuxiliaryType(parse_auxiliary_type(content)?.0),
            b"clli" => Self::ContentLightLevel(ContentLightLevel::parse(content)?),
            b"mdcv" => {
                Self::MasteringDisplayColourVolume(MasteringDisplayColourVolume::parse(content)?)
            }
            _ => Self::Unknown(box_type, content.to_vec()),
        })
    }
}

/// Parses `auxC`: the auxiliary type URN and its subtype bytes.
fn parse_auxiliary_type(content: &[u8]) -> Result<(String, Vec<u8>), Error> {
    let mut r = Reader::new(content);
    r.full_box()?;
    let urn = r.cstring();
    Ok((urn, r.rest().to_vec()))
}

/// `ipco`: the list of properties, in order (indices in `ipma` are 1-based into this list).
pub fn parse_property_container(content: &[u8]) -> Result<Vec<Property>, Error> {
    let container = parse_property_container_with_aux_subtypes(content)?;
    match container.malformed.into_iter().next() {
        Some((_, error)) => Err(error),
        None => Ok(container.properties),
    }
}

/// An `ipco` property container: the properties, plus the subtype bytes of each `auxC` property
/// (one entry per property, `None` for the other properties).
pub(crate) struct PropertyContainer {
    /// Properties, in declaration order.
    pub properties: Vec<Property>,
    /// Auxiliary subtype bytes of each property.
    pub auxiliary_subtypes: Vec<Option<Vec<u8>>>,
    /// Properties kept as [`Property::Unknown`] because they do not parse, by index in
    /// `properties`, and why. Those that only describe the image are left out: it decodes the
    /// same without them.
    pub malformed: BTreeMap<usize, Error>,
}

/// `ipco`, keeping the subtype bytes of the `auxC` properties.
pub(crate) fn parse_property_container_with_aux_subtypes(
    content: &[u8],
) -> Result<PropertyContainer, Error> {
    let mut properties = Vec::new();
    let mut auxiliary_subtypes = Vec::new();
    let mut malformed = BTreeMap::new();
    for b in crate::BoxIter::new(content) {
        let b = b?;
        let kind = b.header.box_type;
        let property = Property::parse(kind, b.content).unwrap_or_else(|error| {
            if !matches!(&kind.0, b"clli" | b"mdcv" | b"pixi") {
                malformed.insert(properties.len(), error);
            }
            Property::Unknown(kind, b.content.to_vec())
        });
        properties.push(property);
        let subtypes = (&kind.0 == b"auxC").then(|| parse_auxiliary_type(b.content).ok());
        auxiliary_subtypes.push(subtypes.flatten().map(|(_, subtypes)| subtypes));
    }
    Ok(PropertyContainer {
        properties,
        auxiliary_subtypes,
        malformed,
    })
}

/// Description of a `grid` derived image (stored as the grid item's data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Grid {
    /// Number of tile rows.
    pub rows: u16,
    /// Number of tile columns.
    pub columns: u16,
    /// Final width, after cropping the assembled tiles.
    pub output_width: u32,
    /// Final height, after cropping the assembled tiles.
    pub output_height: u32,
}

impl Grid {
    /// Parses the data of a `grid` item.
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(data);
        if r.u8()? != 0 {
            return Err(invalid(b"grid", "unknown version"));
        }
        let flags = r.u8()?;
        let rows = u16::from(r.u8()?) + 1;
        let columns = u16::from(r.u8()?) + 1;
        let (output_width, output_height) = if flags & 1 != 0 {
            (r.u32()?, r.u32()?)
        } else {
            (u32::from(r.u16()?), u32::from(r.u16()?))
        };
        Ok(Self {
            rows,
            columns,
            output_width,
            output_height,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ftyp() {
        let f = FileType::parse(b"mif1\0\0\0\0mif1heic").unwrap();
        assert_eq!(f.major_brand, FourCC(*b"mif1"));
        assert!(f.has_brand(b"heic"));
        assert!(!f.has_brand(b"avif"));
    }

    /// ISO/IEC 23008-12, 6.5.12: axis 0 mirrors about the horizontal axis (top-bottom), 1 about
    /// the vertical one (left-right). The property had these two the wrong way round.
    #[test]
    fn imir_axis_0_exchanges_top_and_bottom() {
        let parse = |axis: u8| Property::parse(FourCC(*b"imir"), &[axis]).unwrap();
        assert_eq!(parse(0), Property::Mirror(true), "axis 0 is top-bottom");
        assert_eq!(parse(1), Property::Mirror(false), "axis 1 is left-right");
        // The remaining bits are reserved and must not be taken for the axis.
        assert_eq!(parse(0xFE), Property::Mirror(true));
        assert_eq!(parse(0xFF), Property::Mirror(false));
    }

    #[test]
    fn uncc_parses_components_and_layout() {
        #[rustfmt::skip]
        let content = [
            0, 0, 0, 0,             // version 0, flags
            0, 0, 0, 0,             // profile
            0, 0, 0, 1,             // component_count
            0, 0,                   // component_index
            9,                      // component_bit_depth_minus_one (10 bits)
            3,                      // component_format (signed)
            2,                      // component_align_size
            0,                      // sampling (none)
            1,                      // interleave (pixel)
            0,                      // block_size
            0x80,                   // components_little_endian
            0, 0, 0, 2,             // pixel_size
            0, 0, 0, 4,             // row_align_size
            0, 0, 0, 0,             // tile_align_size
            0, 0, 0, 0,             // num_tile_cols_minus_one
            0, 0, 0, 1,             // num_tile_rows_minus_one
        ];
        let Property::UncompressedConfig(config) =
            Property::parse(FourCC(*b"uncC"), &content).unwrap()
        else {
            panic!("not an uncompressed configuration");
        };
        assert_eq!(config.version, 0);
        assert_eq!(config.profile, 0);
        assert_eq!(config.components.len(), 1);
        assert_eq!(
            config.components[0],
            UncompressedComponent {
                index: 0,
                bit_depth: 10,
                format: 3,
                align_size: 2
            }
        );
        assert_eq!((config.sampling, config.interleave), (0, 1));
        assert!(config.components_little_endian);
        assert_eq!(config.pixel_size, 2);
        assert_eq!(config.row_align_size, 4);
        assert_eq!((config.columns, config.rows), (1, 2));
    }

    #[test]
    fn uncc_version_1_keeps_the_profile() {
        let content = [1, 0, 0, 0, b'r', b'g', b'b', b'3'];
        let Property::UncompressedConfig(config) =
            Property::parse(FourCC(*b"uncC"), &content).unwrap()
        else {
            panic!("not an uncompressed configuration");
        };
        assert_eq!(config.version, 1);
        assert_eq!(config.profile, u32::from_be_bytes(*b"rgb3"));
        assert!(config.components.is_empty());
    }

    #[test]
    fn iloc_version1_with_idat() {
        #[rustfmt::skip]
        let data = [
            1, 0, 0, 0,       // version 1, flags
            0x44, 0x40,       // offset_size=4, length_size=4, base_offset_size=4, index_size=0
            0, 1,             // item_count
            0, 7,             // item_ID
            0, 1,             // construction_method = idat
            0, 0,             // data_reference_index
            0, 0, 0, 100,     // base_offset
            0, 1,             // extent_count
            0, 0, 0, 5,       // extent_offset
            0, 0, 0, 8,       // extent_length
        ];
        let locs = parse_item_locations(&data).unwrap();
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].id, 7);
        assert_eq!(locs[0].construction_method, ConstructionMethod::Idat);
        assert_eq!(
            locs[0].extents,
            vec![Extent {
                offset: 105,
                length: 8,
                index: 0,
            }]
        );
    }

    #[test]
    fn iloc_item_count_exceeding_box_is_rejected() {
        #[rustfmt::skip]
        let data = [
            0, 0, 0, 0,       // version 0, flags
            0x00,             // offset_size=0, length_size=0
            0x10,             // base_offset_size=1, index_size=0
            0x03, 0xE8,       // item_count = 1000
            0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, // one item only
        ];
        let error = parse_item_locations(&data).expect_err("the count cannot fit in the box");
        assert!(matches!(error, Error::InvalidBox { .. }));
    }

    #[test]
    fn iloc_extents_without_fields_are_rejected() {
        // All field sizes are zero, so each extent would consume no byte at all: a 12-byte
        // box could otherwise declare 65535 extents per item.
        #[rustfmt::skip]
        let data = [
            0, 0, 0, 0,       // version 0, flags
            0x00,             // offset_size=0, length_size=0
            0x10,             // base_offset_size=1, index_size=0
            0, 1,             // item_count
            0, 7,             // item_ID
            0, 0,             // data_reference_index
            0,                // base_offset
            0xFF, 0xFF,       // extent_count = 65535
        ];
        let error = parse_item_locations(&data).expect_err("empty extents must be rejected");
        assert!(matches!(error, Error::InvalidBox { .. }));
    }

    #[test]
    fn iloc_accepts_a_single_extent_without_fields() {
        #[rustfmt::skip]
        let data = [
            0, 0, 0, 0,       // version 0, flags
            0x00,             // offset_size=0, length_size=0
            0x10,             // base_offset_size=1, index_size=0
            0, 1,             // item_count
            0, 7,             // item_ID
            0, 0,             // data_reference_index
            0,                // base_offset
            0, 1,             // extent_count
        ];
        let locs = parse_item_locations(&data).unwrap();
        assert_eq!(
            locs[0].extents,
            vec![Extent {
                offset: 0,
                length: 0,
                index: 0,
            }]
        );
    }

    #[test]
    fn ipma_small_and_large_indices() {
        #[rustfmt::skip]
        let small = [0, 0, 0, 0,  0, 0, 0, 1,  0, 9,  2,  0x81, 0x02];
        let a = parse_property_associations(&small).unwrap();
        assert_eq!(a[0].0, 9);
        assert_eq!(
            a[0].1,
            vec![
                PropertyAssociation {
                    index: 1,
                    essential: true
                },
                PropertyAssociation {
                    index: 2,
                    essential: false
                }
            ]
        );
        #[rustfmt::skip]
        let large = [0, 0, 0, 1,  0, 0, 0, 1,  0, 9,  1,  0x80, 0x90];
        let a = parse_property_associations(&large).unwrap();
        assert_eq!(
            a[0].1[0],
            PropertyAssociation {
                index: 0x90,
                essential: true
            }
        );
    }

    #[test]
    fn iref_count_exceeding_box_is_rejected() {
        #[rustfmt::skip]
        let data = [
            0, 0, 0, 0,             // version 0, flags
            0, 0, 0, 16,            // child size
            b'd', b'i', b'm', b'g', // reference type
            0, 9,                   // from
            0xFF, 0xFF,             // reference count = 65535
            0, 1, 0, 2,             // two IDs only
        ];
        let error = parse_item_references(&data).expect_err("the count cannot fit in the box");
        assert!(matches!(error, Error::InvalidBox { .. }));
    }

    #[test]
    fn ipma_association_count_exceeding_box_is_rejected() {
        #[rustfmt::skip]
        let data = [
            0, 0, 0, 0,       // version 0, flags
            0, 0, 0x03, 0xE8, // entry count = 1000
        ];
        let error = parse_property_associations(&data).expect_err("the count cannot fit");
        assert!(matches!(error, Error::InvalidBox { .. }));
    }

    #[test]
    fn ipma_association_list_exceeding_box_is_rejected() {
        #[rustfmt::skip]
        let data = [
            0, 0, 0, 0, // version 0, flags
            0, 0, 0, 1, // entry count
            0, 9,       // item ID
            200,        // association count, with no byte left for them
        ];
        let error = parse_property_associations(&data).expect_err("the list cannot fit");
        assert!(matches!(error, Error::InvalidBox { .. }));
    }

    #[test]
    fn grid_16_and_32_bit() {
        assert_eq!(
            Grid::parse(&[0, 0, 1, 3, 0x0F, 0xC0, 0x0B, 0xD0]).unwrap(),
            Grid {
                rows: 2,
                columns: 4,
                output_width: 4032,
                output_height: 3024
            }
        );
        let g = Grid::parse(&[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 2]).unwrap();
        assert_eq!((g.output_width, g.output_height), (65536, 2));
    }

    #[test]
    fn av1c_is_parsed() {
        // Main profile, level 8 (4.0), 10-bit 4:2:0, then a 2-byte config OBU.
        let c = Av1Config::parse(&[0x81, 0x08, 0x4C, 0x00, 0x0A, 0x0B]).unwrap();
        assert_eq!((c.profile, c.level_idx, c.tier, c.bit_depth), (0, 8, 0, 10));
        assert!(!c.monochrome && c.subsampling_x && c.subsampling_y);
        assert_eq!(c.config_obus, [0x0A, 0x0B]);
        // Professional profile, 12-bit monochrome, high tier.
        let c = Av1Config::parse(&[0x81, 0x40, 0xF0, 0x00]).unwrap();
        assert_eq!((c.profile, c.tier, c.bit_depth), (2, 1, 12));
        assert!(c.monochrome && c.config_obus.is_empty());
        assert!(Av1Config::parse(&[0x01, 0, 0, 0]).is_err());
        for (bit_depth, (mono, sx, sy)) in [
            (8, (false, true, true)),
            (10, (true, true, true)),
            (12, (false, false, false)),
        ] {
            let c = Av1Config::new(2, 13, bit_depth, mono, sx, sy, vec![0x0A, 1, 2]);
            assert_eq!(Av1Config::parse(&c.to_bytes()).unwrap(), c);
        }
        assert!(Av1Config::parse(&[0x81, 0]).is_err());
    }

    #[test]
    fn hvcc_rejects_bad_version() {
        assert!(matches!(
            HevcConfig::parse(&[2; 23]),
            Err(Error::InvalidBox { .. })
        ));
    }

    #[test]
    fn hvcc_drops_empty_nal_units() {
        let mut data = vec![1];
        data.extend([0; 20]);
        data.push(0x03); // lengthSizeMinusOne = 3
        data.extend([1, 0x20, 0, 2]); // one VPS array with two entries
        data.extend([0, 0]); // empty entry
        data.extend([0, 3, 0x40, 0x01, 0x0C]);
        let config = HevcConfig::parse(&data).unwrap();
        assert_eq!(config.nal_length_size, 4);
        assert_eq!(config.nal_units, [vec![0x40, 0x01, 0x0C]]);
        data[0] = 0; // the version of writers older than the standard
        assert_eq!(HevcConfig::parse(&data).unwrap(), config);
    }

    #[test]
    fn cmpd_parses_as_property_variant() {
        let data = [
            0, 0, 0, 2, // 2 components
            0, 4, // red
            0x80, 0x00, // URI-typed
            b'u', b'r', b'n', 0,
        ];
        let prop = Property::parse(FourCC(*b"cmpd"), &data).unwrap();
        assert_eq!(
            prop,
            Property::ComponentDescriptions(ComponentDescriptions {
                components: vec![
                    ComponentDescription {
                        component_type: 4,
                        uri: None,
                    },
                    ComponentDescription {
                        component_type: 0x8000,
                        uri: Some("urn".into()),
                    },
                ],
            })
        );
    }

    #[test]
    fn clli_and_mdcv_round_trip_and_reject_short() {
        let clli = ContentLightLevel::new(1000, 400);
        let bytes = clli.encode();
        assert_eq!(bytes, [0x03, 0xE8, 0x01, 0x90]);
        assert_eq!(
            Property::parse(FourCC(*b"clli"), &bytes).unwrap(),
            Property::ContentLightLevel(clli)
        );
        assert!(Property::parse(FourCC(*b"clli"), &bytes[..3]).is_err());

        let mdcv = MasteringDisplayColourVolume::new(
            [(13250, 34500), (7500, 3000), (34000, 16000)],
            (15635, 16450),
            10_000_000,
            50,
        );
        let bytes = mdcv.encode();
        assert_eq!(bytes.len(), 24);
        assert_eq!(
            Property::parse(FourCC(*b"mdcv"), &bytes).unwrap(),
            Property::MasteringDisplayColourVolume(mdcv)
        );
        assert!(Property::parse(FourCC(*b"mdcv"), &bytes[..23]).is_err());
    }

    #[test]
    fn infe_v0_and_v1_parse() {
        let v0 = [
            0, 0, 0, 0, // version=0, flags=0
            0, 7, // item_id = 7
            0, 0, // item_protection_index = 0
            b'X', b'M', b'P', 0, // name
            b'a', b'p', b'p', b'l', b'i', b'c', b'a', b't', b'i', b'o', b'n', b'/', b'r', b'd',
            b'f', b'+', b'x', b'm', b'l', 0, // content_type
            0, // content_encoding
        ];
        let info = parse_item_info_entry(&v0).unwrap();
        assert_eq!(info.id, 7);
        assert_eq!(info.item_type, FourCC(*b"mime"));
        assert_eq!(info.content_type.as_deref(), Some("application/rdf+xml"));

        let v1 = [
            1, 0, 0, 1, // version=1, flags=1 (hidden)
            0, 9, // item_id = 9
            0, 0, // protection
            b'E', b'x', b'i', b'f', 0, // name
            0, // content_type
            0, // content_encoding
            b'f', b'd', b'e', b'l', // v1 extension_type
        ];
        let info1 = parse_item_info_entry(&v1).unwrap();
        assert_eq!(info1.id, 9);
        assert_eq!(info1.item_type, FourCC(*b"Exif"));
        assert!(info1.hidden);
    }

    #[test]
    fn iloc_bounds_and_v2_construction_method_item() {
        // Version 3 is invalid.
        assert!(parse_item_locations(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());

        // Exact item count boundary for v0, v1, v2 with base_offset_size = 4.
        for (version, header_size) in [(0u8, 10usize), (1, 12), (2, 14)] {
            let mut buf = vec![version, 0, 0, 0, 0, 0x40]; // base_offset_size = 4
            let count = 2u32;
            if version < 2 {
                buf.extend_from_slice(&(count as u16).to_be_bytes());
            } else {
                buf.extend_from_slice(&count.to_be_bytes());
            }
            // Leave only enough bytes for 1 item header + (header_size - 1).
            buf.resize(buf.len() + header_size * 2 - 1, 0);
            assert!(
                matches!(
                    parse_item_locations(&buf),
                    Err(Error::InvalidBox {
                        reason: "item count exceeds box size",
                        ..
                    })
                ),
                "v{version} count overflow"
            );
        }

        // extent_count exceeding remaining bytes / extent_size (offset=4, length=4 -> 8).
        let mut bad_ext = vec![
            0, 0, 0, 0, // v0
            0x44, 0x00, // offset=4, length=4, base=0, index=0
            0, 1, // 1 item
            0, 1, // item_id = 1
            0, 0, // data_ref_index = 0
            0, 2, // extent_count = 2 (needs 16 bytes)
        ];
        bad_ext.extend_from_slice(&[0; 8]);
        assert!(matches!(
            parse_item_locations(&bad_ext),
            Err(Error::InvalidBox {
                reason: "extent count exceeds box size",
                ..
            })
        ));

        // extent_size == 0 rejects extent_count > 1.
        let zero_ext = [
            0, 0, 0, 0, 0, 0, // all sizes 0
            0, 1, // 1 item
            0, 1, // id = 1
            0, 0, // data_ref_index = 0
            0, 2, // extent_count = 2
        ];
        assert!(parse_item_locations(&zero_ext).is_err());

        // Valid v2 with 4-byte item_id and construction_method = 2 (Item).
        let v2 = [
            2, 0, 0, 0, // v2
            0x44, 0x04, // offset=4, length=4, base=0, index=4
            0, 0, 0, 1, // count = 1
            0, 0, 0, 42, // item_id = 42
            0, 2, // construction_method = Item
            0, 0, // data_ref_index = 0
            0, 1, // extent_count = 1
            0, 0, 0, 1, // extent_index = 1
            0, 0, 0, 10, // extent_offset = 10
            0, 0, 0, 20, // extent_length = 20
        ];
        let locs = parse_item_locations(&v2).unwrap();
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].id, 42);
        assert_eq!(locs[0].construction_method, ConstructionMethod::Item);
        assert_eq!(
            locs[0].extents,
            vec![Extent {
                index: 1,
                offset: 10,
                length: 20,
            }]
        );
    }

    #[test]
    fn iref_and_ipma_enforce_count_bounds_and_parse_16bit_indices() {
        let box_bytes = |kind: &[u8; 4], content: &[u8]| {
            let mut out = (content.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(content);
            out
        };
        // iref v0 (id_size = 2): claims 3 refs with 4 bytes left.
        let mut iref0 = vec![0, 0, 0, 0];
        iref0.extend_from_slice(&box_bytes(b"dimg", &[0, 1, 0, 3, 0, 2, 0, 3]));
        assert!(parse_item_references(&iref0).is_err());
        // iref v1 (id_size = 4): claims 2 refs with 4 bytes left.
        let mut iref1 = vec![1, 0, 0, 0];
        iref1.extend_from_slice(&box_bytes(b"dimg", &[0, 0, 0, 1, 0, 2, 0, 0, 0, 2]));
        assert!(parse_item_references(&iref1).is_err());

        // ipma v0 (entry_size = 3): claims 2 entries with 5 bytes left.
        assert!(parse_property_associations(&[0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0, 0, 2]).is_err());
        // ipma v1 (entry_size = 5): claims 2 entries with 9 bytes left.
        assert!(
            parse_property_associations(&[1, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 2])
                .is_err()
        );
        // ipma flags = 0 (assoc_size = 1): claims 2 assocs with 1 byte left.
        assert!(parse_property_associations(&[0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 2, 1]).is_err());
        // ipma flags = 1 (assoc_size = 2): claims 2 assocs with 2 bytes left.
        assert!(
            parse_property_associations(&[1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 2, 0, 1]).is_err()
        );

        // Valid ipma v1 with flags = 1 (16-bit property indices).
        let valid = [
            1, 0, 0, 1, // v1, flags = 1
            0, 0, 0, 1, // 1 item
            0, 0, 0, 7, // item_id = 7
            2, // 2 associations
            0x81, 0x23, // essential = true, index = 0x123
            0x01, 0x23, // essential = false, index = 0x123
        ];
        let parsed = parse_property_associations(&valid).unwrap();
        assert_eq!(
            parsed,
            vec![(
                7,
                vec![
                    PropertyAssociation {
                        index: 0x123,
                        essential: true,
                    },
                    PropertyAssociation {
                        index: 0x123,
                        essential: false,
                    },
                ],
            )]
        );
    }

    #[test]
    fn lhvc_layer_nal_units_parses_and_rejects_short() {
        let lhvc = [
            1, 0, 0, 0, 3, // header (5 bytes)
            1, // 1 array
            0x20, 0, 2, // 2 entries
            0, 0, // empty dropped
            0, 3, 0x40, 0x01, 0x0C,
        ];
        assert_eq!(
            layer_nal_units(&lhvc).unwrap(),
            vec![vec![0x40, 0x01, 0x0C]]
        );
        assert!(layer_nal_units(&lhvc[..4]).is_err());
        assert!(layer_nal_units(&lhvc[..lhvc.len() - 1]).is_err());
    }

    #[test]
    fn cmpd_and_uncc_bounds_and_flags() {
        // cmpd count > 256 rejected.
        assert!(ComponentDescriptions::parse(&257u32.to_be_bytes()).is_err());

        let make_uncc = |bit_depth_minus_1: u8,
                         format: u8,
                         align: u8,
                         sampling: u8,
                         interleave: u8,
                         flags: u8| {
            let mut b = vec![0, 0, 0, 0]; // v0
            b.extend_from_slice(b"rgb3");
            b.extend_from_slice(&1u32.to_be_bytes()); // count = 1
            b.extend_from_slice(&0u16.to_be_bytes()); // index = 0
            b.extend_from_slice(&[bit_depth_minus_1, format, align]);
            b.extend_from_slice(&[sampling, interleave, 0, flags]);
            b.extend_from_slice(&0u32.to_be_bytes()); // pixel_size
            b.extend_from_slice(&0u32.to_be_bytes()); // row_align_size
            b.extend_from_slice(&0u32.to_be_bytes()); // tile_align_size
            b.extend_from_slice(&0u32.to_be_bytes()); // columns - 1
            b.extend_from_slice(&0u32.to_be_bytes()); // rows - 1
            b
        };
        let mut too_many = vec![0, 0, 0, 0];
        too_many.extend_from_slice(b"rgb3");
        too_many.extend_from_slice(&257u32.to_be_bytes());
        assert!(UncompressedConfig::parse(&too_many).is_err());
        assert!(UncompressedConfig::parse(&make_uncc(7, 4, 0, 0, 0, 0)).is_err());
        assert!(UncompressedConfig::parse(&make_uncc(15, 0, 1, 0, 0, 0)).is_err());
        assert!(UncompressedConfig::parse(&make_uncc(15, 0, 2, 0, 0, 0)).is_ok());
        assert!(UncompressedConfig::parse(&make_uncc(7, 0, 0, 4, 0, 0)).is_err());
        assert!(UncompressedConfig::parse(&make_uncc(7, 0, 0, 0, 6, 0)).is_err());

        for (flags, expected) in [
            (0x00, (false, false, false, false, false)),
            (0x80, (true, false, false, false, false)),
            (0x40, (false, true, false, false, false)),
            (0x20, (false, false, true, false, false)),
            (0x10, (false, false, false, true, false)),
            (0x08, (false, false, false, false, true)),
        ] {
            let cfg = UncompressedConfig::parse(&make_uncc(7, 0, 0, 0, 0, flags)).unwrap();
            assert_eq!(
                (
                    cfg.components_little_endian,
                    cfg.block_pad_lsb,
                    cfg.block_little_endian,
                    cfg.block_reversed,
                    cfg.pad_unknown,
                ),
                expected,
                "flags {flags:#x}"
            );
        }
    }

    #[test]
    fn ipco_tolerates_descriptive_errors_only_and_keeps_auxc_subtypes() {
        let bx = |kind: &[u8; 4], content: &[u8]| {
            let mut out = (content.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(content);
            out
        };
        assert_eq!(
            Property::parse(FourCC(*b"pixi"), &[0, 0, 0, 0, 3, 8, 8, 8]).unwrap(),
            Property::PixelInfo(vec![8, 8, 8])
        );
        assert_eq!(
            Property::parse(FourCC(*b"colr"), b"nclx\x00\x01\x00\x0d\x00\x06\x80").unwrap(),
            Property::Color(ColorInfo::Nclx {
                primaries: 1,
                transfer: 13,
                matrix: 6,
                full_range: true,
            })
        );
        assert_eq!(
            Property::parse(FourCC(*b"colr"), b"nclx\x00\x01\x00\x0d\x00\x06\x00").unwrap(),
            Property::Color(ColorInfo::Nclx {
                primaries: 1,
                transfer: 13,
                matrix: 6,
                full_range: false,
            })
        );

        let mut ipco = Vec::new();
        ipco.extend_from_slice(&bx(b"clli", &[0, 1])); // malformed descriptive
        ipco.extend_from_slice(&bx(b"mdcv", &[0, 1])); // malformed descriptive
        ipco.extend_from_slice(&bx(b"pixi", &[0, 0, 0, 0, 3, 8])); // malformed descriptive
        ipco.extend_from_slice(&bx(b"auxC", b"\0\0\0\0urn:test\0\xAA\xBB"));
        let parsed = parse_property_container_with_aux_subtypes(&ipco).unwrap();
        assert!(parsed.malformed.is_empty());
        assert_eq!(
            parsed.auxiliary_subtypes,
            vec![None, None, None, Some(vec![0xAA, 0xBB])]
        );
        assert!(parse_property_container(&ipco).is_ok());

        // Malformed non-descriptive property is recorded and rejected by parse_property_container.
        let bad_hvcc = bx(b"hvcC", &[2; 23]);
        let parsed_bad = parse_property_container_with_aux_subtypes(&bad_hvcc).unwrap();
        assert_eq!(parsed_bad.malformed.len(), 1);
        assert!(parse_property_container(&bad_hvcc).is_err());
    }
}
