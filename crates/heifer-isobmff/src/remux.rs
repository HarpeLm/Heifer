//! Lossless metadata remuxing for ISOBMFF containers (`.heic`, `.avif`, `.heics`, `.avis`).
//!
//! Rewrites `meta` (`iinf`, `iloc`, `iref`) and scrubs removed metadata payload bytes from `mdat` /
//! `idat` while keeping all coded image bitstreams, derived-image graphs, colour boxes (`colr`,
//! `clli`, `mdcv`), and sequence tracks intact without re-encoding pixels.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::boxes::ConstructionMethod;
use crate::file::image_meta;
use crate::track::parse_tracks;
use crate::writer::{full_box, make_box};
use crate::{BoxIter, Error, FourCC, HeifFile, ItemId};

/// How one kind of metadata attached to an image item should be handled during [`remux_metadata`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetadataAction<'a> {
    /// Leave existing metadata items of this kind untouched.
    #[default]
    Keep,
    /// Remove existing metadata items of this kind and write the replacement payload.
    ///
    /// For EXIF items (`Exif`), `payload` must start with the 4-byte `exif_tiff_header_offset`
    /// (typically `[0, 0, 0, 0]`) followed by TIFF data (see ISO/IEC 23008-12 Annex A.2.1).
    Replace(&'a [u8]),
    /// Remove existing metadata items of this kind and zero their unshared bytes in `mdat`/`idat`.
    Remove,
}

impl MetadataAction<'_> {
    const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

/// How a lossless transform property (`irot`, `imir`, `clap`) on an image item should be
/// handled during [`remux_metadata`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransformAction<T> {
    /// Leave existing property associations of this kind untouched.
    #[default]
    Keep,
    /// Remove existing property associations of this kind on the target item and set a new one.
    Set(T),
    /// Remove existing property associations of this kind on the target item.
    Remove,
}

impl<T> TransformAction<T> {
    const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

/// Clean aperture (`clap`) crop fractions for [`TransformAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanAperture {
    /// Width numerator / denominator.
    pub width: (u32, u32),
    /// Height numerator / denominator.
    pub height: (u32, u32),
    /// Horizontal offset numerator / denominator.
    pub horiz_offset: (i32, u32),
    /// Vertical offset numerator / denominator.
    pub vert_offset: (i32, u32),
}

/// Set of metadata edits applied by [`remux_metadata`] and [`remux_item_metadata`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MetadataUpdate<'a> {
    /// Action for EXIF metadata (`Exif` items).
    pub exif: MetadataAction<'a>,
    /// Action for XMP metadata (`mime` items with `application/rdf+xml`).
    pub xmp: MetadataAction<'a>,
    /// Action for IPTC metadata (`iptc` or `application/x-iptc` items).
    pub iptc: MetadataAction<'a>,
    /// Action for `irot` rotation (anti-clockwise 90° steps, `0..=3`).
    pub rotation: TransformAction<u8>,
    /// Action for `imir` mirroring (`true` = top-bottom, `false` = left-right).
    pub mirror: TransformAction<bool>,
    /// Action for `clap` clean aperture crop.
    pub clean_aperture: TransformAction<CleanAperture>,
}

impl<'a> MetadataUpdate<'a> {
    /// An update that leaves all metadata and transforms untouched.
    pub const fn new() -> Self {
        Self {
            exif: MetadataAction::Keep,
            xmp: MetadataAction::Keep,
            iptc: MetadataAction::Keep,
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

    /// Sets the `irot` rotation action (anti-clockwise 90° steps `0..=3`).
    #[must_use]
    pub const fn with_rotation(mut self, rotation: TransformAction<u8>) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets the `imir` mirroring action (`true` = vertical flip, `false` = horizontal flip).
    #[must_use]
    pub const fn with_mirror(mut self, mirror: TransformAction<bool>) -> Self {
        self.mirror = mirror;
        self
    }

    /// Sets the `clap` clean aperture crop action.
    #[must_use]
    pub const fn with_clean_aperture(mut self, clap: TransformAction<CleanAperture>) -> Self {
        self.clean_aperture = clap;
        self
    }
}

/// Errors returned by [`remux_metadata_reader`] and [`remux_item_metadata_reader`].
#[derive(Debug)]
#[non_exhaustive]
pub enum RemuxError {
    /// I/O failure while reading or writing the container.
    Io(std::io::Error),
    /// Invalid or unsupported ISOBMFF container structure.
    Container(Error),
}

impl std::fmt::Display for RemuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "remux I/O: {err}"),
            Self::Container(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for RemuxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Container(err) => err.source(),
        }
    }
}

impl From<std::io::Error> for RemuxError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<Error> for RemuxError {
    fn from(err: Error) -> Self {
        Self::Container(err)
    }
}

struct TopBox<'a> {
    box_type: FourCC,
    start: usize,
    end: usize,
    raw: &'a [u8],
}

struct NewMetaItem<'a> {
    id: ItemId,
    item_type: [u8; 4],
    content_type: Option<&'static str>,
    payload: &'a [u8],
    rel_offset: u64,
}

/// Losslessly rewrites metadata on the primary image of a HEIF/AVIF file without re-encoding
/// pixel bitstreams.
pub fn remux_metadata(data: &[u8], update: &MetadataUpdate<'_>) -> Result<Vec<u8>, Error> {
    let file = HeifFile::parse(data)?;
    remux_item_metadata_parsed(data, &file, file.primary_id, update)
}

/// Losslessly rewrites metadata describing `item_id` without re-encoding pixel bitstreams.
pub fn remux_item_metadata(
    data: &[u8],
    item_id: ItemId,
    update: &MetadataUpdate<'_>,
) -> Result<Vec<u8>, Error> {
    let file = HeifFile::parse(data)?;
    remux_item_metadata_parsed(data, &file, item_id, update)
}

/// Streaming variant of [`remux_metadata`] that reads top-level headers (`ftyp`, `meta`, `moov`)
/// and copies `mdat` payloads in 64 KiB chunks from `reader` to `writer` without buffering the
/// entire file in memory.
pub fn remux_metadata_reader<R: Read + Seek, W: Write>(
    mut reader: R,
    writer: W,
    update: &MetadataUpdate<'_>,
) -> Result<(), RemuxError> {
    let (end, spans, header_buf) = read_header_boxes(&mut reader)?;
    let file = HeifFile::parse(&header_buf)?;
    let primary_id = file.primary_id;
    remux_item_metadata_reader_inner(
        &mut reader,
        writer,
        end,
        &spans,
        &header_buf,
        &file,
        primary_id,
        update,
    )
}

/// Streaming variant of [`remux_item_metadata`], targeting `item_id`.
pub fn remux_item_metadata_reader<R: Read + Seek, W: Write>(
    mut reader: R,
    writer: W,
    item_id: ItemId,
    update: &MetadataUpdate<'_>,
) -> Result<(), RemuxError> {
    let (end, spans, header_buf) = read_header_boxes(&mut reader)?;
    let file = HeifFile::parse(&header_buf)?;
    remux_item_metadata_reader_inner(
        &mut reader,
        writer,
        end,
        &spans,
        &header_buf,
        &file,
        item_id,
        update,
    )
}

struct BoxSpan {
    box_type: FourCC,
    start: u64,
    end: u64,
    header_size: u64,
    size_is_zero: bool,
    header_offset_in_buf: Option<(usize, usize)>,
}

fn read_header_boxes<R: Read + Seek>(
    reader: &mut R,
) -> Result<(u64, Vec<BoxSpan>, Vec<u8>), RemuxError> {
    let end = reader.seek(SeekFrom::End(0))?;
    let mut at = 0u64;
    let mut spans = Vec::new();
    let mut header_buf = Vec::new();
    for _ in 0..4096 {
        if at >= end {
            break;
        }
        reader.seek(SeekFrom::Start(at))?;
        let avail = (end - at).min(16) as usize;
        if avail < 8 {
            break;
        }
        let mut hdr = [0u8; 16];
        reader.read_exact(&mut hdr[..8])?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = FourCC([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let (size, header_size) = match size32 {
            0 => (end - at, 8u64),
            1 => {
                if avail < 16 {
                    return Err(Error::UnexpectedEof.into());
                }
                reader.read_exact(&mut hdr[8..16])?;
                (u64::from_be_bytes(hdr[8..16].try_into().unwrap()), 16u64)
            }
            n => (u64::from(n), 8u64),
        };
        if size < header_size || at.checked_add(size).is_none_or(|s| s > end) {
            return Err(Error::InvalidBoxSize {
                box_type: kind,
                size,
                header_size,
            }
            .into());
        }
        let need_bytes = matches!(&kind.0, b"ftyp" | b"meta" | b"moov");
        let header_offset_in_buf = if need_bytes {
            let len = usize::try_from(size).map_err(|_| Error::UnexpectedEof)?;
            reader.seek(SeekFrom::Start(at))?;
            let off = header_buf.len();
            header_buf.resize(off + len, 0);
            reader.read_exact(&mut header_buf[off..off + len])?;
            Some((off, off + len))
        } else {
            None
        };
        spans.push(BoxSpan {
            box_type: kind,
            start: at,
            end: at + size,
            header_size,
            size_is_zero: size32 == 0,
            header_offset_in_buf,
        });
        at += size;
    }
    Ok((end, spans, header_buf))
}

#[allow(clippy::too_many_arguments)]
fn remux_item_metadata_reader_inner<'a, R: Read + Seek, W: Write>(
    reader: &mut R,
    mut writer: W,
    end: u64,
    spans: &[BoxSpan],
    header_buf: &[u8],
    file: &HeifFile<'_>,
    target_id: ItemId,
    update: &MetadataUpdate<'a>,
) -> Result<(), RemuxError> {
    file.item(target_id)?;
    let has_transform =
        !update.rotation.is_keep() || !update.mirror.is_keep() || !update.clean_aperture.is_keep();

    let mut removed_ids = HashSet::new();
    let mut collect_removed = |pred: &dyn Fn(&crate::Item) -> bool| {
        for id in file.referencing_items(target_id, b"cdsc") {
            if file.item(id).is_ok_and(pred) {
                removed_ids.insert(id);
            }
        }
        if let Some(&first) = file.referenced_items(target_id, b"dimg").first() {
            for id in file.referencing_items(first, b"cdsc") {
                if file.item(id).is_ok_and(pred) {
                    removed_ids.insert(id);
                }
            }
        }
    };
    if !update.exif.is_keep() {
        collect_removed(&|i| i.item_type.0 == *b"Exif");
    }
    if !update.xmp.is_keep() {
        collect_removed(&|i| {
            i.item_type.0 == *b"mime" && i.content_type.as_deref() == Some("application/rdf+xml")
        });
    }
    if !update.iptc.is_keep() {
        collect_removed(&|i| {
            i.item_type.0 == *b"iptc"
                || (i.item_type.0 == *b"mime"
                    && i.content_type.as_deref() == Some("application/x-iptc"))
        });
    }

    let used_ids: HashSet<ItemId> = file
        .items
        .iter()
        .filter(|i| !removed_ids.contains(&i.id))
        .map(|i| i.id)
        .collect();
    let mut next_candidate = used_ids.iter().copied().max().unwrap_or(0) + 1;
    let mut alloc_id = || -> ItemId {
        while used_ids.contains(&next_candidate) {
            next_candidate = next_candidate.saturating_add(1);
        }
        let id = next_candidate;
        next_candidate = next_candidate.saturating_add(1);
        id
    };

    let mut new_items = Vec::new();
    let mut extra_mdat_payload = Vec::new();
    let mut push_new =
        |item_type: [u8; 4], content_type: Option<&'static str>, payload: &'a [u8]| {
            let rel_offset = extra_mdat_payload.len() as u64;
            extra_mdat_payload.extend_from_slice(payload);
            new_items.push(NewMetaItem {
                id: alloc_id(),
                item_type,
                content_type,
                payload,
                rel_offset,
            });
        };
    if let MetadataAction::Replace(payload) = update.exif {
        push_new(*b"Exif", None, payload);
    }
    if let MetadataAction::Replace(payload) = update.xmp {
        push_new(*b"mime", Some("application/rdf+xml"), payload);
    }
    if let MetadataAction::Replace(payload) = update.iptc {
        push_new(*b"iptc", None, payload);
    }

    if removed_ids.is_empty() && new_items.is_empty() && !has_transform {
        reader.seek(SeekFrom::Start(0))?;
        std::io::copy(reader, &mut writer)?;
        return Ok(());
    }

    let top_boxes: Vec<TopBox<'_>> = spans
        .iter()
        .map(|s| TopBox {
            box_type: s.box_type,
            start: s.start as usize,
            end: s.end as usize,
            raw: s
                .header_offset_in_buf
                .map_or(&[][..], |(a, b)| &header_buf[a..b]),
        })
        .collect();
    let meta_idx = meta_position(&top_boxes)?;

    let mut kept_file_ranges = Vec::new();
    let mut kept_idat_ranges = Vec::new();
    for item in &file.items {
        if removed_ids.contains(&item.id) {
            continue;
        }
        let Some(loc) = &item.location else {
            continue;
        };
        for ext in &loc.extents {
            match loc.construction_method {
                ConstructionMethod::File => {
                    let len = resolved_extent_len(ext.offset, ext.length, end)?;
                    if len > 0 {
                        kept_file_ranges.push((ext.offset, ext.offset.saturating_add(len)));
                    }
                }
                ConstructionMethod::Idat if ext.length > 0 => {
                    kept_idat_ranges.push((ext.offset, ext.offset.saturating_add(ext.length)));
                }
                _ => {}
            }
        }
    }
    for track in parse_tracks(header_buf)? {
        for s in track.samples {
            if s.size > 0 {
                kept_file_ranges.push((s.offset, s.offset.saturating_add(u64::from(s.size))));
            }
        }
    }
    let kept_file_merged = merge_ranges(kept_file_ranges);
    let kept_idat_merged = merge_ranges(kept_idat_ranges);

    let mut removed_file_ranges = Vec::new();
    let mut removed_idat_ranges = Vec::new();
    for &id in &removed_ids {
        if let Ok(item) = file.item(id)
            && let Some(loc) = &item.location
        {
            for ext in &loc.extents {
                match loc.construction_method {
                    ConstructionMethod::File => {
                        let len = resolved_extent_len(ext.offset, ext.length, end)?;
                        if len > 0 {
                            removed_file_ranges.push((ext.offset, ext.offset.saturating_add(len)));
                        }
                    }
                    ConstructionMethod::Idat if ext.length > 0 => {
                        removed_idat_ranges
                            .push((ext.offset, ext.offset.saturating_add(ext.length)));
                    }
                    _ => {}
                }
            }
        }
    }

    let meta_parsed = crate::read_box_header(top_boxes[meta_idx].raw)?;
    let meta_raw = top_boxes[meta_idx].raw;
    let meta_content = &meta_raw[meta_parsed.header_size as usize..];
    let meta_full_hdr = meta_content.get(..4).ok_or(Error::UnexpectedEof)?;
    let mut meta_children = Vec::new();
    for b in BoxIter::new(meta_content.get(4..).ok_or(Error::UnexpectedEof)?) {
        let b = b?;
        let bend = b.offset + b.header.header_size as usize + b.content.len();
        meta_children.push((b.header.box_type, &meta_content[4 + b.offset..4 + bend], b));
    }

    let mut kept_infes = Vec::new();
    for (box_type, _, parsed) in &meta_children {
        if box_type.0 == *b"iinf" {
            kept_infes = extract_kept_infes(parsed.content, &removed_ids)?;
            break;
        }
    }

    let has_extra_mdat = !extra_mdat_payload.is_empty();
    let extra_mdat_header_len = if has_extra_mdat {
        if 8u64 + extra_mdat_payload.len() as u64 > u64::from(u32::MAX) {
            16u64
        } else {
            8u64
        }
    } else {
        0u64
    };
    let large_ids = file
        .items
        .iter()
        .filter(|i| !removed_ids.contains(&i.id))
        .map(|i| i.id)
        .chain(new_items.iter().map(|n| n.id))
        .any(|id| id > u32::from(u16::MAX));
    let iloc_field_size: u8 =
        if end + extra_mdat_header_len + extra_mdat_payload.len() as u64 + 1_048_576
            > u64::from(u32::MAX)
        {
            8
        } else {
            4
        };
    let needs_index_size = file.items.iter().any(|item| {
        !removed_ids.contains(&item.id)
            && item
                .location
                .as_ref()
                .is_some_and(|loc| loc.extents.iter().any(|e| e.index != 0))
    });
    let iloc_index_size: u8 = if needs_index_size { iloc_field_size } else { 0 };
    let needs_v1 = needs_index_size
        || file.items.iter().any(|item| {
            !removed_ids.contains(&item.id)
                && item
                    .location
                    .as_ref()
                    .is_some_and(|l| l.construction_method != ConstructionMethod::File)
        });

    let iinf_box = build_iinf_box(file, &kept_infes, &removed_ids, &new_items, large_ids);
    let iref_box = build_iref_box(file, target_id, &removed_ids, &new_items, large_ids);
    let iprp_box = if has_transform {
        Some(build_iprp_box(&meta_children, file, target_id, update)?)
    } else {
        None
    };

    let mut box_starts: Vec<u64> = spans.iter().map(|s| s.start).collect();
    let mut extra_mdat_start: u64 = end;
    let mut final_meta = Vec::new();
    let mut final_moovs: Vec<(usize, Vec<u8>)> = Vec::new();

    for _ in 0..5 {
        let extra_data_start = extra_mdat_start + extra_mdat_header_len;
        let iloc_box = build_iloc_box(
            file,
            &removed_ids,
            &new_items,
            extra_data_start,
            end,
            &top_boxes,
            &box_starts,
            iloc_field_size,
            iloc_index_size,
            large_ids,
            needs_v1,
        )?;
        final_meta = build_meta_box(
            meta_full_hdr,
            &meta_children,
            &iinf_box,
            &iloc_box,
            iref_box.as_deref(),
            iprp_box.as_deref(),
            &removed_idat_ranges,
            &kept_idat_merged,
        );
        final_moovs.clear();
        let mut cursor = 0u64;
        let mut next_starts = Vec::with_capacity(spans.len());
        for (idx, s) in spans.iter().enumerate() {
            next_starts.push(cursor);
            let box_len = if idx == meta_idx {
                final_meta.len() as u64
            } else if s.box_type.0 == *b"moov" {
                let updated = rewrite_moov_offsets(top_boxes[idx].raw, &top_boxes, &box_starts)?;
                let len = updated.len() as u64;
                final_moovs.push((idx, updated));
                len
            } else {
                s.end - s.start
            };
            cursor += box_len;
        }
        let next_extra_start = cursor;
        if next_starts == box_starts && next_extra_start == extra_mdat_start {
            break;
        }
        box_starts = next_starts;
        extra_mdat_start = next_extra_start;
    }

    let mut chunk_buf = vec![0u8; 64 * 1024];
    for (idx, s) in spans.iter().enumerate() {
        if idx == meta_idx {
            writer.write_all(&final_meta)?;
        } else if let Some(moov) = final_moovs
            .iter()
            .find_map(|(i, b)| (*i == idx).then_some(b))
        {
            writer.write_all(moov)?;
        } else {
            let box_len = s.end - s.start;
            let mut read_pos = s.start;
            if has_extra_mdat && s.size_is_zero {
                if let Ok(len32) = u32::try_from(box_len) {
                    writer.write_all(&len32.to_be_bytes())?;
                    writer.write_all(&s.box_type.0)?;
                    read_pos += 8;
                } else {
                    let body_len = box_len - s.header_size;
                    writer.write_all(&1u32.to_be_bytes())?;
                    writer.write_all(&s.box_type.0)?;
                    writer.write_all(&(16 + body_len).to_be_bytes())?;
                    read_pos += s.header_size;
                }
            }
            reader.seek(SeekFrom::Start(read_pos))?;
            let content_start = s.start + s.header_size;
            let need_scrub = s.box_type.0 == *b"mdat"
                && removed_file_ranges
                    .iter()
                    .any(|&(r0, r1)| r0 < s.end && r1 > content_start);
            while read_pos < s.end {
                let n = (s.end - read_pos).min(chunk_buf.len() as u64) as usize;
                reader.read_exact(&mut chunk_buf[..n])?;
                if need_scrub {
                    let chunk_end = read_pos + n as u64;
                    if chunk_end > content_start {
                        let skip_hdr = content_start.saturating_sub(read_pos) as usize;
                        for &(r0, r1) in &removed_file_ranges {
                            if r0 < chunk_end && r1 > read_pos + skip_hdr as u64 {
                                scrub_slice(
                                    &mut chunk_buf[skip_hdr..n],
                                    read_pos + skip_hdr as u64,
                                    r0,
                                    r1,
                                    &kept_file_merged,
                                );
                            }
                        }
                    }
                }
                writer.write_all(&chunk_buf[..n])?;
                read_pos += n as u64;
            }
        }
    }
    if has_extra_mdat {
        let len = extra_mdat_header_len + extra_mdat_payload.len() as u64;
        if extra_mdat_header_len == 16 {
            writer.write_all(&1u32.to_be_bytes())?;
            writer.write_all(b"mdat")?;
            writer.write_all(&len.to_be_bytes())?;
        } else {
            writer.write_all(&(len as u32).to_be_bytes())?;
            writer.write_all(b"mdat")?;
        }
        writer.write_all(&extra_mdat_payload)?;
    }
    Ok(())
}

fn remux_item_metadata_parsed<'a>(
    data: &[u8],
    file: &HeifFile<'_>,
    target_id: ItemId,
    update: &MetadataUpdate<'a>,
) -> Result<Vec<u8>, Error> {
    file.item(target_id)?;
    let has_transform =
        !update.rotation.is_keep() || !update.mirror.is_keep() || !update.clean_aperture.is_keep();
    if update.exif.is_keep() && update.xmp.is_keep() && update.iptc.is_keep() && !has_transform {
        return Ok(data.to_vec());
    }

    let mut removed_ids = HashSet::new();
    let mut collect_removed = |pred: &dyn Fn(&crate::Item) -> bool| {
        for id in file.referencing_items(target_id, b"cdsc") {
            if file.item(id).is_ok_and(pred) {
                removed_ids.insert(id);
            }
        }
        if let Some(&first) = file.referenced_items(target_id, b"dimg").first() {
            for id in file.referencing_items(first, b"cdsc") {
                if file.item(id).is_ok_and(pred) {
                    removed_ids.insert(id);
                }
            }
        }
    };

    if !update.exif.is_keep() {
        collect_removed(&|i| i.item_type.0 == *b"Exif");
    }
    if !update.xmp.is_keep() {
        collect_removed(&|i| {
            i.item_type.0 == *b"mime" && i.content_type.as_deref() == Some("application/rdf+xml")
        });
    }
    if !update.iptc.is_keep() {
        collect_removed(&|i| {
            i.item_type.0 == *b"iptc"
                || (i.item_type.0 == *b"mime"
                    && i.content_type.as_deref() == Some("application/x-iptc"))
        });
    }

    let used_ids: HashSet<ItemId> = file
        .items
        .iter()
        .filter(|i| !removed_ids.contains(&i.id))
        .map(|i| i.id)
        .collect();
    let mut next_candidate = used_ids.iter().copied().max().unwrap_or(0) + 1;
    let mut alloc_id = || -> ItemId {
        while used_ids.contains(&next_candidate) {
            next_candidate = next_candidate.saturating_add(1);
        }
        let id = next_candidate;
        next_candidate = next_candidate.saturating_add(1);
        id
    };

    let mut new_items = Vec::new();
    let mut extra_mdat_payload = Vec::new();
    let mut push_new =
        |item_type: [u8; 4], content_type: Option<&'static str>, payload: &'a [u8]| {
            let rel_offset = extra_mdat_payload.len() as u64;
            extra_mdat_payload.extend_from_slice(payload);
            new_items.push(NewMetaItem {
                id: alloc_id(),
                item_type,
                content_type,
                payload,
                rel_offset,
            });
        };
    if let MetadataAction::Replace(payload) = update.exif {
        push_new(*b"Exif", None, payload);
    }
    if let MetadataAction::Replace(payload) = update.xmp {
        push_new(*b"mime", Some("application/rdf+xml"), payload);
    }
    if let MetadataAction::Replace(payload) = update.iptc {
        push_new(*b"iptc", None, payload);
    }

    if removed_ids.is_empty() && new_items.is_empty() && !has_transform {
        return Ok(data.to_vec());
    }

    // Collect top-level boxes with exact byte ranges.
    let mut top_boxes = Vec::new();
    for b in BoxIter::new(data) {
        let b = b?;
        let end = b.offset + b.header.header_size as usize + b.content.len();
        top_boxes.push(TopBox {
            box_type: b.header.box_type,
            start: b.offset,
            end,
            raw: &data[b.offset..end],
        });
    }
    let meta_idx = meta_position(&top_boxes)?;

    // Collect all byte ranges belonging to kept items and sequence tracks so we never scrub any
    // shared range even on adversarial inputs.
    let mut kept_file_ranges = Vec::new();
    let mut kept_idat_ranges = Vec::new();
    for item in &file.items {
        if removed_ids.contains(&item.id) {
            continue;
        }
        let Some(loc) = &item.location else {
            continue;
        };
        for ext in &loc.extents {
            match loc.construction_method {
                ConstructionMethod::File => {
                    let len = resolved_extent_len(ext.offset, ext.length, data.len() as u64)?;
                    if len > 0 {
                        kept_file_ranges.push((ext.offset, ext.offset.saturating_add(len)));
                    }
                }
                ConstructionMethod::Idat if ext.length > 0 => {
                    kept_idat_ranges.push((ext.offset, ext.offset.saturating_add(ext.length)));
                }
                _ => {}
            }
        }
    }
    for track in parse_tracks(data)? {
        for s in track.samples {
            if s.size > 0 {
                kept_file_ranges.push((s.offset, s.offset.saturating_add(u64::from(s.size))));
            }
        }
    }
    let kept_file_merged = merge_ranges(kept_file_ranges);
    let kept_idat_merged = merge_ranges(kept_idat_ranges);

    // Collect removed byte ranges to scrub in `mdat` / `idat`.
    let mut removed_file_ranges = Vec::new();
    let mut removed_idat_ranges = Vec::new();
    for &id in &removed_ids {
        if let Ok(item) = file.item(id)
            && let Some(loc) = &item.location
        {
            for ext in &loc.extents {
                match loc.construction_method {
                    ConstructionMethod::File => {
                        let len = resolved_extent_len(ext.offset, ext.length, data.len() as u64)?;
                        if len > 0 {
                            removed_file_ranges.push((ext.offset, ext.offset.saturating_add(len)));
                        }
                    }
                    ConstructionMethod::Idat if ext.length > 0 => {
                        removed_idat_ranges
                            .push((ext.offset, ext.offset.saturating_add(ext.length)));
                    }
                    _ => {}
                }
            }
        }
    }

    // Prepare `mdat` box payloads (scrubbed only if overlapping `removed_file_ranges`).
    let mut scrubbed_mdats: Vec<Option<Vec<u8>>> = vec![None; top_boxes.len()];
    if !removed_file_ranges.is_empty() {
        for (idx, tb) in top_boxes.iter().enumerate() {
            if tb.box_type.0 != *b"mdat" {
                continue;
            }
            let (b_start, b_end) = (tb.start as u64, tb.end as u64);
            let hdr_len = crate::read_box_header(tb.raw)?.header_size;
            let content_start = b_start + hdr_len;
            if removed_file_ranges
                .iter()
                .any(|&(r0, r1)| r0 < b_end && r1 > content_start)
            {
                let mut buf = tb.raw.to_vec();
                for &(r0, r1) in &removed_file_ranges {
                    scrub_slice(
                        &mut buf[hdr_len as usize..],
                        content_start,
                        r0,
                        r1,
                        &kept_file_merged,
                    );
                }
                scrubbed_mdats[idx] = Some(buf);
            }
        }
    }

    // Inspect original `meta` children (`FullBox`: skip 4 bytes version+flags).
    let meta_raw = &top_boxes[meta_idx];
    let meta_hdr_len = crate::read_box_header(meta_raw.raw)?.header_size as usize;
    let meta_full_hdr = meta_raw
        .raw
        .get(meta_hdr_len..meta_hdr_len + 4)
        .ok_or(Error::UnexpectedEof)?;
    let meta_children_raw = &meta_raw.raw[meta_hdr_len + 4..];

    let mut meta_children = Vec::new();
    let mut kept_infes = Vec::new();
    for child in BoxIter::new(meta_children_raw) {
        let child = child?;
        let end = child.offset + child.header.header_size as usize + child.content.len();
        if child.header.box_type.0 == *b"iinf" {
            kept_infes = extract_kept_infes(child.content, &removed_ids)?;
        }
        meta_children.push((
            child.header.box_type,
            &meta_children_raw[child.offset..end],
            child,
        ));
    }

    let max_id = used_ids
        .iter()
        .copied()
        .chain(new_items.iter().map(|n| n.id))
        .max()
        .unwrap_or(1);
    let large_ids = max_id > u32::from(u16::MAX);

    let has_extra_mdat = !extra_mdat_payload.is_empty();
    let extra_mdat_header_len = if has_extra_mdat {
        if extra_mdat_payload.len() as u64 + 8 > u64::from(u32::MAX) {
            16u64
        } else {
            8u64
        }
    } else {
        0
    };

    // Determine `iloc` field sizes conservatively (4 unless 64-bit offsets/lengths are needed).
    let approx_total = data.len() as u64 + extra_mdat_payload.len() as u64 + (1 << 20);
    let iloc_field_size: u8 = if approx_total > u64::from(u32::MAX) {
        8
    } else {
        4
    };
    let needs_index_size = file.items.iter().any(|item| {
        !removed_ids.contains(&item.id)
            && item
                .location
                .as_ref()
                .is_some_and(|loc| loc.extents.iter().any(|e| e.index != 0))
    });
    let iloc_index_size: u8 = if needs_index_size { iloc_field_size } else { 0 };
    let needs_v1 = needs_index_size
        || file.items.iter().any(|item| {
            !removed_ids.contains(&item.id)
                && item
                    .location
                    .as_ref()
                    .is_some_and(|l| l.construction_method != ConstructionMethod::File)
        });

    let iinf_box = build_iinf_box(file, &kept_infes, &removed_ids, &new_items, large_ids);
    let iref_box = build_iref_box(file, target_id, &removed_ids, &new_items, large_ids);
    let iprp_box = if has_transform {
        Some(build_iprp_box(&meta_children, file, target_id, update)?)
    } else {
        None
    };

    // Fixed-point loop to converge top-level offsets (`meta`, shifted `mdat`s, `moov` `stco`/`co64`,
    // and optional trailing `mdat`).
    let mut box_starts: Vec<u64> = top_boxes.iter().map(|b| b.start as u64).collect();
    let mut extra_mdat_start: u64 = data.len() as u64;
    let mut final_meta = Vec::new();
    let mut final_moovs: Vec<(usize, Vec<u8>)> = Vec::new();

    for _ in 0..5 {
        let extra_data_start = extra_mdat_start + extra_mdat_header_len;
        let iloc_box = build_iloc_box(
            file,
            &removed_ids,
            &new_items,
            extra_data_start,
            data.len() as u64,
            &top_boxes,
            &box_starts,
            iloc_field_size,
            iloc_index_size,
            large_ids,
            needs_v1,
        )?;
        final_meta = build_meta_box(
            meta_full_hdr,
            &meta_children,
            &iinf_box,
            &iloc_box,
            iref_box.as_deref(),
            iprp_box.as_deref(),
            &removed_idat_ranges,
            &kept_idat_merged,
        );

        final_moovs.clear();
        let mut cursor = 0u64;
        let mut next_starts = Vec::with_capacity(top_boxes.len());
        for (idx, tb) in top_boxes.iter().enumerate() {
            next_starts.push(cursor);
            let box_len = if idx == meta_idx {
                final_meta.len() as u64
            } else if tb.box_type.0 == *b"moov" {
                let updated = rewrite_moov_offsets(tb.raw, &top_boxes, &box_starts)?;
                let len = updated.len() as u64;
                final_moovs.push((idx, updated));
                len
            } else {
                // Normal top-level boxes preserve length even if `size32 == 0` is patched below.
                tb.raw.len() as u64
            };
            cursor += box_len;
        }
        let next_extra_start = cursor;
        if next_starts == box_starts && next_extra_start == extra_mdat_start {
            break;
        }
        box_starts = next_starts;
        extra_mdat_start = next_extra_start;
    }

    let total_extra_box_len = if has_extra_mdat {
        extra_mdat_header_len as usize + extra_mdat_payload.len()
    } else {
        0
    };
    let total_size = extra_mdat_start as usize + total_extra_box_len;
    let mut out = Vec::with_capacity(total_size);
    for (idx, tb) in top_boxes.iter().enumerate() {
        if idx == meta_idx {
            out.extend_from_slice(&final_meta);
        } else if let Some(moov) = final_moovs
            .iter()
            .find_map(|(i, b)| (*i == idx).then_some(b))
        {
            out.extend_from_slice(moov);
        } else {
            let src = scrubbed_mdats[idx].as_deref().unwrap_or(tb.raw);
            // If an original box used size == 0 ("to end of file") and we are appending a new
            // trailing `mdat`, write its explicit byte size so it does not swallow `extra_mdat`.
            if has_extra_mdat && src.len() >= 8 && src[..4] == [0, 0, 0, 0] {
                if let Ok(len32) = u32::try_from(src.len()) {
                    out.extend_from_slice(&len32.to_be_bytes());
                    out.extend_from_slice(&src[4..]);
                } else {
                    let hdr = crate::read_box_header(src)?;
                    let body = &src[hdr.header_size as usize..];
                    let len64 = 16u64 + body.len() as u64;
                    out.extend_from_slice(&1u32.to_be_bytes());
                    out.extend_from_slice(&tb.box_type.0);
                    out.extend_from_slice(&len64.to_be_bytes());
                    out.extend_from_slice(body);
                }
            } else {
                out.extend_from_slice(src);
            }
        }
    }
    if has_extra_mdat {
        let len = extra_mdat_header_len + extra_mdat_payload.len() as u64;
        if extra_mdat_header_len == 16 {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(b"mdat");
            out.extend_from_slice(&len.to_be_bytes());
        } else {
            out.extend_from_slice(&(len as u32).to_be_bytes());
            out.extend_from_slice(b"mdat");
        }
        out.extend_from_slice(&extra_mdat_payload);
    }
    Ok(out)
}

/// The position of the `meta` box that [`HeifFile::parse`] reads.
fn meta_position(boxes: &[TopBox<'_>]) -> Result<usize, Error> {
    let mut positions = Vec::new();
    let mut metas = Vec::new();
    for (i, b) in boxes.iter().enumerate() {
        if b.box_type.0 == *b"meta" {
            positions.push(i);
            metas.push(&b.raw[crate::read_box_header(b.raw)?.header_size as usize..]);
        }
    }
    image_meta(&metas)
        .map(|i| positions[i])
        .ok_or(Error::MissingBox(FourCC(*b"meta")))
}

fn resolved_extent_len(offset: u64, length: u64, file_len: u64) -> Result<u64, Error> {
    if length == 0 {
        file_len.checked_sub(offset).ok_or(Error::InvalidBox {
            box_type: FourCC(*b"iloc"),
            reason: "extent starts past end of file",
        })
    } else {
        Ok(length)
    }
}

fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if s >= e {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    merged
}

fn scrub_slice(
    buf: &mut [u8],
    base_offset: u64,
    rem_start: u64,
    rem_end: u64,
    kept_merged: &[(u64, u64)],
) {
    let buf_end = base_offset + buf.len() as u64;
    let mut cur = rem_start.max(base_offset);
    let stop = rem_end.min(buf_end);
    if cur >= stop {
        return;
    }
    for &(k0, k1) in kept_merged {
        if k1 <= cur {
            continue;
        }
        if k0 >= stop {
            break;
        }
        if cur < k0 {
            let a = (cur - base_offset) as usize;
            let b = (k0 - base_offset) as usize;
            buf[a..b].fill(0);
        }
        cur = cur.max(k1);
        if cur >= stop {
            return;
        }
    }
    let a = (cur - base_offset) as usize;
    let b = (stop - base_offset) as usize;
    buf[a..b].fill(0);
}

fn extract_kept_infes<'a>(
    content: &'a [u8],
    removed_ids: &HashSet<ItemId>,
) -> Result<Vec<&'a [u8]>, Error> {
    if content.len() < 6 {
        return Err(Error::UnexpectedEof);
    }
    let version = content[0];
    let pos = if version == 0 { 6 } else { 8 };
    let entries_raw = content.get(pos..).ok_or(Error::UnexpectedEof)?;
    let mut kept = Vec::new();
    for b in BoxIter::new(entries_raw) {
        let b = b?;
        if b.header.box_type.0 != *b"infe" {
            continue;
        }
        let infe_ver = *b.content.first().ok_or(Error::UnexpectedEof)?;
        let id = if infe_ver < 3 {
            u32::from(u16::from_be_bytes([
                *b.content.get(4).ok_or(Error::UnexpectedEof)?,
                *b.content.get(5).ok_or(Error::UnexpectedEof)?,
            ]))
        } else {
            u32::from_be_bytes([
                *b.content.get(4).ok_or(Error::UnexpectedEof)?,
                *b.content.get(5).ok_or(Error::UnexpectedEof)?,
                *b.content.get(6).ok_or(Error::UnexpectedEof)?,
                *b.content.get(7).ok_or(Error::UnexpectedEof)?,
            ])
        };
        if !removed_ids.contains(&id) {
            let end = b.offset + b.header.header_size as usize + b.content.len();
            kept.push(&entries_raw[b.offset..end]);
        }
    }
    Ok(kept)
}

fn read_infe_version(raw: &[u8]) -> Option<u8> {
    let hdr = crate::read_box_header(raw).ok()?;
    raw.get(hdr.header_size as usize).copied()
}

fn build_iinf_box(
    file: &HeifFile<'_>,
    kept_infes: &[&[u8]],
    removed_ids: &HashSet<ItemId>,
    new_items: &[NewMetaItem<'_>],
    large_ids: bool,
) -> Vec<u8> {
    let can_reuse_raw = !large_ids
        && kept_infes.iter().all(|k| {
            // Version 2 infe uses 16-bit IDs; if original iinf had version 0/v2, reuse verbatim.
            read_infe_version(k) == Some(2)
        });
    let total = kept_infes.len() + new_items.len();
    full_box(b"iinf", u8::from(large_ids), 0, |b| {
        if large_ids {
            b.extend_from_slice(&(total as u32).to_be_bytes());
        } else {
            b.extend_from_slice(&(total as u16).to_be_bytes());
        }
        if can_reuse_raw {
            for k in kept_infes {
                b.extend_from_slice(k);
            }
        } else {
            for item in &file.items {
                if removed_ids.contains(&item.id) {
                    continue;
                }
                b.extend(encode_infe(
                    item.id,
                    item.hidden,
                    &item.item_type.0,
                    &item.name,
                    item.content_type.as_deref(),
                    large_ids,
                ));
            }
        }
        for item in new_items {
            b.extend(encode_infe(
                item.id,
                true,
                &item.item_type,
                "",
                item.content_type,
                large_ids,
            ));
        }
    })
}

fn encode_infe(
    id: ItemId,
    hidden: bool,
    item_type: &[u8; 4],
    name: &str,
    content_type: Option<&str>,
    large_ids: bool,
) -> Vec<u8> {
    let version = if large_ids { 3 } else { 2 };
    full_box(b"infe", version, u32::from(hidden), |e| {
        if large_ids {
            e.extend_from_slice(&id.to_be_bytes());
        } else {
            e.extend_from_slice(&(id as u16).to_be_bytes());
        }
        e.extend_from_slice(&0u16.to_be_bytes());
        e.extend_from_slice(item_type);
        e.extend_from_slice(name.as_bytes());
        e.push(0);
        if let Some(ct) = content_type {
            e.extend_from_slice(ct.as_bytes());
            e.push(0);
        }
    })
}

fn build_iref_box(
    file: &HeifFile<'_>,
    target_id: ItemId,
    removed_ids: &HashSet<ItemId>,
    new_items: &[NewMetaItem<'_>],
    large_ids: bool,
) -> Option<Vec<u8>> {
    let mut entries: Vec<(FourCC, ItemId, Vec<ItemId>)> = Vec::new();
    for r in &file.references {
        if removed_ids.contains(&r.from) {
            continue;
        }
        let to: Vec<ItemId> =
            r.to.iter()
                .copied()
                .filter(|id| !removed_ids.contains(id))
                .collect();
        if !to.is_empty() {
            entries.push((r.ref_type, r.from, to));
        }
    }
    for item in new_items {
        entries.push((FourCC(*b"cdsc"), item.id, vec![target_id]));
    }
    if entries.is_empty() {
        return None;
    }
    Some(full_box(b"iref", u8::from(large_ids), 0, |b| {
        for (ref_type, from, to) in &entries {
            b.extend(make_box(&ref_type.0, |r| {
                if large_ids {
                    r.extend_from_slice(&from.to_be_bytes());
                } else {
                    r.extend_from_slice(&(*from as u16).to_be_bytes());
                }
                r.extend_from_slice(&(to.len() as u16).to_be_bytes());
                for &t in to {
                    if large_ids {
                        r.extend_from_slice(&t.to_be_bytes());
                    } else {
                        r.extend_from_slice(&(t as u16).to_be_bytes());
                    }
                }
            }));
        }
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_iloc_box(
    file: &HeifFile<'_>,
    removed_ids: &HashSet<ItemId>,
    new_items: &[NewMetaItem<'_>],
    extra_data_start: u64,
    orig_file_len: u64,
    top_boxes: &[TopBox<'_>],
    box_starts: &[u64],
    field_size: u8,
    index_size: u8,
    large_ids: bool,
    needs_v1: bool,
) -> Result<Vec<u8>, Error> {
    let version = if large_ids {
        2
    } else if needs_v1 {
        1
    } else {
        0
    };
    let mut stored_kept = Vec::new();
    for item in &file.items {
        if removed_ids.contains(&item.id) {
            continue;
        }
        let Some(loc) = &item.location else {
            continue;
        };
        if loc.extents.is_empty() {
            continue;
        }
        let mut extents = Vec::with_capacity(loc.extents.len());
        for ext in &loc.extents {
            match loc.construction_method {
                ConstructionMethod::File => {
                    let len = resolved_extent_len(ext.offset, ext.length, orig_file_len)?;
                    let mapped_off = remap_offset(ext.offset, top_boxes, box_starts)?;
                    extents.push((ext.index, mapped_off, len));
                }
                ConstructionMethod::Idat | ConstructionMethod::Item => {
                    extents.push((ext.index, ext.offset, ext.length));
                }
            }
        }
        stored_kept.push((item.id, loc.construction_method, extents));
    }

    let new_stored: Vec<_> = new_items.iter().filter(|n| !n.payload.is_empty()).collect();
    let count = stored_kept.len() + new_stored.len();

    Ok(full_box(b"iloc", version, 0, |b| {
        b.push((field_size << 4) | field_size);
        b.push(index_size & 0x0F); // base_offset_size = 0, index_size
        if version == 2 {
            b.extend_from_slice(&(count as u32).to_be_bytes());
        } else {
            b.extend_from_slice(&(count as u16).to_be_bytes());
        }
        let write_field = |b: &mut Vec<u8>, val: u64, size: u8| {
            if size == 8 {
                b.extend_from_slice(&val.to_be_bytes());
            } else if size == 4 {
                b.extend_from_slice(&(val as u32).to_be_bytes());
            }
        };
        for (id, method, extents) in &stored_kept {
            if version == 2 {
                b.extend_from_slice(&id.to_be_bytes());
            } else {
                b.extend_from_slice(&(*id as u16).to_be_bytes());
            }
            if version >= 1 {
                let m: u16 = match method {
                    ConstructionMethod::File => 0,
                    ConstructionMethod::Idat => 1,
                    ConstructionMethod::Item => 2,
                };
                b.extend_from_slice(&m.to_be_bytes());
            }
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(&(extents.len() as u16).to_be_bytes());
            for &(index, offset, length) in extents {
                write_field(b, index, index_size);
                write_field(b, offset, field_size);
                write_field(b, length, field_size);
            }
        }
        for item in &new_stored {
            if version == 2 {
                b.extend_from_slice(&item.id.to_be_bytes());
            } else {
                b.extend_from_slice(&(item.id as u16).to_be_bytes());
            }
            if version >= 1 {
                b.extend_from_slice(&0u16.to_be_bytes());
            }
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            write_field(b, 0, index_size);
            write_field(b, extra_data_start + item.rel_offset, field_size);
            write_field(b, item.payload.len() as u64, field_size);
        }
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_meta_box(
    meta_full_hdr: &[u8],
    children: &[(FourCC, &[u8], crate::RawBox<'_>)],
    iinf_box: &[u8],
    iloc_box: &[u8],
    iref_box: Option<&[u8]>,
    iprp_box: Option<&[u8]>,
    removed_idat_ranges: &[(u64, u64)],
    kept_idat_merged: &[(u64, u64)],
) -> Vec<u8> {
    make_box(b"meta", |meta| {
        meta.extend_from_slice(meta_full_hdr);
        let mut wrote_iinf = false;
        let mut wrote_iloc = false;
        let mut wrote_iref = false;
        let mut wrote_iprp = false;
        for (box_type, raw, parsed) in children {
            match &box_type.0 {
                b"iinf" => {
                    meta.extend_from_slice(iinf_box);
                    wrote_iinf = true;
                }
                b"iloc" => {
                    meta.extend_from_slice(iloc_box);
                    wrote_iloc = true;
                }
                b"iref" => {
                    if let Some(iref) = iref_box {
                        meta.extend_from_slice(iref);
                    }
                    wrote_iref = true;
                }
                b"iprp" if iprp_box.is_some() => {
                    if let Some(iprp) = iprp_box {
                        meta.extend_from_slice(iprp);
                    }
                    wrote_iprp = true;
                }
                b"idat" if !removed_idat_ranges.is_empty() => {
                    let hdr_len = parsed.header.header_size as usize;
                    let mut idat_buf = raw.to_vec();
                    for &(r0, r1) in removed_idat_ranges {
                        scrub_slice(&mut idat_buf[hdr_len..], 0, r0, r1, kept_idat_merged);
                    }
                    meta.extend_from_slice(&idat_buf);
                }
                _ => meta.extend_from_slice(raw),
            }
        }
        if !wrote_iinf {
            meta.extend_from_slice(iinf_box);
        }
        if !wrote_iref && let Some(iref) = iref_box {
            meta.extend_from_slice(iref);
        }
        if !wrote_iprp && let Some(iprp) = iprp_box {
            meta.extend_from_slice(iprp);
        }
        if !wrote_iloc {
            meta.extend_from_slice(iloc_box);
        }
    })
}

fn build_iprp_box(
    meta_children: &[(FourCC, &[u8], crate::RawBox<'_>)],
    _file: &HeifFile<'_>,
    target_id: ItemId,
    update: &MetadataUpdate<'_>,
) -> Result<Vec<u8>, Error> {
    let mut ipco_boxes: Vec<(FourCC, Vec<u8>)> = Vec::new();
    let mut assocs: Vec<(ItemId, Vec<(u16, bool)>)> = Vec::new();
    if let Some((_, _, iprp)) = meta_children.iter().find(|(t, _, _)| t.0 == *b"iprp") {
        for b in BoxIter::new(iprp.content) {
            let b = b?;
            if b.header.box_type.0 == *b"ipco" {
                for prop in BoxIter::new(b.content) {
                    let prop = prop?;
                    let end = prop.offset + prop.header.header_size as usize + prop.content.len();
                    ipco_boxes.push((prop.header.box_type, b.content[prop.offset..end].to_vec()));
                }
            } else if b.header.box_type.0 == *b"ipma" {
                for (id, list) in crate::boxes::parse_property_associations(b.content)? {
                    assocs.push((
                        id,
                        list.into_iter().map(|a| (a.index, a.essential)).collect(),
                    ));
                }
            }
        }
    }
    let entry = match assocs.iter_mut().find(|(id, _)| *id == target_id) {
        Some((_, list)) => list,
        None => {
            assocs.push((target_id, Vec::new()));
            &mut assocs.last_mut().expect("pushed").1
        }
    };

    let remove_kind = |list: &mut Vec<(u16, bool)>, boxes: &[(FourCC, Vec<u8>)], kind: [u8; 4]| {
        list.retain(|&(idx, _)| {
            idx == 0
                || boxes
                    .get(usize::from(idx - 1))
                    .is_none_or(|(t, _)| t.0 != kind)
        });
    };

    if !update.rotation.is_keep() {
        remove_kind(entry, &ipco_boxes, *b"irot");
        if let TransformAction::Set(angle) = update.rotation {
            ipco_boxes.push((
                FourCC(*b"irot"),
                make_box(b"irot", |b| b.push(angle & 0x03)),
            ));
            entry.push((ipco_boxes.len() as u16, true));
        }
    }
    if !update.mirror.is_keep() {
        remove_kind(entry, &ipco_boxes, *b"imir");
        if let TransformAction::Set(vertical_flip) = update.mirror {
            ipco_boxes.push((
                FourCC(*b"imir"),
                make_box(b"imir", |b| b.push(u8::from(!vertical_flip))),
            ));
            entry.push((ipco_boxes.len() as u16, true));
        }
    }
    if !update.clean_aperture.is_keep() {
        remove_kind(entry, &ipco_boxes, *b"clap");
        if let TransformAction::Set(c) = update.clean_aperture {
            ipco_boxes.push((
                FourCC(*b"clap"),
                make_box(b"clap", |b| {
                    b.extend_from_slice(&c.width.0.to_be_bytes());
                    b.extend_from_slice(&c.width.1.to_be_bytes());
                    b.extend_from_slice(&c.height.0.to_be_bytes());
                    b.extend_from_slice(&c.height.1.to_be_bytes());
                    b.extend_from_slice(&c.horiz_offset.0.to_be_bytes());
                    b.extend_from_slice(&c.horiz_offset.1.to_be_bytes());
                    b.extend_from_slice(&c.vert_offset.0.to_be_bytes());
                    b.extend_from_slice(&c.vert_offset.1.to_be_bytes());
                }),
            ));
            entry.push((ipco_boxes.len() as u16, true));
        }
    }

    let large_ids = assocs.iter().any(|(id, _)| *id > u32::from(u16::MAX));
    let large_idx = ipco_boxes.len() > 127;
    Ok(make_box(b"iprp", |iprp| {
        iprp.extend(make_box(b"ipco", |ipco| {
            for (_, raw) in &ipco_boxes {
                ipco.extend_from_slice(raw);
            }
        }));
        iprp.extend(full_box(
            b"ipma",
            u8::from(large_ids),
            u32::from(large_idx),
            |ipma| {
                ipma.extend_from_slice(&(assocs.len() as u32).to_be_bytes());
                for (id, list) in &assocs {
                    if large_ids {
                        ipma.extend_from_slice(&id.to_be_bytes());
                    } else {
                        ipma.extend_from_slice(&(*id as u16).to_be_bytes());
                    }
                    ipma.push(list.len().min(255) as u8);
                    for &(idx, essential) in list.iter().take(255) {
                        if large_idx {
                            let v = idx | if essential { 0x8000 } else { 0 };
                            ipma.extend_from_slice(&v.to_be_bytes());
                        } else {
                            let v = (idx as u8 & 0x7F) | if essential { 0x80 } else { 0 };
                            ipma.push(v);
                        }
                    }
                }
            },
        ));
    }))
}

fn remap_offset(
    old_offset: u64,
    top_boxes: &[TopBox<'_>],
    box_starts: &[u64],
) -> Result<u64, Error> {
    let idx = top_boxes.partition_point(|b| (b.start as u64) <= old_offset);
    let box_idx = idx.checked_sub(1).ok_or(Error::InvalidBox {
        box_type: FourCC(*b"iloc"),
        reason: "offset precedes first top-level box",
    })?;
    let tb = &top_boxes[box_idx];
    if old_offset > tb.end as u64 {
        return Err(Error::InvalidBox {
            box_type: FourCC(*b"iloc"),
            reason: "offset past end of file",
        });
    }
    Ok(box_starts[box_idx] + (old_offset - tb.start as u64))
}

fn rewrite_moov_offsets(
    moov_raw: &[u8],
    top_boxes: &[TopBox<'_>],
    box_starts: &[u64],
) -> Result<Vec<u8>, Error> {
    let hdr = crate::read_box_header(moov_raw)?;
    let body = &moov_raw[hdr.header_size as usize..];
    rewrite_container_offsets(b"moov", body, top_boxes, box_starts)
}

fn rewrite_container_offsets(
    box_type: &[u8; 4],
    body: &[u8],
    top_boxes: &[TopBox<'_>],
    box_starts: &[u64],
) -> Result<Vec<u8>, Error> {
    let mut out_body = Vec::with_capacity(body.len());
    for child in BoxIter::new(body) {
        let child = child?;
        let end = child.offset + child.header.header_size as usize + child.content.len();
        let raw = &body[child.offset..end];
        match &child.header.box_type.0 {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                out_body.extend(rewrite_container_offsets(
                    &child.header.box_type.0,
                    child.content,
                    top_boxes,
                    box_starts,
                )?);
            }
            b"stco" => {
                out_body.extend(rewrite_stco(child.content, top_boxes, box_starts)?);
            }
            b"co64" => {
                out_body.extend(rewrite_co64(child.content, top_boxes, box_starts)?);
            }
            _ => out_body.extend_from_slice(raw),
        }
    }
    Ok(make_box(box_type, |b| b.extend_from_slice(&out_body)))
}

fn rewrite_stco(
    content: &[u8],
    top_boxes: &[TopBox<'_>],
    box_starts: &[u64],
) -> Result<Vec<u8>, Error> {
    let hdr = content.get(..4).ok_or(Error::UnexpectedEof)?;
    let n = u32::from_be_bytes(
        content
            .get(4..8)
            .ok_or(Error::UnexpectedEof)?
            .try_into()
            .unwrap(),
    ) as usize;
    let table = content.get(8..8 + n * 4).ok_or(Error::UnexpectedEof)?;
    let mut mapped = Vec::with_capacity(n);
    let mut overflow = false;
    for chunk in table.chunks_exact(4) {
        let off = u64::from(u32::from_be_bytes(chunk.try_into().unwrap()));
        let new_off = remap_offset(off, top_boxes, box_starts)?;
        if new_off > u64::from(u32::MAX) {
            overflow = true;
        }
        mapped.push(new_off);
    }
    if overflow {
        let flags = u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]);
        Ok(full_box(b"co64", hdr[0], flags, |b| {
            b.extend_from_slice(&(n as u32).to_be_bytes());
            for off in mapped {
                b.extend_from_slice(&off.to_be_bytes());
            }
        }))
    } else {
        Ok(make_box(b"stco", |b| {
            b.extend_from_slice(hdr);
            b.extend_from_slice(&(n as u32).to_be_bytes());
            for off in mapped {
                b.extend_from_slice(&(off as u32).to_be_bytes());
            }
        }))
    }
}

fn rewrite_co64(
    content: &[u8],
    top_boxes: &[TopBox<'_>],
    box_starts: &[u64],
) -> Result<Vec<u8>, Error> {
    let hdr = content.get(..4).ok_or(Error::UnexpectedEof)?;
    let n = u32::from_be_bytes(
        content
            .get(4..8)
            .ok_or(Error::UnexpectedEof)?
            .try_into()
            .unwrap(),
    ) as usize;
    let table = content.get(8..8 + n * 8).ok_or(Error::UnexpectedEof)?;
    let mut mapped = Vec::with_capacity(n);
    for chunk in table.chunks_exact(8) {
        let off = u64::from_be_bytes(chunk.try_into().unwrap());
        mapped.push(remap_offset(off, top_boxes, box_starts)?);
    }
    Ok(make_box(b"co64", |b| {
        b.extend_from_slice(hdr);
        b.extend_from_slice(&(n as u32).to_be_bytes());
        for off in mapped {
            b.extend_from_slice(&off.to_be_bytes());
        }
    }))
}
