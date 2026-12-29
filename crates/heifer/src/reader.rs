//! Decoding from a reader (`Read + Seek`) instead of a byte slice.
//!
//! Only the `ftyp` and `meta` boxes and the data of the items a call needs are read: the
//! primary image, its grid tiles and other inputs, its auxiliary planes and its metadata.
//! Thumbnails, other images and any unused bytes are skipped by seeking, so the caller does not
//! have to hold the whole file in memory. The needed item data are gathered into one buffer
//! and decoded by the same code as [`decode_with_options`](crate::decode_with_options), so the
//! output is identical.

// Without one of these features, some functions do not look at the start of `reader` themselves.
#![cfg_attr(
    not(all(feature = "webp", feature = "tiff", feature = "png")),
    allow(unused_mut)
)]

use crate::control::ControlExt as _;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};

use heifer_isobmff::boxes::{ConstructionMethod, Extent, ItemReference, Property};
use heifer_isobmff::track::Track;
use heifer_isobmff::{HeifFile, ItemId};

#[cfg(feature = "png")]
use crate::png;
#[cfg(feature = "tiff")]
use crate::tiff;
#[cfg(feature = "webp")]
use crate::webp;
use crate::{
    APPLE_GAIN_MAP, APPLE_MAX_HEADROOM, DecodeControl, Error, GainMap, HdrImage, Image, ImageInfo,
    MAX_DEPTH, Metadata, Options, PreviewOptions, Region, Sample, SequenceInfo, decode_region_item,
    decode_srgb_item_controlled, format, grid_region_plan,
    hdr::{decode_hdr_from_file, read_gain_map_from_file, tmap_item_ids},
    heif::{AV1_HEAD, OutputColor, decode_item_to, matrix_is_in_av1_data},
    metadata::item_metadata,
    preview::decode_preview_from_file_controlled,
    sequence::{
        TrackConfig, TrackDecoder, alpha_track, check_track_size, decode_sample_frame, frame_image,
        main_track, new_sequence_decoder,
    },
};

/// Largest `meta` box accepted, which is read whole: real files keep it far below.
const MAX_META: u64 = 64 << 20;

/// Most top-level boxes walked before giving up.
const MAX_TOP_LEVEL_BOXES: usize = 4096;

/// Errors of the reader-based API: reading failed, or the file could not be decoded.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadError {
    /// The reader returned an error, or ended before the data a box or item declares.
    Io(std::io::Error),
    /// The file is not a decodable HEIF file.
    Heif(Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

/// Decodes the primary image of a HEIF file, a WebP or PNG file, or the first page of a TIFF file.
fn decode_primary<R: Read + Seek, S: Sample>(
    mut reader: R,
    options: &Options,
    control: Option<&DecodeControl>,
    color: OutputColor<'_>,
) -> Result<Image<S>, ReadError> {
    if let Some(c) = control {
        c.check()?;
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
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, control)?;
    let file = loaded.file()?;
    let id = file.primary_id;
    Ok(decode_item_to(&file, id, options, control, color)?)
}

/// Like [`decode`](crate::decode), reading the file from `reader` (see the module
/// documentation).
///
/// Files that contain only an image sequence track (without a `meta` box) return
/// [`ReadError::Heif`] wrapping [`Error::Unsupported`] pointing to [`decode_sequence_reader`] /
/// [`decode_sequence_reader_frame`].
pub fn decode_reader<R: Read + Seek>(reader: R) -> Result<Image, ReadError> {
    decode_reader_with_options(reader, &Options::default())
}

/// Like [`decode_with_options`](crate::decode_with_options), reading the file from `reader`.
pub fn decode_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image, ReadError> {
    decode_primary(reader, options, None, OutputColor::Coded)
}

/// Like [`decode_with_control`](crate::decode_with_control), reading the file from `reader`.
pub fn decode_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    decode_primary(reader, options, Some(control), OutputColor::Coded)
}

/// Like [`decode_rgba8`](crate::decode_rgba8), reading the file from `reader`.
pub fn decode_reader_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    decode_primary(reader, options, None, OutputColor::Coded)
}

/// Like [`decode_rgba8_with_control`](crate::decode_rgba8_with_control), reading from `reader`.
pub fn decode_reader_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    decode_primary(reader, options, Some(control), OutputColor::Coded)
}

/// Like [`decode_srgb_rgba8`](crate::decode_srgb_rgba8), reading only the container and primary
/// image items from `reader` and converting the result to sRGB (honouring
/// [`Options::fallback_to_coded_color`]).
pub fn decode_reader_srgb_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Image<u8>, ReadError> {
    decode_primary(reader, options, None, OutputColor::SRGB)
}

/// Like [`decode_srgb_with_control`](crate::decode_srgb_with_control), reading from `reader`.
pub fn decode_reader_srgb_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, ReadError> {
    decode_primary(reader, options, Some(control), OutputColor::SRGB)
}

/// Like [`decode_srgb_rgba8_with_control`](crate::decode_srgb_rgba8_with_control), reading from `reader`.
pub fn decode_reader_srgb_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    decode_primary(reader, options, Some(control), OutputColor::SRGB)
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

fn decode_preview<R: Read + Seek>(
    mut reader: R,
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, ReadError> {
    if let Some(c) = control {
        c.check()?;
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
    let loaded = Loaded::read_controlled(reader, Need::PrimaryImage, control)?;
    let file = loaded.file()?;
    let id = file.primary_id;
    Ok(decode_preview_from_file_controlled(
        &file, id, options, control,
    )?)
}

/// Like [`decode_preview_rgba8`](crate::decode_preview_rgba8), reading only the container and
/// primary image items from `reader`.
pub fn decode_reader_preview_rgba8<R: Read + Seek>(
    reader: R,
    options: &PreviewOptions,
) -> Result<Image<u8>, ReadError> {
    decode_preview(reader, options, None)
}

/// Like [`decode_reader_preview_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_reader_preview_rgba8_with_control<R: Read + Seek>(
    reader: R,
    options: &PreviewOptions,
    control: &DecodeControl,
) -> Result<Image<u8>, ReadError> {
    decode_preview(reader, options, Some(control))
}

/// Like [`decode_thumbnail`](crate::decode_thumbnail), reading only the container and the
/// smallest supported embedded thumbnail (`thmb`) item from `reader`, or returning `None` without
/// reading the primary image bitstream when the file has no thumbnail.
///
/// Unsupported thumbnail item types such as `jpeg` are skipped when a supported thumbnail exists;
/// JPEG-only thumbnail sets return [`Error::Unsupported`].
pub fn decode_thumbnail_reader<R: Read + Seek>(reader: R) -> Result<Option<Image>, ReadError> {
    decode_thumbnail_reader_with_options(reader, &Options::default())
}

/// Like [`decode_thumbnail_reader`], with decoding [`Options`].
pub fn decode_thumbnail_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Option<Image>, ReadError> {
    let loaded = Loaded::read(reader, Need::Thumbnail)?;
    let file = loaded.file()?;
    match crate::smallest_thumbnail_id(&file) {
        Some(id) => Ok(Some(crate::decode_item(&file, id, options)?)),
        None => Ok(None),
    }
}

/// Like [`decode_thumbnail_reader_with_options`], converting the thumbnail to 8-bit sRGB.
pub fn decode_thumbnail_reader_srgb_rgba8<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<Option<Image<u8>>, ReadError> {
    let loaded = Loaded::read(reader, Need::Thumbnail)?;
    let file = loaded.file()?;
    match crate::smallest_thumbnail_id(&file) {
        Some(id) => Ok(Some(crate::decode_srgb_item(&file, id, options)?)),
        None => Ok(None),
    }
}

/// Like [`read_metadata`](crate::read_metadata), reading only the container and the metadata
/// items from `reader`.
pub fn read_metadata_reader<R: Read + Seek>(mut reader: R) -> Result<Metadata, ReadError> {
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
/// derived-item descriptors from `reader`, without reading image bitstreams or thumbnails (but
/// the first bytes of AV1 ones, when only they describe the image).
pub fn read_info_reader<R: Read + Seek>(reader: R) -> Result<ImageInfo, ReadError> {
    read_info_reader_inner(reader, false)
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
    let loaded = Loaded::read(reader, Need::Hdr)?;
    let file = loaded.file()?;
    Ok(decode_hdr_from_file(
        &file,
        options,
        max_headroom,
        None,
        None,
    )?)
}

/// Like [`decode_hdr_with_control`](crate::decode_hdr_with_control), reading from `reader`.
pub fn decode_hdr_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    max_headroom: f32,
    control: &DecodeControl,
) -> Result<HdrImage, ReadError> {
    control.check()?;
    let loaded = Loaded::read_controlled(reader, Need::Hdr, Some(control))?;
    let file = loaded.file()?;
    Ok(decode_hdr_from_file(
        &file,
        options,
        max_headroom,
        None,
        Some(control),
    )?)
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
    let loaded = Loaded::read(reader, Need::HdrRegion(region))?;
    let file = loaded.file()?;
    Ok(decode_hdr_from_file(
        &file,
        options,
        max_headroom,
        Some(region),
        None,
    )?)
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
    let loaded = Loaded::read_controlled(reader, Need::HdrRegion(region), Some(control))?;
    let file = loaded.file()?;
    Ok(decode_hdr_from_file(
        &file,
        options,
        max_headroom,
        Some(region),
        Some(control),
    )?)
}

/// Like [`read_sequence`](crate::read_sequence), reading only `ftyp` and `moov` from `reader`
/// without buffering `mdat`.
pub fn read_sequence_reader<R: Read + Seek>(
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
    format::refuse(&format::peek(&mut reader)?)?;
    let end = reader.seek(SeekFrom::End(0))?;
    let head = top_level_boxes(&mut reader, end, true)?;
    Ok(crate::sequence::read_sequence(&head)?)
}

fn read_sample_from_reader<R: Read + Seek>(
    reader: &mut R,
    end: u64,
    track: &Track,
    index: usize,
) -> Result<Vec<u8>, ReadError> {
    let sample = track
        .samples
        .get(index)
        .ok_or(Error::Invalid("sample index out of range"))?;
    let len = u64::from(sample.size);
    if sample.offset.checked_add(len).is_none_or(|stop| stop > end) {
        return Err(Error::Invalid("sample runs past the end of the file").into());
    }
    reader.seek(SeekFrom::Start(sample.offset))?;
    let mut buf = vec![0u8; sample.size as usize];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

/// Streaming decoder for an image sequence (`.heics` / `.avis`) reading sample payloads lazily
/// from a `Read + Seek` source without buffering the entire file. WebP and PNG files,
/// whose animations are much smaller, are read whole at first.
pub struct SequenceReader<R>(Frames<R>);

enum Frames<R> {
    Track(Box<TrackReader<R>>),
    #[cfg(feature = "webp")]
    WebP(webp::Frames),
    #[cfg(feature = "png")]
    Png(png::Frames<'static>),
}

impl<R> std::fmt::Debug for SequenceReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("SequenceReader");
        match &self.0 {
            Frames::Track(frames) => debug
                .field("track_id", &frames.track.id)
                .field("next", &frames.next),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => debug.field("len", &frames.len()),
            #[cfg(feature = "png")]
            Frames::Png(frames) => debug.field("len", &frames.len()),
        };
        debug.finish_non_exhaustive()
    }
}

impl<R: Read + Seek> SequenceReader<R> {
    fn open(
        mut reader: R,
        options: &Options,
        control: Option<&DecodeControl>,
    ) -> Result<Self, ReadError> {
        if let Some(c) = control {
            c.check()?;
        }
        #[cfg(feature = "webp")]
        if let Some(bytes) = webp::read(&mut reader)? {
            let frames = webp::Frames::new(&bytes, options, control)?;
            return Ok(Self(Frames::WebP(frames.ok_or_else(no_sequence)?)));
        }
        #[cfg(feature = "png")]
        if let Some(bytes) = png::read(&mut reader)? {
            let frames = png::Frames::new(bytes, options, control)?;
            return Ok(Self(Frames::Png(frames.ok_or_else(no_sequence)?)));
        }
        let frames = open_track_reader(reader, 0, options, control.cloned())?;
        Ok(Self(Frames::Track(Box::new(frames))))
    }

    /// Total number of frames in display order.
    pub fn len(&self) -> usize {
        match &self.0 {
            Frames::Track(frames) => frames.order.len(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.len(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.len(),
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
            Frames::Track(frames) => frames.next(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.next().map(|frame| Ok(frame?)),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.next().map(|frame| Ok(frame?)),
        }
    }
}

fn no_sequence() -> Error {
    Error::Unsupported("no image sequence in this file".into())
}

struct TrackReader<R> {
    reader: R,
    end: u64,
    track: Track,
    config: TrackConfig,
    decoder: TrackDecoder,
    alpha: Option<(Track, TrackConfig, TrackDecoder)>,
    next: usize,
    decoded: usize,
    order: Vec<usize>,
    rank: Vec<usize>,
    shown: usize,
    pending: Vec<(usize, Image)>,
    pending_pixels: u64,
    max_pixels: u64,
    threads: usize,
    control: Option<DecodeControl>,
}

impl<R: Read + Seek> TrackReader<R> {
    fn decode_next(&mut self, convert: bool) -> Result<Option<Image>, ReadError> {
        if let Some(c) = &self.control {
            c.check()?;
        }
        let index = self.next;
        self.next += 1;
        self.decoded += 1;
        if self.decoded > self.track.samples.len() + self.order.len() + (1 << 16) {
            return Err(Error::Invalid("edit list decodes frames again too often").into());
        }
        let data = read_sample_from_reader(&mut self.reader, self.end, &self.track, index)?;
        let frame = decode_sample_frame(
            &self.config,
            &mut self.decoder,
            &data,
            index,
            self.max_pixels,
        )?;
        let alpha_frame = match &mut self.alpha {
            Some((alpha_track, alpha_cfg, alpha_dec)) => {
                let alpha_data =
                    read_sample_from_reader(&mut self.reader, self.end, alpha_track, index)?;
                Some(decode_sample_frame(
                    alpha_cfg,
                    alpha_dec,
                    &alpha_data,
                    index,
                    self.max_pixels,
                )?)
            }
            None => None,
        };
        if convert {
            Ok(Some(frame_image(
                &frame,
                alpha_frame.as_ref(),
                &self.track,
                self.threads,
            )?))
        } else {
            Ok(None)
        }
    }

    fn rewind(&mut self, sample: usize) -> Result<(), ReadError> {
        let is_sync = |track: &Track, i: usize| track.samples[i].sync;
        let start = (0..=sample)
            .rev()
            .find(|&i| {
                is_sync(&self.track, i) && self.alpha.as_ref().is_none_or(|(t, _, _)| is_sync(t, i))
            })
            .ok_or(Error::Invalid("no keyframe before the frame"))?;
        self.decoder = new_sequence_decoder(
            &self.config,
            self.max_pixels,
            self.threads,
            self.control.as_ref(),
        )?;
        if let Some((_, alpha_cfg, alpha_dec)) = &mut self.alpha {
            *alpha_dec = new_sequence_decoder(
                alpha_cfg,
                self.max_pixels,
                self.threads,
                self.control.as_ref(),
            )?;
        }
        self.pending.clear();
        self.pending_pixels = 0;
        self.next = start;
        for _ in start..sample {
            self.decode_next(false)?;
        }
        Ok(())
    }
}

impl<R: Read + Seek> Iterator for TrackReader<R> {
    type Item = Result<Image, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let wanted = *self.order.get(self.shown)?;
            if let Some(pos) = self.pending.iter().position(|(i, _)| *i == wanted) {
                let (_, image) = self.pending.swap_remove(pos);
                self.pending_pixels -= u64::from(image.width) * u64::from(image.height);
                self.shown += 1;
                if let Some(c) = &self.control {
                    c.report(self.shown, self.order.len());
                }
                return Some(Ok(image));
            }
            if self.next >= self.track.samples.len() || self.rank[wanted] < self.rank[self.next] {
                if let Err(e) = self.rewind(wanted) {
                    self.shown = self.order.len();
                    return Some(Err(e));
                }
            }
            let sample = self.next;
            let image = match self.decode_next(self.rank[sample] != usize::MAX) {
                Ok(Some(img)) => img,
                Ok(None) => continue,
                Err(e) => {
                    self.shown = self.order.len();
                    return Some(Err(e));
                }
            };
            if sample == wanted {
                self.shown += 1;
                if let Some(c) = &self.control {
                    c.report(self.shown, self.order.len());
                }
                return Some(Ok(image));
            }
            let pixels = u64::from(image.width) * u64::from(image.height);
            if self.pending_pixels + pixels > self.max_pixels {
                self.shown = self.order.len();
                return Some(Err(Error::LimitExceeded(
                    "reorder buffer exceeds size limit",
                )
                .into()));
            }
            self.pending_pixels += pixels;
            self.pending.push((sample, image));
        }
    }
}

fn open_track_reader<R: Read + Seek>(
    mut reader: R,
    start_sample: usize,
    options: &Options,
    control: Option<DecodeControl>,
) -> Result<TrackReader<R>, ReadError> {
    if let Some(c) = &control {
        c.check()?;
    }
    format::refuse(&format::peek(&mut reader)?)?;
    let end = reader.seek(SeekFrom::End(0))?;
    let head = top_level_boxes(&mut reader, end, true)?;
    let track = main_track(&head)?.ok_or_else(no_sequence)?;
    let max_pixels = options.max_pixels_for::<u16>();
    check_track_size(&track, max_pixels)?;
    let threads = options.threads();
    let config = TrackConfig::from_track(&track, "sequence")?;
    let decoder = new_sequence_decoder(&config, max_pixels, threads, control.as_ref())?;
    let alpha_track = alpha_track(&head, &track)?;
    let order: Vec<usize> = track.presentation().into_iter().map(|(i, _)| i).collect();
    let mut rank = vec![usize::MAX; track.samples.len()];
    for (r, i) in track.display_order().into_iter().enumerate() {
        rank[i] = r;
    }
    let alpha = match alpha_track {
        Some(alpha_track) => {
            check_track_size(&alpha_track, max_pixels)?;
            let alpha_cfg = TrackConfig::from_track(&alpha_track, "alpha sequence")?;
            let mut alpha_dec =
                new_sequence_decoder(&alpha_cfg, max_pixels, threads, control.as_ref())?;
            if start_sample > 0 && !alpha_track.samples[start_sample].sync {
                let alpha_start = alpha_track.samples[..=start_sample]
                    .iter()
                    .rposition(|s| s.sync)
                    .ok_or(Error::Invalid("no keyframe before the alpha frame"))?;
                for i in alpha_start..start_sample {
                    if let Some(c) = &control {
                        c.check()?;
                    }
                    let data = read_sample_from_reader(&mut reader, end, &alpha_track, i)?;
                    decode_sample_frame(&alpha_cfg, &mut alpha_dec, &data, i, max_pixels)?;
                }
            }
            Some((alpha_track, alpha_cfg, alpha_dec))
        }
        None => None,
    };
    Ok(TrackReader {
        reader,
        end,
        track,
        config,
        decoder,
        alpha,
        next: start_sample,
        decoded: 0,
        order,
        rank,
        shown: 0,
        pending: Vec::new(),
        pending_pixels: 0,
        max_pixels,
        threads,
        control,
    })
}

/// Like [`decode_sequence`](crate::decode_sequence), streaming samples lazily from `reader`.
pub fn decode_sequence_reader<R: Read + Seek>(reader: R) -> Result<SequenceReader<R>, ReadError> {
    decode_sequence_reader_with_options(reader, &Options::default())
}

/// Like [`decode_sequence_with_options`](crate::decode_sequence_with_options), streaming samples
/// lazily from `reader`.
pub fn decode_sequence_reader_with_options<R: Read + Seek>(
    reader: R,
    options: &Options,
) -> Result<SequenceReader<R>, ReadError> {
    SequenceReader::open(reader, options, None)
}

/// Like [`decode_sequence_with_control`](crate::decode_sequence_with_control), streaming samples
/// lazily from `reader`.
pub fn decode_sequence_reader_with_control<R: Read + Seek>(
    reader: R,
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceReader<R>, ReadError> {
    SequenceReader::open(reader, options, Some(control))
}

/// Like [`decode_sequence_frame`](crate::decode_sequence_frame), reading only the keyframe-to-
/// target samples from `reader`.
pub fn decode_sequence_reader_frame<R: Read + Seek>(
    reader: R,
    index: usize,
) -> Result<Image, ReadError> {
    decode_sequence_reader_frame_with_options(reader, index, &Options::default())
}

/// Like [`decode_sequence_frame_with_options`](crate::decode_sequence_frame_with_options),
/// reading from `reader`.
pub fn decode_sequence_reader_frame_with_options<R: Read + Seek>(
    reader: R,
    index: usize,
    options: &Options,
) -> Result<Image, ReadError> {
    decode_sequence_reader_frame_inner(reader, index, options, None)
}

/// Like [`decode_sequence_frame_with_control`](crate::decode_sequence_frame_with_control),
/// reading from `reader`.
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
    mut reader: R,
    index: usize,
    options: &Options,
    control: Option<DecodeControl>,
) -> Result<Image, ReadError> {
    #[cfg(feature = "webp")]
    if let Some(bytes) = webp::read(&mut reader)? {
        let frame = webp::decode_frame(&bytes, index, options, control.as_ref())?;
        return Ok(frame.ok_or_else(no_sequence)?);
    }
    #[cfg(feature = "png")]
    if let Some(bytes) = png::read(&mut reader)? {
        let frame = png::decode_frame(&bytes, index, options, control.as_ref())?;
        return Ok(frame.ok_or_else(no_sequence)?);
    }
    let mut seq = open_track_reader(reader, 0, options, control)?;
    let target = *seq
        .order
        .get(index)
        .ok_or(Error::Invalid("frame index out of range"))?;
    let start = seq.track.samples[..=target]
        .iter()
        .rposition(|s| s.sync)
        .ok_or(Error::Invalid("no keyframe before the frame"))?;
    seq.next = start;
    seq.shown = index;
    seq.next()
        .unwrap_or_else(|| Err(Error::Invalid("frame missing from sequence").into()))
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
    format::refuse(&format::peek(&mut reader)?)?;
    let end = reader.seek(SeekFrom::End(0))?;
    let head = top_level_boxes(&mut reader, end, !require_primary)?;
    let plan = match HeifFile::parse(&head) {
        Ok(file) => plan_info_reads(&file, end)?,
        Err(parse_err) if !require_primary => {
            let info = crate::read_sequence_only_info(&head, |offset, len| {
                let mut data = vec![0; len];
                reader.seek(SeekFrom::Start(offset)).ok()?;
                reader.read_exact(&mut data).ok()?;
                Some(data)
            });
            return match info {
                Ok(Some(info)) => Ok(info),
                Ok(None) => Err(Error::from(parse_err).into()),
                Err(err) => Err(err.into()),
            };
        }
        Err(_) => return Err(parse_heif_head(&head, &mut reader, end).unwrap_err()),
    };
    let loaded = Loaded::from_plan(&mut reader, end, head, &plan, None)?;
    let loaded_file = loaded.file()?;
    let mut info = crate::item_info(&loaded_file, loaded_file.primary_id)?;
    if !require_primary {
        if crate::sequence::has_sequence_track(&loaded.buffer) {
            info.has_sequence = true;
            info.kind = crate::FileKind::Sequence;
        }
    }
    Ok(info)
}

/// The extents of the first `left` bytes of an item, in a file of `end` bytes.
fn first_bytes(extents: &[Extent], mut left: u64, end: u64) -> Vec<Extent> {
    let mut first = Vec::new();
    for e in extents {
        let to_end = end.saturating_sub(e.offset);
        let length = if e.length == 0 { to_end } else { e.length }.min(left);
        if length == 0 {
            break;
        }
        left -= length;
        first.push(Extent { length, ..*e });
    }
    first
}

/// What [`Need::Info`] reads: no more than the start of AV1 images.
fn plan_info_reads(file: &HeifFile<'_>, end: u64) -> Result<Vec<(ItemId, Vec<Extent>)>, Error> {
    let mut plan = plan_reads(file, Need::Info)?;
    for (id, extents) in &mut plan {
        if file.item(*id)?.item_type.0 == *b"av01" {
            *extents = first_bytes(extents, AV1_HEAD as u64, end);
        }
    }
    Ok(plan)
}

fn plan_reads(file: &HeifFile<'_>, need: Need) -> Result<Vec<(ItemId, Vec<Extent>)>, Error> {
    let wanted = wanted_items(file, need);
    plan_reads_for_items(file, &wanted)
}

fn plan_reads_for_items(
    file: &HeifFile<'_>,
    wanted: &[ItemId],
) -> Result<Vec<(ItemId, Vec<Extent>)>, Error> {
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
    /// Small derived-item descriptors (`grid`, `iovl`) needed for container info only, and AV1
    /// images whose colour matrix is only in their data.
    Info,
    /// The smallest embedded thumbnail (`thmb`) item and its metadata/auxiliary planes only.
    Thumbnail,
    /// The HDR gain map item (`tmap` or Apple `hdrgainmap`) and its metadata only.
    GainMap,
    /// Full HDR decoding: primary image, gain map (`tmap` or Apple `hdrgainmap`), and metadata.
    Hdr,
    /// Region HDR decoding: intersecting grid tiles of primary image plus gain map and metadata.
    HdrRegion(Region),
}

/// Parses `head`, turning a missing `meta` box on a sequence-only file into an explicit
/// [`Error::Unsupported`] pointing to the sequence API.
fn parse_heif_head<'a, R: Read + Seek>(
    head: &'a [u8],
    reader: &mut R,
    end: u64,
) -> Result<HeifFile<'a>, ReadError> {
    match HeifFile::parse(head) {
        Ok(file) => Ok(file),
        Err(heifer_isobmff::Error::MissingBox(box_type)) if box_type.0 == *b"meta" => {
            let with_moov = top_level_boxes(reader, end, true)?;
            if crate::sequence::has_sequence_track(&with_moov) {
                return Err(Error::Unsupported(
                    "file holds only an image sequence without a still primary image; \
                     use decode_sequence_reader or decode_sequence_reader_frame"
                        .into(),
                )
                .into());
            }
            Err(Error::from(heifer_isobmff::Error::MissingBox(box_type)).into())
        }
        Err(err) => Err(Error::from(err).into()),
    }
}

type ReadPlan = Vec<(ItemId, Vec<Extent>)>;

/// Geometry descriptors needed to plan regional reads on grids (including nested grids and
/// `tmap` bases whose first `dimg` input is a grid).
fn region_info_plan(file: &HeifFile<'_>, need: Need, end: u64) -> Result<Option<ReadPlan>, Error> {
    let primary_is_grid = file
        .item(file.primary_id)
        .is_ok_and(|it| it.item_type.0 == *b"grid");
    let tmap_ids: Vec<ItemId> = if matches!(need, Need::HdrRegion(_)) {
        file.items
            .iter()
            .filter(|item| item.item_type.0 == *b"tmap")
            .map(|item| item.id)
            .collect()
    } else {
        Vec::new()
    };
    let tmap_base_is_grid = tmap_ids.iter().any(|&id| {
        file.referenced_items(id, b"dimg")
            .first()
            .is_some_and(|&b| file.item(b).is_ok_and(|item| item.item_type.0 == *b"grid"))
    });
    if !primary_is_grid && !tmap_base_is_grid {
        return Ok(None);
    }

    let mut links = Links::new();
    for reference in &file.references {
        links.entry(reference.from).or_default().push(reference);
    }
    let mut info_ids = HashSet::new();
    add_image_items(file, &links, file.primary_id, true, &mut info_ids);
    for &tmap_id in &tmap_ids {
        if let Some(&base_id) = file.referenced_items(tmap_id, b"dimg").first()
            && base_id != file.primary_id
        {
            add_image_items(file, &links, base_id, true, &mut info_ids);
        }
    }
    info_ids.retain(|&id| {
        file.item(id)
            .is_ok_and(|item| matches!(&item.item_type.0, b"grid" | b"iovl"))
            || matrix_is_in_av1_data(file, id).unwrap_or(false)
    });
    info_ids.extend(tmap_ids);
    let mut pending: Vec<ItemId> = info_ids.iter().copied().collect();
    while let Some(id) = pending.pop() {
        for source in linked(&links, id, &[b"iloc"]) {
            if info_ids.insert(source) {
                pending.push(source);
            }
        }
    }
    let mut sorted: Vec<ItemId> = info_ids.into_iter().collect();
    sorted.sort_unstable();
    let mut plan = plan_reads_for_items(file, &sorted)?;
    for (id, extents) in &mut plan {
        if file.item(*id)?.item_type.0 == *b"av01" {
            *extents = first_bytes(extents, AV1_HEAD as u64, end);
        }
    }
    Ok(Some(plan))
}

/// The `ftyp` and `meta` boxes, followed by an `mdat` box holding the needed item data, and
/// where each needed item's extents now are.
struct Loaded {
    buffer: Vec<u8>,
    /// New extents of the items read from the file; other file-stored items are dropped.
    locations: HashMap<ItemId, Vec<Extent>>,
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
        format::refuse(&format::peek(&mut reader)?)?;
        let end = reader.seek(SeekFrom::End(0))?;
        let head = top_level_boxes(&mut reader, end, false)?;

        // `grid` descriptors live in `mdat` (not `meta`), so for `Need::Region` on a grid we
        // read only the tiny geometry descriptors first to find intersecting tiles, then keep
        // those descriptors in the final plan so nested grids and graph checks can inspect them.
        let plan = if matches!(need, Need::Region(_) | Need::HdrRegion(_)) {
            let info_plan = {
                let head_file = parse_heif_head(&head, &mut reader, end)?;
                region_info_plan(&head_file, need, end)?
            };
            if let Some(info_plan) = info_plan {
                let info_loaded =
                    Self::from_plan(&mut reader, end, head.clone(), &info_plan, control)?;
                let wanted = {
                    let info_file = info_loaded.file()?;
                    wanted_items(&info_file, need)
                };
                let head_file = parse_heif_head(&head, &mut reader, end)?;
                let mut plan = plan_reads_for_items(&head_file, &wanted)?;
                for (id, extents) in info_plan {
                    if wanted.binary_search(&id).is_err() {
                        plan.push((id, extents));
                    }
                }
                plan
            } else {
                let head_file = parse_heif_head(&head, &mut reader, end)?;
                plan_reads(&head_file, need)?
            }
        } else {
            let file = parse_heif_head(&head, &mut reader, end)?;
            plan_reads(&file, need)?
        };
        Self::from_plan(&mut reader, end, head, &plan, control)
    }

    fn from_plan<R: Read + Seek>(
        reader: &mut R,
        end: u64,
        head: Vec<u8>,
        plan: &[(ItemId, Vec<Extent>)],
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
        let mut missing = Vec::new();
        for (id, src_extents) in plan {
            if let Some(c) = control {
                c.check()?;
            }
            // Of a truncated copy. The image may not need the item: only using it is an error.
            let past_end = |e: &Extent| match e.offset.checked_add(e.length) {
                Some(stop) => stop > end,
                None => true,
            };
            if src_extents.iter().any(past_end) {
                missing.push(*id);
                continue;
            }
            let mut extents = Vec::with_capacity(src_extents.len());
            for e in src_extents {
                let length = if e.length == 0 {
                    end - e.offset
                } else {
                    e.length
                };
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
                extents.push(Extent {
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
        // Out of the buffer: reading them fails, as it does from a slice.
        let nowhere = Extent {
            offset: u64::MAX,
            length: 1,
            index: 0,
        };
        moved.extend(missing.into_iter().map(|id| (id, vec![nowhere])));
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

/// The `ftyp` and `meta` or `mini` (and optionally `moov`) boxes of the file, read whole; every other
/// top-level box is skipped. What is no box after one that describes the file ends it, as when
/// parsing a slice.
fn top_level_boxes<R: Read + Seek>(
    reader: &mut R,
    end: u64,
    include_moov: bool,
) -> Result<Vec<u8>, ReadError> {
    let mut head = Vec::new();
    let mut at = 0u64;
    let mut described = false;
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
                    if described {
                        break;
                    }
                    return Err(Error::Invalid("truncated box header").into());
                }
                reader.read_exact(&mut header[8..16])?;
                u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"))
            }
            n => u64::from(n),
        };
        let header_size =
            8 + if size32 == 1 { 8 } else { 0 } + if &kind == b"uuid" { 16 } else { 0 };
        if size < header_size || at.checked_add(size).is_none_or(|stop| stop > end) {
            // The data of a truncated copy: each item says whether its own is there.
            if described || (size >= header_size && &kind == b"mdat") {
                break;
            }
            return Err(Error::Invalid("top-level box size out of range").into());
        }
        described |= matches!(&kind, b"meta" | b"mini" | b"moov");
        let wanted = matches!(&kind, b"ftyp" | b"meta" | b"mini");
        if wanted || (include_moov && &kind == b"moov") {
            // A `mini` box holds the coded image too.
            if size > MAX_META && &kind != b"mini" {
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
        // Only the descriptors of derived images: no pixel data, but for AV1 images that need it.
        Need::Info => {
            add_image_items(file, &links, primary, true, &mut wanted);
            wanted.retain(|&id| {
                file.item(id)
                    .is_ok_and(|item| matches!(&item.item_type.0, b"grid" | b"iovl"))
                    || matrix_is_in_av1_data(file, id).unwrap_or(false)
            });
        }
        Need::GainMap => add_gain_map_items(file, &links, &mut wanted),
        Need::Metadata => add_metadata_items(file, primary, &mut wanted),
        Need::Thumbnail => {
            if let Some(id) = crate::smallest_thumbnail_id(file) {
                add_image_items(file, &links, id, true, &mut wanted);
                add_metadata_items(file, id, &mut wanted);
            }
        }
        Need::PrimaryImage => {
            add_image_items(file, &links, primary, true, &mut wanted);
            add_metadata_items(file, primary, &mut wanted);
        }
        Need::Region(region) => {
            add_region_items(file, &links, primary, region, &mut wanted);
            add_metadata_items(file, primary, &mut wanted);
        }
        Need::Hdr => {
            add_image_items(file, &links, primary, true, &mut wanted);
            add_gain_map_items(file, &links, &mut wanted);
            for id in tmap_item_ids(file) {
                add_image_items(file, &links, id, true, &mut wanted);
            }
            add_metadata_items(file, primary, &mut wanted);
        }
        Need::HdrRegion(region) => {
            add_region_items(file, &links, primary, region, &mut wanted);
            add_gain_map_items(file, &links, &mut wanted);
            let tmap_ids = tmap_item_ids(file);
            if tmap_ids.len() == 2 {
                let (base_id, map_id) = (tmap_ids[0], tmap_ids[1]);
                if base_id != primary {
                    add_region_items(file, &links, base_id, region, &mut wanted);
                }
                add_image_items(file, &links, map_id, true, &mut wanted);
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

/// What a region of an image needs: only some tiles of a grid and of its alpha plane.
fn add_region_items(
    file: &HeifFile<'_>,
    links: &Links<'_>,
    mut image: ItemId,
    region: Region,
    wanted: &mut HashSet<ItemId>,
) {
    let (mut grids, mut inputs) = (Vec::new(), Vec::new());
    for _ in 0..=MAX_DEPTH {
        let Ok(Some(plan)) = grid_region_plan(file, image, region) else {
            inputs.push(image);
            break;
        };
        grids.push(image);
        inputs.extend(plan.tile_ids);
        match plan.alpha {
            Some(alpha) => image = alpha,
            None => break,
        }
    }
    // Apart from the grids, whose auxiliary planes would come whole.
    let mut items = HashSet::new();
    add_items(file, links, inputs, true, &mut items);
    wanted.extend(items);
    wanted.extend(grids);
}

/// An image and, transitively, its inputs (`dimg`, `pred`) and with `planes` its auxiliary ones.
fn add_image_items(
    file: &HeifFile<'_>,
    links: &Links<'_>,
    root: ItemId,
    planes: bool,
    wanted: &mut HashSet<ItemId>,
) {
    add_items(file, links, vec![root], planes, wanted);
}

/// [`add_image_items`] of several images.
fn add_items(
    file: &HeifFile<'_>,
    links: &Links<'_>,
    mut pending: Vec<ItemId>,
    planes: bool,
    wanted: &mut HashSet<ItemId>,
) {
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

    #[cfg(feature = "encoder")]
    #[test]
    fn sequence_and_hdr_readers_match_in_memory() {
        // Verify HDR reader + HDR region reader on a real photo when fixtures are present.
        let pug_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/real/heif_other__pug.heic");
        if let Ok(pug_bytes) = std::fs::read(&pug_path) {
            let hdr_mem = crate::decode_hdr(&pug_bytes).unwrap();
            let hdr_rdr = decode_hdr_reader(std::io::Cursor::new(&pug_bytes)).unwrap();
            assert_eq!(hdr_mem.width, hdr_rdr.width);
            assert_eq!(hdr_mem.height, hdr_rdr.height);
            assert_eq!(hdr_mem.data, hdr_rdr.data);

            let region = Region::new(16, 16, 64, 48);
            let hdr_reg_mem = crate::decode_hdr_region(&pug_bytes, region).unwrap();
            let hdr_reg_rdr =
                decode_hdr_reader_region(std::io::Cursor::new(&pug_bytes), region).unwrap();
            assert_eq!(hdr_reg_mem.width, 64);
            assert_eq!(hdr_reg_mem.height, 48);
            assert_eq!(hdr_reg_mem.data, hdr_reg_rdr.data);

            // Verify DecodeControl cancellation on decode_hdr_with_control.
            let ctl = DecodeControl::new();
            ctl.cancel();
            assert!(matches!(
                crate::decode_hdr_with_control(
                    &pug_bytes,
                    &Options::default(),
                    APPLE_MAX_HEADROOM,
                    &ctl
                ),
                Err(Error::Cancelled)
            ));
        }

        // Verify streaming sequence reader on a generated .heics sequence.
        let mut pixels = vec![0u8; 32 * 32 * 4];
        for (i, b) in pixels.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17);
        }
        let img1 = crate::Image::new(
            32,
            32,
            8,
            false,
            pixels.iter().map(|&b| u16::from(b)).collect(),
        );
        let mut pixels2 = pixels;
        for b in &mut pixels2 {
            *b = b.wrapping_add(30);
        }
        let img2 = crate::Image::new(
            32,
            32,
            8,
            false,
            pixels2.iter().map(|&b| u16::from(b)).collect(),
        );
        let seq_bytes = crate::encode_sequence(
            &[img1, img2],
            &[0.1, 0.2],
            &crate::EncodeOptions::new().with_quality(80),
        )
        .unwrap();
        let info_mem = crate::read_sequence(&seq_bytes).unwrap().unwrap();
        let info_rdr = read_sequence_reader(std::io::Cursor::new(&seq_bytes))
            .unwrap()
            .unwrap();
        assert_eq!(info_mem, info_rdr);
        let frames_mem: Vec<_> = crate::decode_sequence(&seq_bytes)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let frames_rdr: Vec<_> = decode_sequence_reader(std::io::Cursor::new(&seq_bytes))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(frames_mem.len(), frames_rdr.len());
        for (a, b) in frames_mem.iter().zip(&frames_rdr) {
            assert_eq!(a.data, b.data);
        }
        let f1 = decode_sequence_reader_frame(std::io::Cursor::new(&seq_bytes), 1).unwrap();
        assert_eq!(f1.data, frames_mem[1].data);
    }
}
