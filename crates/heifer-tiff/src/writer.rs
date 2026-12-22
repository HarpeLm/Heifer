//! Classic TIFF 6.0 writer: header, tags and IFD chain.

use crate::Metadata;
use crate::error::Error;
use crate::ifd::{Endian, write_u32};
use crate::metadata;
use crate::tags::tag;

/// One page whose strips are already in the file.
pub(crate) struct PageData {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bits: u16,
    /// The SampleFormat tag.
    pub(crate) format: u16,
    pub(crate) channels: u16,
    pub(crate) colours: u16,
    /// The channel that is alpha.
    pub(crate) alpha: Option<usize>,
    pub(crate) compression: u16,
    pub(crate) predictor: u16,
    pub(crate) rows_per_strip: u32,
    pub(crate) offsets: Vec<u32>,
    pub(crate) byte_counts: Vec<u32>,
}

/// A tag to write.
#[derive(Clone)]
pub(crate) struct Tag {
    pub(crate) tag: u16,
    pub(crate) field_type: u16,
    pub(crate) count: usize,
    pub(crate) value: Value,
}

#[derive(Clone)]
pub(crate) enum Value {
    /// In the byte order of the file.
    Bytes(Vec<u8>),
    /// The offset of a directory with these tags.
    Directory(Vec<Tag>),
}

const TYPE_ASCII: u16 = 2;
const TYPE_SHORT: u16 = 3;
const TYPE_LONG: u16 = 4;
const TYPE_RATIONAL: u16 = 5;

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
    let metadata = metadata::to_tags(metadata, endian)?;
    // Where the offset of the next IFD goes: first in the header.
    let mut link = 4;
    for page in pages {
        let (offset, next) = write_ifd(out, endian, &page_tags(page, &metadata, endian))?;
        write_u32(out, link, offset, endian)?;
        link = next;
    }
    Ok(())
}

/// Appends the only IFD of a file.
pub(crate) fn write_first_ifd(
    out: &mut Vec<u8>,
    endian: Endian,
    tags: &[Tag],
) -> Result<(), Error> {
    let (offset, _) = write_ifd(out, endian, tags)?;
    write_u32(out, 4, offset, endian)
}

/// The tags of a page.
fn page_tags(page: &PageData, metadata: &[Tag], endian: Endian) -> Vec<Tag> {
    let per_sample = |value| vec![value; usize::from(page.channels)];
    // BlackIsZero or RGB.
    let photometric = if page.colours < 3 { 1 } else { 2 };
    let short = |tag, values: &[u16]| short_tag(tag, values, endian);
    let long = |tag, values: &[u32]| long_tag(tag, values, endian);
    let mut tags = vec![
        long(tag::IMAGE_WIDTH, &[page.width]),
        long(tag::IMAGE_LENGTH, &[page.height]),
        short(tag::BITS_PER_SAMPLE, &per_sample(page.bits)),
        short(tag::COMPRESSION, &[page.compression]),
        short(tag::PHOTOMETRIC_INTERPRETATION, &[photometric]),
        long(tag::STRIP_OFFSETS, &page.offsets),
        short(tag::SAMPLES_PER_PIXEL, &[page.channels]),
        long(tag::ROWS_PER_STRIP, &[page.rows_per_strip]),
        long(tag::STRIP_BYTE_COUNTS, &page.byte_counts),
        short(tag::PLANAR_CONFIGURATION, &[1]),
    ];
    if page.predictor != 1 {
        tags.push(short(tag::PREDICTOR, &[page.predictor]));
    }
    // Unassociated (straight) alpha, or a channel without a meaning.
    let kind = |channel: u16| {
        if page.alpha == Some(channel.into()) {
            2
        } else {
            0
        }
    };
    let others: Vec<u16> = (page.colours..page.channels).map(kind).collect();
    if !others.is_empty() {
        tags.push(short(tag::EXTRA_SAMPLES, &others));
    }
    if page.format != 1 {
        tags.push(short(tag::SAMPLE_FORMAT, &per_sample(page.format)));
    }
    if metadata.iter().all(|tag| tag.tag != tag::ORIENTATION) {
        tags.push(short(tag::ORIENTATION, &[1]));
    }
    tags.extend_from_slice(metadata);
    tags
}

/// Appends an IFD, its directories and its values. Gives its offset, and where the offset of the
/// next one goes.
fn write_ifd(out: &mut Vec<u8>, endian: Endian, tags: &[Tag]) -> Result<(u32, usize), Error> {
    let position = |out: &mut Vec<u8>| {
        if out.len() % 2 != 0 {
            out.push(0);
        }
        u32::try_from(out.len()).map_err(|_| Error::Limits)
    };
    let mut values = Vec::with_capacity(tags.len());
    for tag in tags {
        let mut bytes = match &tag.value {
            Value::Bytes(bytes) => bytes.clone(),
            Value::Directory(tags) => {
                let (offset, _) = write_ifd(out, endian, tags)?;
                long_bytes(&[offset], endian)
            }
        };
        if bytes.len() > 4 {
            let offset = position(out)?;
            out.extend_from_slice(&bytes);
            bytes = long_bytes(&[offset], endian);
        }
        bytes.resize(4, 0);
        values.push((tag, bytes));
    }
    values.sort_by_key(|(tag, _)| tag.tag);

    let start = position(out)?;
    let count = u16::try_from(tags.len()).map_err(|_| Error::InvalidImage("too many tags"))?;
    push_u16(out, count, endian);
    for (tag, value) in values {
        let count =
            u32::try_from(tag.count).map_err(|_| Error::InvalidImage("too many tag values"))?;
        push_u16(out, tag.tag, endian);
        push_u16(out, tag.field_type, endian);
        push_u32(out, count, endian);
        out.extend_from_slice(&value);
    }
    let next = out.len();
    push_u32(out, 0, endian);
    Ok((start, next))
}

pub(crate) fn short_tag(tag: u16, values: &[u16], endian: Endian) -> Tag {
    let mut bytes = Vec::with_capacity(values.len() * 2);
    for &value in values {
        push_u16(&mut bytes, value, endian);
    }
    Tag {
        tag,
        field_type: TYPE_SHORT,
        count: values.len(),
        value: Value::Bytes(bytes),
    }
}

fn long_tag(tag: u16, values: &[u32], endian: Endian) -> Tag {
    Tag {
        tag,
        field_type: TYPE_LONG,
        count: values.len(),
        value: Value::Bytes(long_bytes(values, endian)),
    }
}

pub(crate) fn rational_tag(tag: u16, value: (u32, u32), endian: Endian) -> Tag {
    Tag {
        tag,
        field_type: TYPE_RATIONAL,
        count: 1,
        value: Value::Bytes(long_bytes(&[value.0, value.1], endian)),
    }
}

pub(crate) fn ascii_tag(tag: u16, text: &str) -> Tag {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    Tag {
        tag,
        field_type: TYPE_ASCII,
        count: bytes.len(),
        value: Value::Bytes(bytes),
    }
}

fn long_bytes(values: &[u32], endian: Endian) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &value in values {
        push_u32(&mut bytes, value, endian);
    }
    bytes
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
