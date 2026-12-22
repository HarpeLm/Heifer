//! Classic TIFF 6.0 writer: header, strips, tags and IFD chain.

use crate::error::Error;
use crate::ifd::{Endian, write_u32};

/// One page ready to be placed in a classic TIFF file.
pub(crate) struct PageData {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bits: u16,
    pub(crate) samples: u16,
    pub(crate) has_alpha: bool,
    pub(crate) compression: u16,
    pub(crate) predictor: u16,
    pub(crate) rows_per_strip: u32,
    pub(crate) strips: Vec<Vec<u8>>,
}

struct Tag {
    tag: u16,
    field_type: u16,
    count: usize,
    bytes: Vec<u8>,
}

const TYPE_SHORT: u16 = 3;
const TYPE_LONG: u16 = 4;

pub(crate) fn write_classic(endian: Endian, pages: &[PageData]) -> Result<Vec<u8>, Error> {
    if pages.is_empty() {
        return Err(Error::InvalidImage("no pages to encode"));
    }
    for page in pages {
        if page.width == 0 || page.height == 0 {
            return Err(Error::InvalidImage("width and height must be non-zero"));
        }
        if !matches!(page.bits, 8 | 16) {
            return Err(Error::InvalidImage(
                "only 8- and 16-bit samples are written",
            ));
        }
        if !matches!(page.samples, 3 | 4) || page.has_alpha != (page.samples == 4) {
            return Err(Error::InvalidImage("expected RGB or RGBA samples"));
        }
        if page.rows_per_strip == 0 {
            return Err(Error::InvalidImage("rows per strip must be non-zero"));
        }
        let expected = u64::from(div_ceil(page.height, page.rows_per_strip));
        if page.strips.len() as u64 != expected {
            return Err(Error::InvalidImage(
                "strip count does not match rows per strip",
            ));
        }
    }

    let mut out = Vec::new();
    out.extend_from_slice(match endian {
        Endian::Little => b"II",
        Endian::Big => b"MM",
    });
    push_u16(&mut out, 42, endian);
    push_u32(&mut out, 0, endian);

    let mut layouts = Vec::with_capacity(pages.len());
    for page in pages {
        let mut offsets = Vec::with_capacity(page.strips.len());
        let mut counts = Vec::with_capacity(page.strips.len());
        for strip in &page.strips {
            align2(&mut out);
            let offset = u32::try_from(out.len()).map_err(|_| Error::Limits)?;
            let count = u32::try_from(strip.len()).map_err(|_| Error::Limits)?;
            offsets.push(offset);
            counts.push(count);
            out.extend_from_slice(strip);
        }
        layouts.push((offsets, counts));
    }

    let mut previous_next = None;
    for (index, (page, (offsets, counts))) in pages.iter().zip(&layouts).enumerate() {
        align2(&mut out);
        let ifd_offset = u32::try_from(out.len()).map_err(|_| Error::Limits)?;
        let patch = if index == 0 {
            4
        } else {
            previous_next.unwrap_or(0)
        };
        write_u32(&mut out, patch, ifd_offset, endian)
            .map_err(|_| Error::InvalidImage("internal TIFF layout error"))?;
        let tags = page_tags(page, offsets, counts, endian);
        previous_next = Some(write_ifd(&mut out, endian, &tags)?);
    }
    Ok(out)
}

fn page_tags(page: &PageData, offsets: &[u32], counts: &[u32], endian: Endian) -> Vec<Tag> {
    let bits = vec![page.bits; usize::from(page.samples)];
    let mut tags = vec![
        long_tag(256, &[page.width], endian),
        long_tag(257, &[page.height], endian),
        short_tag(258, &bits, endian),
        short_tag(259, &[page.compression], endian),
        short_tag(262, &[2], endian), // PhotometricInterpretation: RGB
        long_tag(273, offsets, endian),
        short_tag(274, &[1], endian), // Orientation: top-left
        short_tag(277, &[page.samples], endian),
        long_tag(278, &[page.rows_per_strip], endian),
        long_tag(279, counts, endian),
        short_tag(284, &[1], endian), // PlanarConfiguration: chunky
    ];
    if page.predictor == 2 {
        tags.push(short_tag(317, &[2], endian));
    }
    if page.has_alpha {
        // ExtraSamples 2: unassociated (straight) alpha.
        tags.push(short_tag(338, &[2], endian));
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
        write_u32(out, position, offset, endian)
            .map_err(|_| Error::InvalidImage("internal TIFF layout error"))?;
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

fn div_ceil(value: u32, divisor: u32) -> u32 {
    value / divisor + u32::from(value % divisor != 0)
}
