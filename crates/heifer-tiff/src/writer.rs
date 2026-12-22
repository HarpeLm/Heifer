//! Tags, IFD chains and headers of the files to write, classic or BigTIFF.

use crate::error::Error;
use crate::ifd::{Endian, Kind};
use crate::tags::tag;

/// One page whose strips or tiles are already in the file.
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
    pub(crate) photometric: u16,
    pub(crate) compression: u16,
    pub(crate) predictor: u16,
    pub(crate) tiled: bool,
    /// Size of a tile, or of a strip.
    pub(crate) chunk_width: u32,
    pub(crate) chunk_height: u32,
    pub(crate) jpeg_tables: Option<Vec<u8>>,
    pub(crate) offsets: Vec<u64>,
    pub(crate) byte_counts: Vec<u64>,
    pub(crate) metadata: Vec<Tag>,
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
const TYPE_UNDEFINED: u16 = 7;
/// The types of BigTIFF.
const TYPE_LONG8: u16 = 16;
const TYPE_IFD8: u16 = 18;

/// The size of the longest header: every file leaves this room for it.
pub(crate) const HEADER_SIZE: usize = 16;

/// The header of a file.
pub(crate) fn header(endian: Endian, kind: Kind, first_ifd: u64) -> Result<Vec<u8>, Error> {
    let mut out = match endian {
        Endian::Little => b"II".to_vec(),
        Endian::Big => b"MM".to_vec(),
    };
    match kind {
        Kind::Classic => push_u16(&mut out, 42, endian),
        Kind::Big => {
            // The size of the offsets.
            for value in [43, 8, 0] {
                push_u16(&mut out, value, endian);
            }
        }
    }
    push_number(&mut out, first_ifd, endian, kind)?;
    Ok(out)
}

/// A file with a single IFD and no image, as EXIF data are.
pub(crate) fn standalone(endian: Endian, tags: &[Tag]) -> Result<Vec<u8>, Error> {
    let mut out = vec![0; 8];
    let (first, _) = write_ifd(&mut out, 0, endian, Kind::Classic, tags)?;
    out[..8].copy_from_slice(&header(endian, Kind::Classic, first)?);
    Ok(out)
}

/// Appends the IFDs of `pages`, linked, to `out`, whose first byte is at `base` in the file. The
/// file becomes a BigTIFF one if it has to, or if `big` asks for it. Gives the header.
pub(crate) fn write_ifds(
    out: &mut Vec<u8>,
    base: u64,
    endian: Endian,
    big: bool,
    pages: &[PageData],
) -> Result<Vec<u8>, Error> {
    let length = out.len();
    if !big {
        match write_chain(out, base, endian, Kind::Classic, pages) {
            // An offset does not fit in 32 bits.
            Err(Error::Limits) => out.truncate(length),
            result => return result,
        }
    }
    write_chain(out, base, endian, Kind::Big, pages)
}

fn write_chain(
    out: &mut Vec<u8>,
    base: u64,
    endian: Endian,
    kind: Kind,
    pages: &[PageData],
) -> Result<Vec<u8>, Error> {
    let mut first = 0;
    // Where the offset of the next IFD goes.
    let mut link = None;
    for page in pages {
        let tags = page_tags(page, endian, kind)?;
        let (offset, next) = write_ifd(out, base, endian, kind, &tags)?;
        if let Some(link) = link {
            let mut bytes = Vec::new();
            push_number(&mut bytes, offset, endian, kind)?;
            out[link..link + bytes.len()].copy_from_slice(&bytes);
        } else {
            first = offset;
        }
        link = Some(next);
    }
    header(endian, kind, first)
}

/// The tags of a page.
fn page_tags(page: &PageData, endian: Endian, kind: Kind) -> Result<Vec<Tag>, Error> {
    let per_sample = |value| vec![value; usize::from(page.channels)];
    let short = |tag, values: &[u16]| short_tag(tag, values, endian);
    let long = |tag, value: u32| {
        let mut bytes = Vec::new();
        push_u32(&mut bytes, value, endian);
        Tag {
            tag,
            field_type: TYPE_LONG,
            count: 1,
            value: Value::Bytes(bytes),
        }
    };
    let locations = |tag, values: &[u64]| {
        let mut bytes = Vec::with_capacity(values.len() * kind.inline_size());
        for &value in values {
            push_number(&mut bytes, value, endian, kind)?;
        }
        Ok::<_, Error>(Tag {
            tag,
            field_type: match kind {
                Kind::Classic => TYPE_LONG,
                Kind::Big => TYPE_LONG8,
            },
            count: values.len(),
            value: Value::Bytes(bytes),
        })
    };
    let mut tags = vec![
        long(tag::IMAGE_WIDTH, page.width),
        long(tag::IMAGE_LENGTH, page.height),
        short(tag::BITS_PER_SAMPLE, &per_sample(page.bits)),
        short(tag::COMPRESSION, &[page.compression]),
        short(tag::PHOTOMETRIC_INTERPRETATION, &[page.photometric]),
        short(tag::SAMPLES_PER_PIXEL, &[page.channels]),
        short(tag::PLANAR_CONFIGURATION, &[1]),
    ];
    if page.tiled {
        tags.push(long(tag::TILE_WIDTH, page.chunk_width));
        tags.push(long(tag::TILE_LENGTH, page.chunk_height));
        tags.push(locations(tag::TILE_OFFSETS, &page.offsets)?);
        tags.push(locations(tag::TILE_BYTE_COUNTS, &page.byte_counts)?);
    } else {
        tags.push(long(tag::ROWS_PER_STRIP, page.chunk_height));
        tags.push(locations(tag::STRIP_OFFSETS, &page.offsets)?);
        tags.push(locations(tag::STRIP_BYTE_COUNTS, &page.byte_counts)?);
    }
    if page.predictor != 1 {
        tags.push(short(tag::PREDICTOR, &[page.predictor]));
    }
    if let Some(tables) = &page.jpeg_tables {
        tags.push(Tag {
            tag: tag::JPEG_TABLES,
            field_type: TYPE_UNDEFINED,
            count: tables.len(),
            value: Value::Bytes(tables.clone()),
        });
    }
    if page.photometric == 6 {
        tags.push(short(tag::YCBCR_SUBSAMPLING, &[2, 2]));
    }
    // Unassociated (straight) alpha, or a channel without a meaning.
    let meaning = |channel: u16| {
        if page.alpha == Some(channel.into()) {
            2
        } else {
            0
        }
    };
    let others: Vec<u16> = (page.colours..page.channels).map(meaning).collect();
    if !others.is_empty() {
        tags.push(short(tag::EXTRA_SAMPLES, &others));
    }
    if page.format != 1 {
        tags.push(short(tag::SAMPLE_FORMAT, &per_sample(page.format)));
    }
    if page.metadata.iter().all(|tag| tag.tag != tag::ORIENTATION) {
        tags.push(short(tag::ORIENTATION, &[1]));
    }
    tags.extend_from_slice(&page.metadata);
    Ok(tags)
}

/// Appends an IFD, its directories and its values. Gives its offset in the file, and where the
/// offset of the next one goes in `out`.
fn write_ifd(
    out: &mut Vec<u8>,
    base: u64,
    endian: Endian,
    kind: Kind,
    tags: &[Tag],
) -> Result<(u64, usize), Error> {
    let position = |out: &mut Vec<u8>| {
        if (base + out.len() as u64) % 2 != 0 {
            out.push(0);
        }
        base + out.len() as u64
    };
    let offset_bytes = |offset| {
        let mut bytes = Vec::new();
        push_number(&mut bytes, offset, endian, kind)?;
        Ok::<_, Error>(bytes)
    };
    let inline_size = kind.inline_size();
    let mut values = Vec::with_capacity(tags.len());
    for tag in tags {
        let mut field_type = tag.field_type;
        let mut bytes = match &tag.value {
            Value::Bytes(bytes) if bytes.len() > inline_size => {
                let offset = position(out);
                out.extend_from_slice(bytes);
                offset_bytes(offset)?
            }
            Value::Bytes(bytes) => bytes.clone(),
            Value::Directory(tags) => {
                if kind == Kind::Big {
                    field_type = TYPE_IFD8;
                }
                let (offset, _) = write_ifd(out, base, endian, kind, tags)?;
                offset_bytes(offset)?
            }
        };
        bytes.resize(inline_size, 0);
        values.push((tag.tag, field_type, tag.count, bytes));
    }
    values.sort_by_key(|&(tag, ..)| tag);

    let start = position(out);
    match kind {
        Kind::Classic => {
            let count = u16::try_from(tags.len());
            let count = count.map_err(|_| Error::InvalidImage("too many tags"))?;
            push_u16(out, count, endian);
        }
        Kind::Big => push_number(out, tags.len() as u64, endian, kind)?,
    }
    for (tag, field_type, count, value) in values {
        push_u16(out, tag, endian);
        push_u16(out, field_type, endian);
        push_number(out, count as u64, endian, kind)?;
        out.extend_from_slice(&value);
    }
    let next = out.len();
    push_number(out, 0, endian, kind)?;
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

pub(crate) fn rational_tag(tag: u16, value: (u32, u32), endian: Endian) -> Tag {
    let mut bytes = Vec::with_capacity(8);
    push_u32(&mut bytes, value.0, endian);
    push_u32(&mut bytes, value.1, endian);
    Tag {
        tag,
        field_type: TYPE_RATIONAL,
        count: 1,
        value: Value::Bytes(bytes),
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

fn push_u16(out: &mut Vec<u8>, value: u16, endian: Endian) {
    out.extend_from_slice(&match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    });
}

fn push_u32(out: &mut Vec<u8>, value: u32, endian: Endian) {
    out.extend_from_slice(&match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    });
}

/// Writes a count or an offset: 32 bits, or 64 in BigTIFF.
fn push_number(out: &mut Vec<u8>, value: u64, endian: Endian, kind: Kind) -> Result<(), Error> {
    match (kind, endian) {
        (Kind::Classic, _) => {
            push_u32(
                out,
                u32::try_from(value).map_err(|_| Error::Limits)?,
                endian,
            );
        }
        (Kind::Big, Endian::Little) => out.extend_from_slice(&value.to_le_bytes()),
        (Kind::Big, Endian::Big) => out.extend_from_slice(&value.to_be_bytes()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ifd::Tiff;

    #[test]
    fn files_of_more_than_4_gib_are_bigtiff_ones() {
        for (base, magic) in [(1 << 31, 42), ((1 << 32) + 5, 43)] {
            let page = || PageData {
                width: 1,
                height: 2,
                bits: 8,
                format: 1,
                channels: 1,
                colours: 1,
                alpha: None,
                photometric: 1,
                compression: 1,
                predictor: 1,
                tiled: false,
                chunk_width: 1,
                chunk_height: 1,
                jpeg_tables: None,
                offsets: vec![16, base - 1],
                byte_counts: vec![1; 2],
                metadata: Vec::new(),
            };
            let pages = [page(), page()];
            let mut out = Vec::new();
            let header = write_ifds(&mut out, base, Endian::Little, false, &pages).unwrap();
            assert_eq!(header[2], magic);
            let first = match magic {
                42 => u64::from(u32::from_le_bytes(header[4..].try_into().unwrap())),
                _ => u64::from_le_bytes(header[8..].try_into().unwrap()),
            };
            assert!(first > base && first % 2 == 0);

            // The same directories without the image, for which there would be no room.
            out.clear();
            let mut file = write_ifds(&mut out, 16, Endian::Little, magic == 43, &pages).unwrap();
            file.resize(HEADER_SIZE, 0);
            file.append(&mut out);
            let source = file.as_slice();
            assert_eq!(Tiff::parse(&source).unwrap().page_count(), Ok(2));
        }
    }
}
