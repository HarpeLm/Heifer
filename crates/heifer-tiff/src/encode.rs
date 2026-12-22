//! Classic TIFF encoding: gray, RGB and RGBA images in strips, and multiple pages.

use heifer_core::{Image, Sample};

use crate::Metadata;
use crate::compression::compress;
use crate::error::Error;
use crate::ifd::Endian;
use crate::parallel;
use crate::samples::{SampleData, Samples};
use crate::tags::Compression;
use crate::writer::{PageData, start_file, write_ifds};

/// Gives `$use` the samples, whatever their type, and the SampleFormat tag for it.
macro_rules! with_samples {
    ($data:expr, |$samples:ident, $format:ident| $use:expr) => {
        with_samples!(@ $data, $samples, $format, $use,
            U8 1, U16 1, U32 1, U64 1, I8 2, I16 2, I32 2, I64 2, F32 3, F64 3)
    };
    (@ $data:expr, $samples:ident, $format:ident, $use:expr, $($kind:ident $value:literal),+) => {
        match $data {
            $(SampleData::$kind($samples) => {
                let $format: u16 = $value;
                $use
            })+
        }
    };
}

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

/// Options for encoding classic TIFF files.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Compression of every strip: none, PackBits, LZW (the default) or Deflate. The other ones
    /// are rejected.
    pub compression: Compression,
    /// Byte order of the file. The default is little-endian.
    pub byte_order: ByteOrder,
    /// Predict each sample from the one before it in LZW and Deflate strips (predictor 2, or 3
    /// for floating-point samples). Default: true.
    pub predictor: bool,
    /// Rows per strip; `0` (the default) picks strips of about 256 KiB.
    pub rows_per_strip: u32,
    /// Colour profile and XMP packet written in every page. Default: none.
    pub metadata: Metadata,
    /// Threads to use at most; `0` (the default) uses every core. The file does not depend on it.
    pub max_threads: usize,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Lzw,
            byte_order: ByteOrder::Little,
            predictor: true,
            rows_per_strip: 0,
            metadata: Metadata::default(),
            max_threads: 0,
        }
    }
}

/// Encodes one RGB or RGBA image (`u8` or `u16` samples, 8- or 16-bit depth) as classic TIFF.
///
/// The alpha channel is written when [`Image::has_alpha`] is set, as an unassociated extra
/// sample. 16-bit samples in a `u8` image are rejected.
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
    let endian = endian(options);
    let sources = images
        .iter()
        .map(|image| image_source(image, endian))
        .collect::<Result<Vec<_>, _>>()?;
    encode_sources(&sources, options, endian)
}

/// Encodes samples of any type, with any number of channels, as classic TIFF. Alpha is written as
/// an unassociated extra sample.
pub fn encode_samples(image: &Samples, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    let endian = endian(options);
    let channels = usize::from(image.channels);
    if !matches!(image.colours, 1 | 3)
        || image.channels < image.colours
        || image
            .alpha
            .is_some_and(|alpha| !(image.colours..image.channels).contains(&alpha))
    {
        return Err(Error::InvalidImage("channels do not match the colours"));
    }
    let row = (image.width as usize)
        .checked_mul(channels)
        .ok_or(Error::Limits)?;
    let (length, bits, format) = with_samples!(&image.data, |data, format| {
        (
            data.len(),
            8 * size_of_val(&data[..data.len().min(1)]),
            format,
        )
    });
    check_size(image.width, image.height, channels, length)?;
    let source = Source {
        width: image.width,
        height: image.height,
        channels,
        bits,
        format,
        colours: image.colours.into(),
        alpha: image.alpha.map(usize::from),
        bytes: match &image.data {
            SampleData::U8(data) => Some(data),
            _ => None,
        },
        fill: Box::new(move |y, out| {
            with_samples!(&image.data, |data, _format| {
                store(&data[y * row..][..row], out, |value| match endian {
                    Endian::Little => value.to_le_bytes(),
                    Endian::Big => value.to_be_bytes(),
                });
            });
        }),
    };
    encode_sources(&[source], options, endian)
}

fn endian(options: &EncodeOptions) -> Endian {
    match options.byte_order {
        ByteOrder::Little => Endian::Little,
        ByteOrder::Big => Endian::Big,
    }
}

fn store<T: Copy, const N: usize>(samples: &[T], out: &mut [u8], bytes: impl Fn(T) -> [u8; N]) {
    for (out, &sample) in out.as_chunks_mut::<N>().0.iter_mut().zip(samples) {
        *out = bytes(sample);
    }
}

fn check_size(width: u32, height: u32, channels: usize, length: usize) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidImage("width and height must be non-zero"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(channels));
    if expected != Some(length) {
        return Err(Error::InvalidImage(
            "data length does not match width and height",
        ));
    }
    Ok(())
}

/// An image to write.
struct Source<'a> {
    width: u32,
    height: u32,
    channels: usize,
    bits: usize,
    /// The SampleFormat tag.
    format: u16,
    colours: usize,
    /// The channel that is alpha.
    alpha: Option<usize>,
    /// The whole image as the file stores it, if it already is.
    bytes: Option<&'a [u8]>,
    /// Writes a row as the file stores it.
    #[expect(clippy::type_complexity, reason = "used once")]
    fill: Box<dyn Fn(usize, &mut [u8]) + Sync + 'a>,
}

fn image_source<S: Sample>(image: &Image<S>, endian: Endian) -> Result<Source<'_>, Error> {
    let bits = image.bit_depth;
    if !matches!(bits, 8 | 16) || S::depth(bits) != bits {
        return Err(Error::UnsupportedBitsPerSample(u16::from(bits)));
    }
    check_size(image.width, image.height, 4, image.data.len())?;
    // The maximum, not `any`: a loop without an early exit is vectorized.
    let samples = image.data.iter().map(|sample| sample.to_u16());
    if bits == 8 && samples.fold(0, u16::max) > 255 {
        return Err(Error::InvalidImage("8-bit sample is above 255"));
    }
    let row = image.width as usize * 4;
    let pixels = move |y: usize| image.data[y * row..][..row].as_chunks::<4>().0;
    let has_alpha = image.has_alpha;
    let pair = move |sample: S| match endian {
        Endian::Little => sample.to_u16().to_le_bytes(),
        Endian::Big => sample.to_u16().to_be_bytes(),
    };
    Ok(Source {
        width: image.width,
        height: image.height,
        channels: if has_alpha { 4 } else { 3 },
        bits: bits.into(),
        format: 1,
        colours: 3,
        alpha: has_alpha.then_some(3),
        bytes: None,
        fill: Box::new(move |y, out| match (bits, has_alpha) {
            (8, false) => {
                for (out, pixel) in out.as_chunks_mut::<3>().0.iter_mut().zip(pixels(y)) {
                    // One by one: `map` on the array keeps the compiler from vectorizing this.
                    let [r, g, b, _] = *pixel;
                    *out = [r.to_u16() as u8, g.to_u16() as u8, b.to_u16() as u8];
                }
            }
            (8, true) => store(pixels(y).as_flattened(), out, |sample| {
                [sample.to_u16() as u8]
            }),
            (_, false) => {
                for (out, pixel) in out.as_chunks_mut::<6>().0.iter_mut().zip(pixels(y)) {
                    let [r, g, b, _] = *pixel;
                    let (r, g, b) = (pair(r), pair(g), pair(b));
                    *out = [r[0], r[1], g[0], g[1], b[0], b[1]];
                }
            }
            (_, true) => store(pixels(y).as_flattened(), out, pair),
        }),
    })
}

fn encode_sources(
    sources: &[Source<'_>],
    options: &EncodeOptions,
    endian: Endian,
) -> Result<Vec<u8>, Error> {
    let mut out = start_file(endian);
    let pages = sources
        .iter()
        .map(|source| write_strips(source, options, endian, &mut out))
        .collect::<Result<Vec<_>, _>>()?;
    write_ifds(&mut out, endian, &pages, &options.metadata)?;
    Ok(out)
}

/// Appends the strips of an image to `out`.
fn write_strips(
    source: &Source<'_>,
    options: &EncodeOptions,
    endian: Endian,
    out: &mut Vec<u8>,
) -> Result<PageData, Error> {
    let height = source.height as usize;
    let row_bytes = (source.width as usize)
        .checked_mul(source.channels * source.bits / 8)
        .ok_or(Error::Limits)?;
    let total = row_bytes.checked_mul(height).ok_or(Error::Limits)?;
    let rows_per_strip = match options.rows_per_strip {
        0 => (262_144 / row_bytes).clamp(1, height),
        rows => (rows as usize).min(height),
    };
    let strip_bytes = rows_per_strip * row_bytes;
    let strip_count = height.div_ceil(rows_per_strip);
    let compression = options.compression;
    let predictor = match compression {
        Compression::Lzw | Compression::Deflate if options.predictor => {
            if source.format == 3 {
                3
            } else {
                2
            }
        }
        _ => 1,
    };
    let threads = parallel::threads(
        options.max_threads,
        strip_count,
        source.width as usize * height,
    );

    let mut offsets = Vec::with_capacity(strip_count);
    let mut byte_counts = Vec::with_capacity(strip_count);
    let mut locate = |offset: usize, count: usize| -> Result<(), Error> {
        offsets.push(u32::try_from(offset).map_err(|_| Error::Limits)?);
        byte_counts.push(u32::try_from(count).map_err(|_| Error::Limits)?);
        Ok(())
    };
    if compression == Compression::None {
        let start = out.len();
        for strip in 0..strip_count {
            let done = strip * strip_bytes;
            locate(start + done, strip_bytes.min(total - done))?;
        }
        if let Some(bytes) = source.bytes {
            // One copy: threads would only wait for the memory.
            out.reserve_exact(total + 1024);
            out.extend_from_slice(bytes);
        } else if threads == 1 {
            out.reserve_exact(total + 1024);
            let mut line = vec![0; row_bytes];
            for row in 0..height {
                (source.fill)(row, &mut line);
                out.extend_from_slice(&line);
            }
        } else {
            // Fresh zeroed memory costs nothing until the threads fill it, unlike `resize`.
            let mut grown = vec![0; start + total + 1024];
            grown[..start].copy_from_slice(out);
            grown.truncate(start + total);
            *out = grown;
            let strips = out[start..].chunks_mut(strip_bytes).enumerate();
            parallel::for_each(
                threads,
                strips,
                || (),
                |(), (strip, target)| {
                    for (row, target) in target.chunks_exact_mut(row_bytes).enumerate() {
                        (source.fill)(strip * rows_per_strip + row, target);
                    }
                    Ok(())
                },
            )?;
        }
    } else {
        let mut strips = vec![Vec::new(); strip_count];
        let buffers = || (Vec::new(), vec![0; row_bytes], vec![0; row_bytes]);
        parallel::for_each(
            threads,
            strips.iter_mut().enumerate(),
            buffers,
            |(raw, line, other), (strip, target)| {
                let first = strip * rows_per_strip;
                let rows = rows_per_strip.min(height - first);
                if let (Some(bytes), 1) = (source.bytes, predictor) {
                    let bytes = &bytes[first * row_bytes..][..rows * row_bytes];
                    return compress(compression, bytes, row_bytes, target);
                }
                raw.resize(rows * row_bytes, 0);
                for (row, out) in raw.chunks_exact_mut(row_bytes).enumerate() {
                    if predictor == 1 {
                        (source.fill)(first + row, out);
                        continue;
                    }
                    let line = match source.bytes {
                        Some(bytes) => &bytes[(first + row) * row_bytes..][..row_bytes],
                        None => {
                            (source.fill)(first + row, line);
                            &*line
                        }
                    };
                    if predictor == 3 {
                        let size = source.bits / 8;
                        group_bytes(line, size, endian, other);
                        predict(other, out, source.channels, 8, endian);
                    } else {
                        predict(line, out, source.channels, source.bits, endian);
                    }
                }
                compress(compression, raw, row_bytes, target)
            },
        )?;
        out.reserve(strips.iter().map(|strip| strip.len() + 1).sum::<usize>() + 1024);
        for strip in &strips {
            if out.len() % 2 != 0 {
                out.push(0);
            }
            locate(out.len(), strip.len())?;
            out.extend_from_slice(strip);
        }
    }

    Ok(PageData {
        width: source.width,
        height: source.height,
        bits: source.bits as u16,
        format: source.format,
        channels: source.channels as u16,
        colours: source.colours as u16,
        alpha: source.alpha,
        compression: compression.code(),
        predictor,
        rows_per_strip: rows_per_strip as u32,
        offsets,
        byte_counts,
    })
}

/// Replaces each sample of a row by its difference with the one before it in its channel.
fn predict(row: &[u8], out: &mut [u8], channels: usize, bits: usize, endian: Endian) {
    macro_rules! differences {
        ($($depth:pat => $type:ty),+) => {
            match (bits, endian) {
                $(
                    ($depth, Endian::Little) => {
                        differences(row, out, channels, |value, before| {
                            <$type>::from_le_bytes(value)
                                .wrapping_sub(<$type>::from_le_bytes(before))
                                .to_le_bytes()
                        });
                    }
                    ($depth, Endian::Big) => {
                        differences(row, out, channels, |value, before| {
                            <$type>::from_be_bytes(value)
                                .wrapping_sub(<$type>::from_be_bytes(before))
                                .to_be_bytes()
                        });
                    }
                )+
            }
        };
    }
    differences!(8 => u8, 16 => u16, 32 => u32, _ => u64);
}

#[inline(always)]
fn differences<const SIZE: usize>(
    row: &[u8],
    out: &mut [u8],
    channels: usize,
    subtract: impl Fn([u8; SIZE], [u8; SIZE]) -> [u8; SIZE],
) {
    let (row, out) = (row.as_chunks().0, out.as_chunks_mut().0);
    out[..channels].copy_from_slice(&row[..channels]);
    let pairs = row[channels..].iter().zip(row);
    for (out, (&value, &before)) in out[channels..].iter_mut().zip(pairs) {
        *out = subtract(value, before);
    }
}

/// Groups the bytes of the samples of a row by weight, highest first, for predictor 3.
fn group_bytes(row: &[u8], size: usize, endian: Endian, out: &mut [u8]) {
    let count = row.len() / size;
    for (weight, bytes) in out.chunks_exact_mut(count).enumerate() {
        let position = match endian {
            Endian::Big => weight,
            Endian::Little => size - 1 - weight,
        };
        for (byte, sample) in bytes.iter_mut().zip(row.chunks_exact(size)) {
            *byte = sample[position];
        }
    }
}
