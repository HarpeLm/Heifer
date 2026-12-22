//! Old JPEG files (compression 6): what TIFF 6.0 described, and TIFF technical note 2 replaced.
//!
//! Some hold a whole JPEG stream; in the other ones, the strips only have the coefficients. For
//! those, a header with the rest makes a stream that the JPEG decoder reads.

use crate::error::Error;
use crate::ifd::{Ifd, Tiff};
use crate::tags::tag;

/// Where the image is.
pub(crate) enum Source {
    /// A stream of the whole image, at this offset and of this length.
    Stream(u64, u64),
    /// The strips or tiles, each after this header.
    Chunks(Header),
}

/// What comes before the coefficients of each strip or tile.
#[derive(Default)]
pub(crate) struct Header {
    bytes: Vec<u8>,
    /// Where the number of rows is.
    height: usize,
}

impl Header {
    /// The stream of a strip or tile of `rows` rows.
    pub(crate) fn stream(&self, rows: usize, coefficients: &[u8]) -> Result<Vec<u8>, Error> {
        let mut stream = [&self.bytes, coefficients].concat();
        let rows = u16::try_from(rows).map_err(|_| Error::Limits)?;
        stream
            .get_mut(self.height..self.height + 2)
            .ok_or(Error::Decompression)?
            .copy_from_slice(&rows.to_be_bytes());
        Ok(stream)
    }
}

/// The longest stream: this form of JPEG is from the time of small files.
const MAX_STREAM: usize = 1 << 28;

/// Finds the image. `width` is that of a strip or tile, and `sampling` the number of luma samples
/// for each chroma sample.
pub(crate) fn locate(
    tiff: &Tiff<'_>,
    ifd: &Ifd,
    width: u32,
    channels: usize,
    sampling: (usize, usize),
) -> Result<Source, Error> {
    let values = |tag, name| match ifd.entry(tag) {
        Some(entry) => entry.u64_values(tiff.source, tiff.endian, name),
        None => Ok(Vec::new()),
    };
    // 1 is the sequential process, and 14 the lossless one.
    if values(tag::JPEG_PROC, "JPEGProc")?
        .first()
        .is_some_and(|&process| process != 1)
    {
        return Err(Error::UnsupportedCompression(6));
    }
    if let Some(&offset) = values(tag::JPEG_INTERCHANGE_FORMAT, "JPEGInterchangeFormat")?.first()
        && let Ok(stream) = tiff.source.read_at_most(offset, MAX_STREAM)
    {
        let length = values(
            tag::JPEG_INTERCHANGE_FORMAT_LENGTH,
            "JPEGInterchangeFormatLength",
        )?;
        let length = length.first().map_or(stream.len(), |&length| {
            stream
                .len()
                .min(usize::try_from(length).unwrap_or(usize::MAX))
        });
        if let Some((height, end)) = parse(&stream[..length]) {
            // Two bytes are the marker that ends the stream.
            if end + 2 < length {
                // The length is often wrong, but the stream says itself where it ends.
                return Ok(Source::Stream(offset, stream.len() as u64));
            }
            return Ok(Source::Chunks(Header {
                bytes: stream[..end].to_vec(),
                height,
            }));
        }
    }

    // Each component has the offset of its tables.
    let table = |tag, name, component: usize| {
        let offset = *values(tag, name)?
            .get(component)
            .ok_or(Error::MissingTag(name))?;
        // At most 16 counts and 256 values.
        let table = tiff.source.read_at_most(offset, 272);
        table.map_err(|_| Error::InvalidTag(name))
    };
    let mut bytes = vec![0xFF, 0xD8];
    let mut segment = |marker, content: &[u8]| {
        bytes.extend([0xFF, marker]);
        bytes.extend((content.len() as u16 + 2).to_be_bytes());
        bytes.extend(content);
        bytes.len() - content.len()
    };
    if channels > 4 {
        return Err(Error::UnsupportedSamplesPerPixel(channels as u16));
    }
    let mut frame = vec![8, 0, 0];
    let width = u16::try_from(width).map_err(|_| Error::Limits)?;
    frame.extend(width.to_be_bytes());
    frame.push(channels as u8);
    let mut scan = vec![channels as u8];
    for index in 0..channels {
        let number = index as u8;
        let quantization = table(tag::JPEG_Q_TABLES, "JPEGQTables", index)?;
        let quantization = quantization
            .first_chunk::<64>()
            .ok_or(Error::InvalidTag("JPEGQTables"))?;
        segment(0xDB, &[&[number], quantization.as_slice()].concat());
        for (class, tag, name) in [
            (0, tag::JPEG_DC_TABLES, "JPEGDCTables"),
            (1, tag::JPEG_AC_TABLES, "JPEGACTables"),
        ] {
            let codes = table(tag, name, index)?;
            let counts = codes.first_chunk::<16>().ok_or(Error::InvalidTag(name))?;
            let total: usize = counts.iter().map(|&count| usize::from(count)).sum();
            let codes = codes.get(..16 + total).ok_or(Error::InvalidTag(name))?;
            segment(0xC4, &[&[class << 4 | number], codes].concat());
        }
        let (horizontal, vertical) = if index == 0 { sampling } else { (1, 1) };
        frame.extend([number, (horizontal << 4 | vertical) as u8, number]);
        scan.extend([number, number << 4 | number]);
    }
    if let Some(&interval) = values(tag::JPEG_RESTART_INTERVAL, "JPEGRestartInterval")?.first() {
        segment(0xDD, &(interval as u16).to_be_bytes());
    }
    let height = segment(0xC0, &frame) + 1;
    scan.extend([0, 63, 0]);
    segment(0xDA, &scan);
    Ok(Source::Chunks(Header { bytes, height }))
}

/// Finds in a stream where the height of its frame is, and where its coefficients start.
fn parse(stream: &[u8]) -> Option<(usize, usize)> {
    let mut at = 2;
    let mut height = None;
    if !stream.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    loop {
        let &[0xFF, marker, high, low] = stream.get(at..at + 4)?.first_chunk()? else {
            return None;
        };
        let end = at + 2 + usize::from(u16::from_be_bytes([high, low]));
        match marker {
            0xC0..=0xC2 => height = Some(at + 5),
            0xDA => return (end <= stream.len()).then_some((height?, end)),
            _ => {}
        }
        at = end;
    }
}
