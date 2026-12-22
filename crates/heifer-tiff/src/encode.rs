//! Classic TIFF encoding: RGB and RGBA images, 8 or 16 bits, strips and multiple pages.

use heifer_core::{Image, Sample};

use crate::compression::compress;
use crate::error::Error;
use crate::ifd::{Endian, read_u16, write_u16};
use crate::tags::Compression;
use crate::writer::{PageData, write_classic};

/// Byte order of the encoded TIFF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ByteOrder {
    /// Little-endian (`II`): the default, native on most machines.
    #[default]
    Little,
    /// Big-endian (`MM`).
    Big,
}

/// Options for encoding RGB or RGBA images as classic TIFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Compression of every strip. The default is LZW; `Compression::Other` is rejected.
    pub compression: Compression,
    /// Byte order of the file. The default is little-endian.
    pub byte_order: ByteOrder,
    /// Apply horizontal differencing (predictor 2) to LZW and Deflate strips. Default: true.
    pub predictor: bool,
    /// Rows per strip; `0` (the default) picks strips of about 1 MiB.
    pub rows_per_strip: u32,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Lzw,
            byte_order: ByteOrder::Little,
            predictor: true,
            rows_per_strip: 0,
        }
    }
}

/// Encodes one RGB or RGBA image (`u8` or `u16` samples, 8- or 16-bit depth) as classic TIFF.
///
/// The alpha channel is written when [`Image::has_alpha`] is set, as an unassociated extra
/// sample. `Compression::Other` and 16-bit samples in a `u8` image are rejected.
pub fn encode<S: Sample>(image: &Image<S>, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    encode_pages(std::slice::from_ref(image), options)
}

/// Encodes several RGB or RGBA images as pages of one classic TIFF file.
pub fn encode_pages<S: Sample>(
    images: &[Image<S>],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    if images.is_empty() {
        return Err(Error::InvalidImage("no images to encode"));
    }
    let compression = match options.compression {
        Compression::Other(value) => return Err(Error::UnsupportedCompression(value)),
        other => other,
    };
    let endian = match options.byte_order {
        ByteOrder::Little => Endian::Little,
        ByteOrder::Big => Endian::Big,
    };
    let mut pages = Vec::with_capacity(images.len());
    for image in images {
        pages.push(encode_page(image, options, compression, endian)?);
    }
    write_classic(endian, &pages)
}

fn encode_page<S: Sample>(
    image: &Image<S>,
    options: &EncodeOptions,
    compression: Compression,
    endian: Endian,
) -> Result<PageData, Error> {
    if image.width == 0 || image.height == 0 {
        return Err(Error::InvalidImage("width and height must be non-zero"));
    }
    let bits = image.bit_depth;
    if !matches!(bits, 8 | 16) || S::depth(bits) != bits {
        return Err(Error::UnsupportedBitsPerSample(u16::from(bits)));
    }
    let width = usize::try_from(image.width).map_err(|_| Error::Limits)?;
    let height = usize::try_from(image.height).map_err(|_| Error::Limits)?;
    let pixels = width.checked_mul(height).ok_or(Error::Limits)?;
    let expected = pixels.checked_mul(4).ok_or(Error::Limits)?;
    if image.data.len() != expected {
        return Err(Error::InvalidImage(
            "data length does not match width and height",
        ));
    }
    let samples = if image.has_alpha { 4 } else { 3 };
    let sample_bytes = usize::from(bits / 8);
    let row_bytes = width
        .checked_mul(samples)
        .and_then(|value| value.checked_mul(sample_bytes))
        .ok_or(Error::Limits)?;
    let rows_per_strip = if options.rows_per_strip == 0 {
        let target = 1_048_576usize;
        let rows = (target / row_bytes.max(1)).clamp(1, height);
        u32::try_from(rows).map_err(|_| Error::Limits)?
    } else {
        options.rows_per_strip
    };
    let rows_per_strip_usize = usize::try_from(rows_per_strip).map_err(|_| Error::Limits)?;
    let strip_count =
        usize::try_from(div_ceil(image.height, rows_per_strip)).map_err(|_| Error::Limits)?;
    let predictor =
        if options.predictor && matches!(compression, Compression::Lzw | Compression::Deflate) {
            2
        } else {
            1
        };

    let mut strips = Vec::with_capacity(strip_count);
    for strip_index in 0..strip_count {
        let y0 = strip_index
            .checked_mul(rows_per_strip_usize)
            .ok_or(Error::Limits)?;
        if y0 >= height {
            return Err(Error::Limits);
        }
        let rows = (height - y0).min(rows_per_strip_usize);
        let capacity = rows.checked_mul(row_bytes).ok_or(Error::Limits)?;
        let mut raw = Vec::with_capacity(capacity);
        for row in 0..rows {
            let y = y0 + row;
            let row_start = raw.len();
            let row_pixel_start = y.checked_mul(width).ok_or(Error::Limits)?;
            for x in 0..width {
                let pixel = row_pixel_start
                    .checked_add(x)
                    .ok_or(Error::Limits)?
                    .checked_mul(4)
                    .ok_or(Error::Limits)?;
                let values = image.data.get(pixel..pixel + 4).ok_or(Error::InvalidImage(
                    "data length does not match width and height",
                ))?;
                for &sample in values.iter().take(samples) {
                    let value = sample.to_u16();
                    if bits == 8 {
                        if value > 255 {
                            return Err(Error::InvalidImage("8-bit sample is above 255"));
                        }
                        raw.push(value as u8);
                    } else {
                        match endian {
                            Endian::Little => raw.extend_from_slice(&value.to_le_bytes()),
                            Endian::Big => raw.extend_from_slice(&value.to_be_bytes()),
                        }
                    }
                }
            }
            if predictor == 2 {
                let row_data = raw
                    .get_mut(row_start..)
                    .ok_or(Error::InvalidImage("invalid predictor row"))?;
                apply_predictor_row(row_data, samples, bits, endian)?;
            }
        }
        strips.push(compress(compression, &raw)?);
    }

    Ok(PageData {
        width: image.width,
        height: image.height,
        bits: u16::from(bits),
        samples: samples as u16,
        has_alpha: image.has_alpha,
        compression: compression.code(),
        predictor,
        rows_per_strip,
        strips,
    })
}

fn apply_predictor_row(
    row: &mut [u8],
    stride: usize,
    bits: u8,
    endian: Endian,
) -> Result<(), Error> {
    if bits == 8 {
        if stride == 0 || stride > row.len() {
            return Err(Error::InvalidImage("invalid predictor row"));
        }
        for index in (stride..row.len()).rev() {
            row[index] = row[index].wrapping_sub(row[index - stride]);
        }
        return Ok(());
    }
    let samples = row.len() / 2;
    if stride == 0 || stride > samples {
        return Err(Error::InvalidImage("invalid predictor row"));
    }
    for index in (stride..samples).rev() {
        let current_offset = index
            .checked_mul(2)
            .ok_or(Error::InvalidImage("invalid predictor row"))?;
        let previous_offset = (index - stride)
            .checked_mul(2)
            .ok_or(Error::InvalidImage("invalid predictor row"))?;
        let current = read_u16(row, current_offset, endian)
            .map_err(|_| Error::InvalidImage("invalid predictor row"))?;
        let previous = read_u16(row, previous_offset, endian)
            .map_err(|_| Error::InvalidImage("invalid predictor row"))?;
        write_u16(row, current_offset, current.wrapping_sub(previous), endian)
            .map_err(|_| Error::InvalidImage("invalid predictor row"))?;
    }
    Ok(())
}

fn div_ceil(value: u32, divisor: u32) -> u32 {
    value / divisor + u32::from(value % divisor != 0)
}
