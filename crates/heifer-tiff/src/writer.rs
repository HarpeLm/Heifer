//! Classic TIFF 6.0 writer: header, tags and IFD chain.

use crate::Metadata;
use crate::error::Error;
use crate::ifd::{Endian, write_u32};
use crate::tags::tag;

/// One page whose strips are already in the file.
pub(crate) struct PageData {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// 8, 16, or 32 for floating point.
    pub(crate) bits: u16,
    pub(crate) channels: u16,
    pub(crate) has_alpha: bool,
    pub(crate) compression: u16,
    pub(crate) predictor: u16,
    pub(crate) rows_per_strip: u32,
    pub(crate) offsets: Vec<u32>,
    pub(crate) byte_counts: Vec<u32>,
}

struct Tag {
    tag: u16,
    field_type: u16,
    count: usize,
    bytes: Vec<u8>,
}

const TYPE_BYTE: u16 = 1;
const TYPE_SHORT: u16 = 3;
const TYPE_LONG: u16 = 4;
const TYPE_UNDEFINED: u16 = 7;

/// The header, whose offset of the first IFD is still to fill.
pub(crate) fn start_file(endian: Endian) -> Vec<u8> {
    let mut out = match endian {
        Endian::Little => b"II".to_vec(),
        Endian::Big => b"MM".to_vec(),
    };
    push_u16(&mut out, 42, endian);
    push_u32(&mut out, 0, endian);
    out
}

/// Appends the IFDs of `pages`, and links them.
pub(crate) fn write_ifds(
    out: &mut Vec<u8>,
    endian: Endian,
    pages: &[PageData],
    metadata: &Metadata,
) -> Result<(), Error> {
    // Where the offset of the next IFD goes: first in the header.
    let mut link = 4;
    for page in pages {
        align2(out);
        let offset = u32::try_from(out.len()).map_err(|_| Error::Limits)?;
        write_u32(out, link, offset, endian)?;
        link = write_ifd(out, endian, &page_tags(page, metadata, endian))?;
    }
    Ok(())
}

/// The tags of a page, in ascending order.
fn page_tags(page: &PageData, metadata: &Metadata, endian: Endian) -> Vec<Tag> {
    let per_sample = |value| vec![value; usize::from(page.channels)];
    // BlackIsZero or RGB.
    let photometric = if page.channels < 3 { 1 } else { 2 };
    let short = |tag, values: &[u16]| short_tag(tag, values, endian);
    let long = |tag, values: &[u32]| long_tag(tag, values, endian);
    let mut tags = vec![
        long(tag::IMAGE_WIDTH, &[page.width]),
        long(tag::IMAGE_LENGTH, &[page.height]),
        short(tag::BITS_PER_SAMPLE, &per_sample(page.bits)),
        short(tag::COMPRESSION, &[page.compression]),
        short(tag::PHOTOMETRIC_INTERPRETATION, &[photometric]),
        long(tag::STRIP_OFFSETS, &page.offsets),
        short(tag::ORIENTATION, &[1]),
        short(tag::SAMPLES_PER_PIXEL, &[page.channels]),
        long(tag::ROWS_PER_STRIP, &[page.rows_per_strip]),
        long(tag::STRIP_BYTE_COUNTS, &page.byte_counts),
        short(tag::PLANAR_CONFIGURATION, &[1]),
    ];
    if page.predictor != 1 {
        tags.push(short(tag::PREDICTOR, &[page.predictor]));
    }
    if page.has_alpha {
        // Unassociated (straight) alpha.
        tags.push(short(tag::EXTRA_SAMPLES, &[2]));
    }
    if page.bits == 32 {
        // IEEE floating point.
        tags.push(short(tag::SAMPLE_FORMAT, &per_sample(3)));
    }
    let blobs = [
        (tag::XMP, TYPE_BYTE, &metadata.xmp),
        (tag::ICC_PROFILE, TYPE_UNDEFINED, &metadata.icc),
    ];
    for (tag, field_type, blob) in blobs {
        if let Some(bytes) = blob {
            tags.push(Tag {
                tag,
                field_type,
                count: bytes.len(),
                bytes: bytes.clone(),
            });
        }
    }
    tags
}

fn write_ifd(out: &mut Vec<u8>, endian: Endian, tags: &[Tag]) -> Result<usize, Error> {
    let count = u16::try_from(tags.len()).map_err(|_| Error::InvalidImage("too many tags"))?;
    push_u16(out, count, endian);
    let mut external: Vec<(usize, &[u8])> = Vec::new();
    for tag in tags {
        let tag_count =
            u32::try_from(tag.count).map_err(|_| Error::InvalidImage("too many tag values"))?;
        push_u16(out, tag.tag, endian);
        push_u16(out, tag.field_type, endian);
        push_u32(out, tag_count, endian);
        if tag.bytes.len() <= 4 {
            out.extend_from_slice(&tag.bytes);
            out.resize(out.len() + (4 - tag.bytes.len()), 0);
        } else {
            let position = out.len();
            push_u32(out, 0, endian);
            external.push((position, &tag.bytes));
        }
    }
    let next_position = out.len();
    push_u32(out, 0, endian);
    for (position, bytes) in external {
        align2(out);
        let offset = u32::try_from(out.len()).map_err(|_| Error::Limits)?;
        write_u32(out, position, offset, endian)?;
        out.extend_from_slice(bytes);
    }
    Ok(next_position)
}

fn short_tag(tag: u16, values: &[u16], endian: Endian) -> Tag {
    let mut bytes = Vec::with_capacity(values.len() * 2);
    for &value in values {
        push_u16(&mut bytes, value, endian);
    }
    Tag {
        tag,
        field_type: TYPE_SHORT,
        count: values.len(),
        bytes,
    }
}

fn long_tag(tag: u16, values: &[u32], endian: Endian) -> Tag {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &value in values {
        push_u32(&mut bytes, value, endian);
    }
    Tag {
        tag,
        field_type: TYPE_LONG,
        count: values.len(),
        bytes,
    }
}

fn push_u16(out: &mut Vec<u8>, value: u16, endian: Endian) {
    let bytes = match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    };
    out.extend_from_slice(&bytes);
}

fn push_u32(out: &mut Vec<u8>, value: u32, endian: Endian) {
    let bytes = match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    };
    out.extend_from_slice(&bytes);
}

fn align2(out: &mut Vec<u8>) {
    if out.len() % 2 != 0 {
        out.push(0);
    }
}
