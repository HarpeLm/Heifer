//! Decoding from a reader (`Read + Seek`) instead of a byte slice.
//!
//! Only the `ftyp` and `meta` boxes and the data of the items a call needs are read: the
//! primary image, its grid tiles and other inputs, its auxiliary planes and its metadata.
//! Thumbnails, other images and any unused bytes are skipped by seeking, so the caller does not
//! have to hold the whole file in memory. The needed item data are gathered into one buffer
//! and decoded by the same code as [`decode_with_options`](crate::decode_with_options), so the
//! output is identical.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};

use heifer_isobmff::boxes::{ConstructionMethod, ItemReference, Property};
use heifer_isobmff::{HeifFile, ItemId};

use crate::{
    APPLE_GAIN_MAP, DecodeControl, Error, GainMap, Image, ImageInfo, MAX_DEPTH, Metadata, Options,
    PreviewOptions, Region, decode_item_controlled, decode_region_item,
    decode_srgb_item_controlled, grid_region_plan, hdr::read_gain_map_from_file,
    metadata::item_metadata, preview::decode_preview_from_file_controlled,
};

/// Largest `meta` box accepted, which is read whole: real files keep it far below.
const MAX_META: u64 = 64 << 20;

/// Most top-level boxes walked before giving up.
const MAX_TOP_LEVEL_BOXES: usize = 4096;

/// Errors of the reader-based API: reading failed, or the file could not be decoded.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReadError {
    /// The reader returned an error, or ended before the data a box or item declares.
    #[error("read: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a decodable HEIF file.
    #[error(transparent)]
    Heif(#[from] Error),
}

/// Like [`decode`](crate::decode), reading the file from `reader` (see the module
/// documentation).
pub fn decode_reader<R: Read + Seek>(reader: R) -> Result<Image, ReadError> {
    decode_reader_with_options(reader, &Options::default())
}

/// Like [`decode_with_options`](crate::decode_with_options), reading the file from `reader`.
pub fn decode_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image, ReadError> {
    let loaded = Loaded::read(reader, Need::PrimaryImage)?;
    let file = loaded.file()?;
    Ok(decode_item_controlled(
        &file,
        file.primary_id,
        0,
        options,
        None,
    )?)
}

/// Like [`decode_with_control`](crate::decode_with_control), reading the file from `reader`.
pub fn decode_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, Some(control))?;
    let file = loaded.file()?;
    Ok(decode_item_controlled(
        &file,
        file.primary_id,
        0,
        options,
        Some(control),
    )?)
}

/// Like [`decode_rgba8`](crate::decode_rgba8), reading the file from `reader`.
pub fn decode_reader_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    let loaded = Loaded::read(reader, Need::PrimaryImage)?;
    let file = loaded.file()?;
    Ok(decode_item_controlled(
        &file,
        file.primary_id,
        0,
        options,
        None,
    )?)
}

/// Like [`decode_rgba8_with_control`](crate::decode_rgba8_with_control), reading from `reader`.
pub fn decode_reader_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, Some(control))?;
    let file = loaded.file()?;
    Ok(decode_item_controlled(
        &file,
        file.primary_id,
        0,
        options,
        Some(control),
    )?)
}

/// Like [`decode_srgb_rgba8`](crate::decode_srgb_rgba8), reading only the container and primary
/// image items from `reader` and converting the result to sRGB (honouring
/// [`Options::fallback_to_coded_color`]).
pub fn decode_reader_srgb_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    let loaded = Loaded::read(reader, Need::PrimaryImage)?;
    let file = loaded.file()?;
    Ok(decode_srgb_item_controlled(
        &file,
        file.primary_id,
        None,
        options,
        None,
    )?)
}

/// Like [`decode_srgb_with_control`](crate::decode_srgb_with_control), reading from `reader`.
pub fn decode_reader_srgb_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, Some(control))?;
    let file = loaded.file()?;
    Ok(decode_srgb_item_controlled(
        &file,
        file.primary_id,
        None,
        options,
        Some(control),
    )?)
}

/// Like [`decode_srgb_rgba8_with_control`](crate::decode_srgb_rgba8_with_control), reading from `reader`.
pub fn decode_reader_srgb_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, Some(control))?;
    let file = loaded.file()?;
    Ok(decode_srgb_item_controlled(
        &file,
        file.primary_id,
        None,
        options,
        Some(control),
    )?)
}

/// Like [`decode_region`](crate::decode_region), reading only the container and intersecting grid
/// tiles from `reader`.
pub fn decode_reader_region<R: Read + Seek>(reader: R, region: Region) -> Result<Image, ReadError> {
    decode_reader_region_with_options(reader, region, &Options::default())
}

/// Like [`decode_region_with_options`](crate::decode_region_with_options), reading only the
/// container and intersecting grid tiles from `reader`.
pub fn decode_reader_region_with_options<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image, ReadError> {
    let loaded = Loaded::read(reader, Need::Region(region))?;
    let file = loaded.file()?;
    Ok(decode_region_item(
        &file,
        file.primary_id,
        region,
        options,
        None,
    )?)
}

/// Like [`decode_region_with_control`](crate::decode_region_with_control), reading only the
/// container and intersecting grid tiles from `reader`.
pub fn decode_reader_region_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::Region(region), Some(control))?;
    let file = loaded.file()?;
    Ok(decode_region_item(
        &file,
        file.primary_id,
        region,
        options,
        Some(control),
    )?)
}

/// Like [`decode_region_rgba8`](crate::decode_region_rgba8), reading only the container and
/// intersecting grid tiles from `reader`.
pub fn decode_reader_region_rgba8<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    let loaded = Loaded::read(reader, Need::Region(region))?;
    let file = loaded.file()?;
    Ok(decode_region_item(
        &file,
        file.primary_id,
        region,
        options,
        None,
    )?)
}

/// Like [`decode_region_rgba8_with_control`](crate::decode_region_rgba8_with_control), reading
/// only the container and intersecting grid tiles from `reader`.
pub fn decode_reader_region_rgba8_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::Region(region), Some(control))?;
    let file = loaded.file()?;
    Ok(decode_region_item(
        &file,
        file.primary_id,
        region,
        options,
        Some(control),
    )?)
}

/// Like [`decode_region_srgb`](crate::decode_region_srgb), reading only the container and
/// intersecting grid tiles from `reader`.
pub fn decode_reader_region_srgb<R: Read + Seek>(
    reader: R,
    region: Region,
) -> Result<Image, ReadError> {
    decode_reader_region_srgb_with_options(reader, region, &Options::default())
}

/// Like [`decode_reader_region_srgb_with_options`](crate::decode_region_srgb_with_options),
/// reading only the container and intersecting grid tiles from `reader`.
pub fn decode_reader_region_srgb_with_options<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image, ReadError> {
    let loaded = Loaded::read(reader, Need::Region(region))?;
    let file = loaded.file()?;
    Ok(decode_srgb_item_controlled(
        &file,
        file.primary_id,
        Some(region),
        options,
        None,
    )?)
}

/// Like [`decode_region_srgb_rgba8`](crate::decode_region_srgb_rgba8), reading only the container
/// and intersecting grid tiles from `reader`.
pub fn decode_reader_region_srgb_rgba8<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    let loaded = Loaded::read(reader, Need::Region(region))?;
    let file = loaded.file()?;
    Ok(decode_srgb_item_controlled(
        &file,
        file.primary_id,
        Some(region),
        options,
        None,
    )?)
}

/// Like [`decode_region_srgb_rgba8_with_control`](crate::decode_region_srgb_rgba8_with_control),
/// reading only the container and intersecting grid tiles from `reader`.
pub fn decode_reader_region_srgb_rgba8_with_control<R: Read + Seek>(
    reader: R,
    region: Region,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::Region(region), Some(control))?;
    let file = loaded.file()?;
    Ok(decode_srgb_item_controlled(
        &file,
        file.primary_id,
        Some(region),
        options,
        Some(control),
    )?)
}

/// Like [`decode_preview_rgba8`](crate::decode_preview_rgba8), reading only the container and
/// primary image items from `reader`.
pub fn decode_reader_preview_rgba8<R: Read + Seek>(
    reader: R,
    options: &PreviewOptions,
) -> Result<Image<u8>, ReadError> {
    let loaded = Loaded::read(reader, Need::PrimaryImage)?;
    let file = loaded.file()?;
    Ok(decode_preview_from_file_controlled(
        &file,
        file.primary_id,
        options,
        None,
    )?)
}

/// Like [`decode_reader_preview_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_reader_preview_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &PreviewOptions,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, Some(control))?;
    let file = loaded.file()?;
    Ok(decode_preview_from_file_controlled(
        &file,
        file.primary_id,
        options,
        Some(control),
    )?)
}

/// Like [`read_metadata`](crate::read_metadata), reading only the container and the metadata
/// items from `reader`.
pub fn read_metadata_reader<R: Read + Seek>(reader: R) -> Result<Metadata, ReadError> {
    let loaded = Loaded::read(reader, Need::Metadata)?;
    let file = loaded.file()?;
    Ok(item_metadata(&file, file.primary_id)?)
}

/// Like [`read_gain_map_with_options`](crate::read_gain_map_with_options), reading only the
/// container, HDR gain map item (`tmap` or Apple `hdrgainmap`), and its metadata from `reader`,
/// without reading the primary image bitstream.
pub fn read_gain_map_reader<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Option<GainMap>, ReadError> {
    let loaded = Loaded::read(reader, Need::GainMap)?;
    let file = loaded.file()?;
    Ok(read_gain_map_from_file(&file, options)?)
}

/// Like [`read_info`](crate::read_info), reading only the container headers and small
/// derived-item descriptors from `reader`, without reading image bitstreams or thumbnails.
pub fn read_info_reader<R: Read + Seek>(reader: R) -> Result<ImageInfo, ReadError> {
    read_info_reader_inner(reader, false)
}

/// Like [`read_info_reader`], requiring a primary still image item and skipping `moov`.
#[cfg(feature = "image")]
pub(crate) fn read_still_info_reader<R: Read + Seek>(reader: R) -> Result<ImageInfo, ReadError> {
    read_info_reader_inner(reader, true)
}

fn read_info_reader_inner<R: Read + Seek>(
    mut reader: R,
    require_primary: bool,
) -> Result<ImageInfo, ReadError> {
    let end = reader.seek(SeekFrom::End(0))?;
    let head = top_level_boxes(&mut reader, end, !require_primary)?;
    let plan = match HeifFile::parse(&head) {
        Ok(file) => plan_reads(&file, Need::Info)?,
        Err(parse_err) if !require_primary => match crate::read_sequence_only_info(&head) {
            Ok(Some(info)) => return Ok(info),
            Ok(None) => return Err(Error::from(parse_err).into()),
            Err(err) => return Err(err.into()),
        },
        Err(parse_err) => return Err(Error::from(parse_err).into()),
    };
    let loaded = Loaded::from_plan(&mut reader, end, head, &plan, None)?;
    let loaded_file = loaded.file()?;
    let mut info = crate::item_info(&loaded_file, loaded_file.primary_id)?;
    if !require_primary {
        let has_sequence = crate::sequence::has_sequence_track(&loaded.buffer);
        info.has_sequence = has_sequence;
        info.kind = crate::classify_file_kind(info.major_brand, has_sequence);
    }
    Ok(info)
}

fn plan_reads(
    file: &HeifFile<'_>,
    need: Need,
) -> Result<Vec<(ItemId, Vec<heifer_isobmff::boxes::Extent>)>, Error> {
    let wanted = wanted_items(file, need);
    plan_reads_for_items(file, &wanted)
}

fn plan_reads_for_items(
    file: &HeifFile<'_>,
    wanted: &[ItemId],
) -> Result<Vec<(ItemId, Vec<heifer_isobmff::boxes::Extent>)>, Error> {
    let mut plan = Vec::new();
    for &id in wanted {
        let item = file.item(id)?;
        let Some(loc) = &item.location else { continue };
        if loc.construction_method == ConstructionMethod::File {
            plan.push((id, loc.extents.clone()));
        }
    }
    Ok(plan)
}

/// Which items a call reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    /// The primary image, its inputs, auxiliary planes and metadata.
    PrimaryImage,
    /// A cropped region of the primary image (intersecting grid tiles only, when applicable).
    Region(Region),
    /// The metadata items of the primary image only.
    Metadata,
    /// Small derived-item descriptors (`grid`, `iovl`) needed for container info only.
    Info,
    /// The HDR gain map item (`tmap` or Apple `hdrgainmap`) and its metadata only.
    GainMap,
}

/// The `ftyp` and `meta` boxes, followed by an `mdat` box holding the needed item data, and
/// where each needed item's extents now are.
struct Loaded {
    buffer: Vec<u8>,
    /// New extents of the items read from the file; other file-stored items are dropped.
    locations: HashMap<ItemId, Vec<heifer_isobmff::boxes::Extent>>,
}

impl Loaded {
    fn read<R: Read + Seek>(reader: R, need: Need) -> Result<Self, ReadError> {
        Self::read_controlled(reader, need, None)
    }

    fn read_controlled<R: Read + Seek>(
        mut reader: R,
        need: Need,
        control: Option<&DecodeControl>,
    ) -> Result<Self, ReadError> {
        if let Some(c) = control {
            c.check()?;
        }
        let end = reader.seek(SeekFrom::End(0))?;
        let head = top_level_boxes(&mut reader, end, false)?;

        // `grid` descriptors live in `mdat` (not `meta`), so for `Need::Region` on a grid we
        // read only the tiny `Need::Info` descriptor first to find intersecting tiles cleanly.
        let plan = if let Need::Region(region) = need {
            let is_grid = {
                let head_file = HeifFile::parse(&head).map_err(Error::from)?;
                head_file
                    .item(head_file.primary_id)
                    .is_ok_and(|it| it.item_type.0 == *b"grid")
            };
            if is_grid {
                let info_plan = {
                    let head_file = HeifFile::parse(&head).map_err(Error::from)?;
                    plan_reads(&head_file, Need::Info)?
                };
                let info_loaded =
                    Self::from_plan(&mut reader, end, head.clone(), &info_plan, control)?;
                let wanted = {
                    let info_file = info_loaded.file()?;
                    wanted_items(&info_file, Need::Region(region))
                };
                let head_file = HeifFile::parse(&head).map_err(Error::from)?;
                plan_reads_for_items(&head_file, &wanted)?
            } else {
                let head_file = HeifFile::parse(&head).map_err(Error::from)?;
                plan_reads(&head_file, need)?
            }
        } else {
            let file = HeifFile::parse(&head).map_err(Error::from)?;
            plan_reads(&file, need)?
        };
        Self::from_plan(&mut reader, end, head, &plan, control)
    }

    fn from_plan<R: Read + Seek>(
        reader: &mut R,
        end: u64,
        head: Vec<u8>,
        plan: &[(ItemId, Vec<heifer_isobmff::boxes::Extent>)],
        control: Option<&DecodeControl>,
    ) -> Result<Self, ReadError> {
        if plan.is_empty() {
            return Ok(Self {
                buffer: head,
                locations: HashMap::new(),
            });
        }

        // Read their extents, in file order, into the data of an `mdat` box.
        let mut data = Vec::new();
        let mut moved = HashMap::new();
        for (id, src_extents) in plan {
            if let Some(c) = control {
                c.check()?;
            }
            let mut extents = Vec::with_capacity(src_extents.len());
            for e in src_extents {
                let length = if e.length == 0 {
                    end.checked_sub(e.offset).ok_or(Error::Invalid(
                        "item extent starts past the end of the file",
                    ))?
                } else {
                    e.length
                };
                if e.offset.checked_add(length).is_none_or(|stop| stop > end) {
                    return Err(Error::Invalid("item extent runs past the end of the file").into());
                }
                // Extents may overlap, so a few bytes of `iloc` could ask for the file many times
                // over: same budget as `HeifFile::item_data`.
                if (data.len() as u64).saturating_add(length) > end.saturating_mul(2) {
                    return Err(
                        Error::Invalid("item extents add up to more than twice the file").into(),
                    );
                }
                let at = data.len() as u64;
                reader.seek(SeekFrom::Start(e.offset))?;
                let length_usize =
                    usize::try_from(length).map_err(|_| Error::Invalid("item extent too large"))?;
                data.resize(data.len() + length_usize, 0);
                reader.read_exact(&mut data[at as usize..])?;
                extents.push(heifer_isobmff::boxes::Extent {
                    offset: at,
                    length,
                    index: e.index,
                });
            }
            moved.insert(*id, extents);
        }

        // `mdat` header: 16 bytes with a 64-bit size, so any data size fits.
        let base = head.len() as u64 + 16;
        let mut buffer = head;
        buffer.extend_from_slice(&1u32.to_be_bytes());
        buffer.extend_from_slice(b"mdat");
        buffer.extend_from_slice(&(16 + data.len() as u64).to_be_bytes());
        buffer.extend_from_slice(&data);
        for extents in moved.values_mut() {
            for e in extents {
                e.offset += base;
            }
        }
        Ok(Self {
            buffer,
            locations: moved,
        })
    }

    /// The container, with the needed items pointing into the buffer and the other
    /// file-stored items without data.
    fn file(&self) -> Result<HeifFile<'_>, Error> {
        let mut file = HeifFile::parse(&self.buffer)?;
        for item in &mut file.items {
            let Some(loc) = &mut item.location else {
                continue;
            };
            if loc.construction_method != ConstructionMethod::File {
                continue;
            }
            match self.locations.get(&item.id) {
                Some(extents) => loc.extents = extents.clone(),
                None => item.location = None,
            }
        }
        Ok(file)
    }
}

/// The `ftyp` and `meta` (and optionally `moov`) boxes of the file, read whole; every other
/// top-level box is skipped.
fn top_level_boxes<R: Read + Seek>(
    reader: &mut R,
    end: u64,
    include_moov: bool,
) -> Result<Vec<u8>, ReadError> {
    let mut head = Vec::new();
    let mut at = 0u64;
    for _ in 0..MAX_TOP_LEVEL_BOXES {
        if at >= end {
            break;
        }
        reader.seek(SeekFrom::Start(at))?;
        let mut header = [0u8; 16];
        let available = (end - at).min(16) as usize;
        reader.read_exact(&mut header[..available.min(8)])?;
        if available < 8 {
            break;
        }
        let size32 = u32::from_be_bytes(header[..4].try_into().expect("4 bytes"));
        let kind = [header[4], header[5], header[6], header[7]];
        let size = match size32 {
            0 => end - at,
            1 => {
                if available < 16 {
                    return Err(Error::Invalid("truncated box header").into());
                }
                reader.read_exact(&mut header[8..16])?;
                u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"))
            }
            n => u64::from(n),
        };
        if size < 8 || at.checked_add(size).is_none_or(|stop| stop > end) {
            return Err(Error::Invalid("top-level box size out of range").into());
        }
        if &kind == b"ftyp" || &kind == b"meta" || (include_moov && &kind == b"moov") {
            if size > MAX_META {
                return Err(Error::Invalid("meta box too large").into());
            }
            reader.seek(SeekFrom::Start(at))?;
            let start = head.len();
            head.resize(start + size as usize, 0);
            reader.read_exact(&mut head[start..])?;
        }
        at += size;
    }
    Ok(head)
}

/// The items a call needs: for an image, the primary item and, transitively, its derived
/// image inputs (`dimg`) and its auxiliary planes (`auxl`); for metadata, the items describing
/// the primary image (`cdsc`). All include the items whose data those are built from (`iloc`).
fn wanted_items(file: &HeifFile<'_>, need: Need) -> Vec<ItemId> {
    let primary = file.primary_id;
    // A set, not `Vec::contains`: thousands of items made this quadratic.
    let mut wanted = HashSet::new();
    let mut links = Links::new();
    for reference in &file.references {
        links.entry(reference.from).or_default().push(reference);
    }
    match need {
        // Only the descriptors of derived images: no pixel data.
        Need::Info => {
            add_image_items(file, &links, primary, true, &mut wanted);
            wanted.retain(|&id| {
                file.item(id)
                    .is_ok_and(|item| matches!(&item.item_type.0, b"grid" | b"iovl"))
            });
        }
        Need::GainMap => add_gain_map_items(file, &links, &mut wanted),
        Need::Metadata => add_metadata_items(file, primary, &mut wanted),
        Need::PrimaryImage => {
            add_image_items(file, &links, primary, true, &mut wanted);
            add_metadata_items(file, primary, &mut wanted);
        }
        Need::Region(region) => {
            if let Ok(Some(plan)) = grid_region_plan(file, primary, region) {
                wanted.insert(primary);
                wanted.extend(plan.tile_ids);
            } else {
                add_image_items(file, &links, primary, true, &mut wanted);
            }
            add_metadata_items(file, primary, &mut wanted);
        }
    }
    let mut pending: Vec<ItemId> = wanted.iter().copied().collect();
    while let Some(id) = pending.pop() {
        for source in linked(&links, id, &[b"iloc"]) {
            if wanted.insert(source) {
                pending.push(source);
            }
        }
    }
    let mut wanted: Vec<ItemId> = wanted.into_iter().collect();
    wanted.sort_unstable();
    wanted
}

/// The metadata items of an image. A grid's metadata can describe its first tile instead.
fn add_metadata_items(file: &HeifFile<'_>, image: ItemId, wanted: &mut HashSet<ItemId>) {
    wanted.extend(file.referencing_items(image, b"cdsc"));
    if let Some(&first) = file.referenced_items(image, b"dimg").first() {
        wanted.extend(file.referencing_items(first, b"cdsc"));
    }
}

/// The references of a file, by the item they start from.
type Links<'a> = HashMap<ItemId, Vec<&'a ItemReference>>;

/// Items that `from` refers to with one of the given reference types.
fn linked<'a>(
    links: &'a Links<'_>,
    from: ItemId,
    types: &'a [&[u8; 4]],
) -> impl Iterator<Item = ItemId> + 'a {
    let references = links.get(&from).into_iter().flatten();
    references
        .filter(|r| types.contains(&&r.ref_type.0))
        .flat_map(|r| r.to.iter().copied())
}

/// An image and, transitively, its inputs (`dimg`, `pred`) and with `planes` its auxiliary ones.
fn add_image_items(
    file: &HeifFile<'_>,
    links: &Links<'_>,
    root: ItemId,
    planes: bool,
    wanted: &mut HashSet<ItemId>,
) {
    let mut pending = vec![root];
    // Planes refer to their image, so each pass reads all references. Deeper ones do not decode.
    for _ in 0..=MAX_DEPTH + 1 {
        while let Some(id) = pending.pop() {
            if wanted.insert(id) {
                pending.extend(linked(links, id, &[b"dimg", b"pred"]));
            }
        }
        if planes {
            let auxiliary = file.references.iter().filter(|r| {
                r.ref_type.0 == *b"auxl"
                    && !wanted.contains(&r.from)
                    && r.to.iter().any(|id| wanted.contains(id))
            });
            pending.extend(auxiliary.map(|r| r.from));
        }
    }
}

/// Items needed for `read_gain_map_reader`: the ISO 21496-1 `tmap` item and its gain-map image
/// (without the primary base image), or the Apple `hdrgainmap` auxiliary item plus its XMP and
/// the primary image's EXIF metadata.
fn add_gain_map_items(file: &HeifFile<'_>, links: &Links<'_>, wanted: &mut HashSet<ItemId>) {
    let primary = file.primary_id;

    // ISO 21496-1 `tmap` item (preferred when present).
    let tone_map = file
        .items
        .iter()
        .filter(|item| item.item_type.0 == *b"tmap")
        .find(|item| file.referenced_items(item.id, b"dimg").first() == Some(&primary))
        .or_else(|| file.items.iter().find(|item| item.item_type.0 == *b"tmap"));
    if let Some(tone_map) = tone_map {
        wanted.insert(tone_map.id);
        if let [_, map] = file.referenced_items(tone_map.id, b"dimg") {
            add_image_items(file, links, *map, false, wanted);
        }
    }

    // Apple `urn:com:apple:photo:2020:aux:hdrgainmap` auxiliary item + its XMP + primary EXIF.
    for aux in file.referencing_items(primary, b"auxl") {
        let is_gain_map = file.item_properties(aux).ok().is_some_and(|mut props| {
            props.any(|p| matches!(p, Property::AuxiliaryType(t) if t == APPLE_GAIN_MAP))
        });
        if is_gain_map {
            add_image_items(file, links, aux, false, wanted);
            add_metadata_items(file, aux, wanted);
            add_metadata_items(file, primary, wanted);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_isobmff::boxes::HevcConfig;
    use heifer_isobmff::writer::{HeifWriter, ImageSpec};

    fn tile(writer: &mut HeifWriter) -> ItemId {
        let config = HevcConfig::new(1, 90, 1, 8, Vec::new());
        writer.add_image(&ImageSpec::new(8, 8, config, &[vec![1; 9]]))
    }

    /// Found by review: metadata built from other items (`iloc` references), and the XMP of a
    /// gain map grid attached to its first tile, were not read.
    #[test]
    fn wanted_items_include_indirect_ones() {
        let mut writer = HeifWriter::new();
        let image = tile(&mut writer);
        let xmp = writer.add_xmp(image, b"xmp");
        let (part, inner) = (tile(&mut writer), tile(&mut writer));
        writer.add_reference(*b"iloc", xmp, &[part]);
        writer.add_reference(*b"iloc", part, &[inner]);
        let map_tile = tile(&mut writer);
        let map_xmp = writer.add_xmp(map_tile, b"HDRGainMapVersion");
        let map = writer.add_grid(1, 1, 8, 8, &[map_tile], None, Some(APPLE_GAIN_MAP));
        writer.add_reference(*b"auxl", map, &[image]);
        writer.set_primary(image);
        let data = writer.finish();
        let file = HeifFile::parse(&data).unwrap();
        for need in [Need::Metadata, Need::PrimaryImage, Need::GainMap] {
            let wanted = wanted_items(&file, need);
            assert!([xmp, part, inner].iter().all(|id| wanted.contains(id)));
        }
        assert!(wanted_items(&file, Need::GainMap).contains(&map_xmp));
    }

    /// Found by review: looking up each item in a list made many items quadratic.
    #[test]
    fn many_items_are_fast() {
        let mut writer = HeifWriter::new();
        let image = tile(&mut writer);
        for _ in 0..150_000 {
            writer.add_exif(image, b"MM");
        }
        writer.set_primary(image);
        let data = writer.finish();
        let start = std::time::Instant::now();
        let loaded = Loaded::read(std::io::Cursor::new(&data), Need::Metadata).unwrap();
        assert!(loaded.file().is_ok());
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }
}
