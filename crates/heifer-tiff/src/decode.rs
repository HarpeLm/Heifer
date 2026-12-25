//! Tag interpretation and pixel decoding.
//!
//! A band is a strip, or a row of tiles. Bands are independent, so threads share them, and each
//! one writes its rows straight into the image.

use std::borrow::Cow;

use heifer_core::{Image, Sample};
use heifer_jpeg::abbreviated as jpeg;

use crate::Options;
use crate::compression::{Context, decompress};
use crate::error::Error;
use crate::ifd::{Endian, Ifd, Tiff};
use crate::old_jpeg::{self, Source};
use crate::parallel;
use crate::samples::{Raw, SampleData, Samples};
use crate::tags::{Compression, Orientation, Photometric, tag};

/// The layout of a page, parsed from its IFD.
pub(crate) struct Layout {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Bits per sample in the file, and of the image made from it.
    bits: u8,
    pub(crate) output_bits: u8,
    pub(crate) float: bool,
    /// Integers from below zero: the middle of their range is gray.
    pub(crate) signed: bool,
    pub(crate) samples_per_pixel: u16,
    pub(crate) alpha: Option<Alpha>,
    pub(crate) compression: Compression,
    pub(crate) photometric: Photometric,
    pub(crate) orientation: Orientation,
    predictor: u16,
    planar: bool,
    reversed: bool,
    two_dimensional: bool,
    palette: Vec<[u8; 3]>,
    ycbcr: YCbCr,
    jpeg_tables: jpeg::Tables,
    old_jpeg: Option<old_jpeg::Header>,
    /// The JPEG decoder converts YCbCr to RGB itself.
    jpeg_rgb: bool,
    tiled: bool,
    /// Size of a tile, or of a strip.
    chunk_width: usize,
    chunk_height: usize,
    offsets: Vec<u64>,
    byte_counts: Vec<u64>,
    /// Size of the largest strip or tile if it is copied to memory, before its decompression.
    input_bytes: u64,
}

/// The alpha sample of each pixel.
#[derive(Clone, Copy)]
pub(crate) struct Alpha {
    index: usize,
    /// The colours are already multiplied by it.
    associated: bool,
}

struct YCbCr {
    /// Luma samples per chroma sample in each direction, in data that is not JPEG.
    subsampling: (usize, usize),
    /// Matrix and range, if they are not those of JPEG.
    custom: Option<YCbCrMatrix>,
}

struct YCbCrMatrix {
    /// Shares of red, green and blue in luma.
    luma: [f32; 3],
    /// Black and white of Y, Cb and Cr.
    reference: [f32; 6],
}

pub(crate) fn decode<S: Sample>(data: &[u8], options: &Options) -> Result<Image<S>, Error> {
    let tiff = Tiff::parse(&data)?;
    let layout = Layout::parse(&tiff, &tiff.ifd(tiff.first_ifd)?)?;
    layout.image(&tiff, options, layout.whole())
}

pub(crate) fn decode_samples(data: &[u8], options: &Options) -> Result<Samples, Error> {
    let tiff = Tiff::parse(&data)?;
    let layout = Layout::parse(&tiff, &tiff.ifd(tiff.first_ifd)?)?;
    layout.samples(&tiff, options, layout.whole())
}

pub(crate) fn decode_page<S: Sample>(
    data: &[u8],
    page: usize,
    options: &Options,
) -> Result<Image<S>, Error> {
    let tiff = Tiff::parse(&data)?;
    let layout = Layout::parse(&tiff, &tiff.page(page)?)?;
    layout.image(&tiff, options, layout.whole())
}

pub(crate) fn decode_all(data: &[u8], options: &Options) -> Result<Vec<Image>, Error> {
    let tiff = Tiff::parse(&data)?;
    let mut images = Vec::new();
    let mut total_bytes = 0u64;
    for offset in tiff.pages() {
        let ifd = tiff.ifd(offset?)?;
        let layout = Layout::parse(&tiff, &ifd)?;
        let whole = layout.whole();
        layout.check_limits(options, whole)?;
        total_bytes = total_bytes.saturating_add(whole.pixels() as u64 * 8);
        if total_bytes > options.max_alloc {
            return Err(Error::Limits);
        }
        images.push(layout.image(&tiff, options, whole)?);
    }
    Ok(images)
}

fn parse_layout(tiff: &Tiff<'_>, ifd: &Ifd) -> Result<Layout, Error> {
    let tags = Tags { tiff, ifd };

    let width = tags.required_u32(tag::IMAGE_WIDTH, "ImageWidth")?;
    let height = tags.required_u32(tag::IMAGE_LENGTH, "ImageLength")?;
    if width == 0 || height == 0 {
        return Err(Error::InvalidTag("ImageWidth/ImageLength"));
    }

    let samples = tags
        .u16(tag::SAMPLES_PER_PIXEL, "SamplesPerPixel")?
        .unwrap_or(1);
    if samples == 0 {
        return Err(Error::UnsupportedSamplesPerPixel(samples));
    }
    let bits_value = tags
        .same_for_every_sample(tag::BITS_PER_SAMPLE, "BitsPerSample", samples)?
        .unwrap_or(1);
    let (float, signed) = match tags
        .same_for_every_sample(tag::SAMPLE_FORMAT, "SampleFormat", samples)?
        .unwrap_or(1)
    {
        // 4 is "undefined": read as integers.
        1 | 4 => (false, false),
        2 => (false, true),
        3 => (true, false),
        other => return Err(Error::UnsupportedSampleFormat(other)),
    };
    let supported = if float {
        matches!(bits_value, 16 | 32 | 64)
    } else if signed {
        matches!(bits_value, 8 | 16 | 32 | 64)
    } else {
        matches!(bits_value, 1..=16 | 24 | 32 | 64)
    };
    if !supported {
        return Err(Error::UnsupportedBitsPerSample(bits_value));
    }
    let bits = bits_value as u8;

    let photometric_value = tags
        .u16(tag::PHOTOMETRIC_INTERPRETATION, "PhotometricInterpretation")?
        .ok_or(Error::MissingTag("PhotometricInterpretation"))?;
    let photometric = Photometric::from_u16(photometric_value);
    let colour_channels = photometric
        .colour_channels()
        .ok_or(Error::UnsupportedPhotometric(photometric_value))?;
    let extra_channels = usize::from(samples)
        .checked_sub(colour_channels)
        .ok_or(Error::InvalidTag("SamplesPerPixel"))?;
    if photometric == Photometric::TransparencyMask && samples != 1 {
        return Err(Error::UnsupportedSamplesPerPixel(samples));
    }
    let gray_or_rgb = matches!(
        photometric,
        Photometric::WhiteIsZero | Photometric::BlackIsZero | Photometric::Rgb
    );
    let alpha = tags.alpha(colour_channels, extra_channels)?;
    if signed && (!gray_or_rgb || alpha.is_some_and(|alpha| alpha.associated)) {
        return Err(Error::UnsupportedSampleFormat(2));
    }

    let compression =
        Compression::from_u16(tags.u16(tag::COMPRESSION, "Compression")?.unwrap_or(1));
    let planar = match tags
        .u16(tag::PLANAR_CONFIGURATION, "PlanarConfiguration")?
        .unwrap_or(1)
    {
        1 => false,
        // With one sample per pixel, both configurations are the same.
        2 => samples > 1,
        other => return Err(Error::UnsupportedPlanarConfiguration(other)),
    };
    let chunk_channels = if planar { 1 } else { usize::from(samples) };
    let jpeg = matches!(compression, Compression::Jpeg | Compression::OldJpeg);
    match compression {
        Compression::Other(value) => return Err(Error::UnsupportedCompression(value)),
        Compression::CcittRle | Compression::Group3 | Compression::Group4
            if bits != 1 || chunk_channels != 1 =>
        {
            return Err(Error::UnsupportedBitsPerSample(bits_value));
        }
        Compression::Jpeg | Compression::OldJpeg | Compression::WebP if bits != 8 => {
            return Err(Error::UnsupportedBitsPerSample(bits_value));
        }
        Compression::WebP if !matches!(chunk_channels, 3 | 4) => {
            return Err(Error::UnsupportedSamplesPerPixel(samples));
        }
        _ => {}
    }

    // Only the dictionary coders have a predictor; other files may still carry the tag.
    let predictor = match (
        compression,
        tags.u16(tag::PREDICTOR, "Predictor")?.unwrap_or(1),
    ) {
        (
            Compression::Lzw | Compression::Deflate | Compression::Lzma | Compression::Zstd,
            value,
        ) => value,
        _ => 1,
    };
    match predictor {
        1 => {}
        2 if matches!(bits, 8 | 16 | 32 | 64) => {}
        3 if float => {}
        2 | 3 => return Err(Error::InvalidTag("Predictor")),
        other => return Err(Error::UnsupportedPredictor(other)),
    }

    let reversed = match tags.u16(tag::FILL_ORDER, "FillOrder")?.unwrap_or(1) {
        1 => false,
        2 => true,
        other => return Err(Error::UnsupportedFillOrder(other)),
    };
    let two_dimensional = compression == Compression::Group3
        && tags.u32(tag::T4_OPTIONS, "T4Options")?.unwrap_or(0) & 1 != 0;
    let jpeg_tables = match ifd.entry(tag::JPEG_TABLES) {
        Some(entry) if compression == Compression::Jpeg => {
            jpeg::Tables::parse(&entry.bytes(tiff.source)?).map_err(Error::from_jpeg)?
        }
        _ => jpeg::Tables::default(),
    };

    if matches!(photometric, Photometric::Palette | Photometric::YCbCr) {
        let depths = if photometric == Photometric::YCbCr {
            8..=8
        } else {
            1..=16
        };
        if float || !depths.contains(&bits) {
            return Err(Error::UnsupportedBitsPerSample(bits_value));
        }
    }
    if matches!(photometric, Photometric::CieLab | Photometric::IccLab)
        && (float || !matches!(bits, 8 | 16))
    {
        return Err(Error::UnsupportedBitsPerSample(bits_value));
    }
    let palette = if photometric == Photometric::Palette {
        tags.palette(1 << bits)?
    } else {
        Vec::new()
    };
    let mut ycbcr = YCbCr {
        subsampling: (1, 1),
        custom: None,
    };
    if photometric == Photometric::YCbCr {
        ycbcr.custom = tags.ycbcr_matrix()?;
        // JPEG streams have their own sampling factors.
        if !jpeg {
            ycbcr.subsampling = tags.subsampling()?;
        }
        if ycbcr.subsampling != (1, 1) && (planar || samples != 3 || predictor != 1) {
            let (horizontal, vertical) = ycbcr.subsampling;
            return Err(Error::UnsupportedSubSampling(
                horizontal as u16,
                vertical as u16,
            ));
        }
    }

    let jpeg_rgb =
        jpeg && photometric == Photometric::YCbCr && ycbcr.custom.is_none() && chunk_channels == 3;

    let orientation =
        Orientation::from_u16(tags.u16(tag::ORIENTATION, "Orientation")?.unwrap_or(1));
    let output_bits = match photometric {
        Photometric::Palette if bits <= 8 => 8,
        Photometric::Palette => 16,
        _ if float => 16,
        _ => bits.min(16),
    };

    let tiled = [
        tag::TILE_OFFSETS,
        tag::TILE_WIDTH,
        tag::TILE_LENGTH,
        tag::TILE_BYTE_COUNTS,
    ]
    .iter()
    .any(|&tag| ifd.has(tag));
    let (mut chunk_width, mut chunk_height) = if tiled {
        (
            tags.required_u32(tag::TILE_WIDTH, "TileWidth")?,
            tags.required_u32(tag::TILE_LENGTH, "TileLength")?,
        )
    } else {
        let rows = tags.u32(tag::ROWS_PER_STRIP, "RowsPerStrip")?;
        (width, rows.unwrap_or(height).min(height))
    };
    if chunk_width == 0 || chunk_height == 0 {
        return Err(Error::InvalidTag("size of the strips or tiles"));
    }
    let source = if compression == Compression::OldJpeg {
        if planar {
            return Err(Error::UnsupportedPlanarConfiguration(2));
        }
        let sampling = if photometric == Photometric::YCbCr {
            tags.subsampling()?
        } else {
            (1, 1)
        };
        Some(old_jpeg::locate(
            tiff,
            ifd,
            chunk_width,
            chunk_channels,
            sampling,
        )?)
    } else {
        None
    };
    let (offsets, byte_counts, old_jpeg) = if let Some(Source::Stream(offset, length)) = source {
        (chunk_width, chunk_height) = (width, height);
        (vec![offset], vec![length], None)
    } else {
        let chunks =
            u64::from(width.div_ceil(chunk_width)) * u64::from(height.div_ceil(chunk_height));
        let expected = chunks
            .checked_mul(if planar { u64::from(samples) } else { 1 })
            .ok_or(Error::Limits)?;
        let (offsets, byte_counts) = tags.locations(tiled, expected)?;
        let header = match source {
            Some(Source::Chunks(header)) => Some(header),
            _ => None,
        };
        (offsets, byte_counts, header)
    };

    let mut layout = Layout {
        width,
        height,
        bits,
        output_bits,
        float,
        signed,
        samples_per_pixel: samples,
        alpha,
        compression,
        photometric,
        orientation,
        predictor,
        planar,
        reversed,
        two_dimensional,
        palette,
        ycbcr,
        jpeg_tables,
        old_jpeg,
        jpeg_rgb,
        tiled,
        chunk_width: usize::try_from(chunk_width).map_err(|_| Error::Limits)?,
        chunk_height: usize::try_from(chunk_height).map_err(|_| Error::Limits)?,
        offsets,
        byte_counts,
        input_bytes: 0,
    };
    layout.split_uncompressed_strips()?;
    Ok(layout)
}

/// The tags of an IFD.
struct Tags<'a> {
    tiff: &'a Tiff<'a>,
    ifd: &'a Ifd,
}

impl Tags<'_> {
    fn u16(&self, tag: u16, name: &'static str) -> Result<Option<u16>, Error> {
        self.ifd
            .entry(tag)
            .map(|entry| entry.scalar_u16(self.tiff.source, self.tiff.endian, name))
            .transpose()
    }

    fn u32(&self, tag: u16, name: &'static str) -> Result<Option<u32>, Error> {
        self.ifd
            .entry(tag)
            .map(|entry| entry.scalar_u32(self.tiff.source, self.tiff.endian, name))
            .transpose()
    }

    fn required_u32(&self, tag: u16, name: &'static str) -> Result<u32, Error> {
        self.u32(tag, name)?.ok_or(Error::MissingTag(name))
    }

    /// The value of a tag that has one value per sample, or one for all of them.
    fn same_for_every_sample(
        &self,
        tag: u16,
        name: &'static str,
        samples: u16,
    ) -> Result<Option<u16>, Error> {
        let Some(entry) = self.ifd.entry(tag) else {
            return Ok(None);
        };
        if entry.count != 1 && entry.count != u64::from(samples) {
            return Err(Error::InvalidTag(name));
        }
        let values = entry.u16_values(self.tiff.source, self.tiff.endian, name)?;
        match values.split_first() {
            Some((&first, rest)) if rest.iter().all(|&value| value == first) => Ok(Some(first)),
            _ => Err(Error::InvalidTag(name)),
        }
    }

    /// The offsets and sizes of the strips or tiles.
    fn locations(&self, tiled: bool, expected: u64) -> Result<(Vec<u64>, Vec<u64>), Error> {
        let (offsets, counts, name) = if tiled && self.ifd.has(tag::TILE_OFFSETS) {
            (
                tag::TILE_OFFSETS,
                tag::TILE_BYTE_COUNTS,
                "TileOffsets/TileByteCounts",
            )
        } else {
            // Old files also have their tiles there.
            (
                tag::STRIP_OFFSETS,
                tag::STRIP_BYTE_COUNTS,
                "StripOffsets/StripByteCounts",
            )
        };
        let values = |tag| {
            let entry = self.ifd.entry(tag).ok_or(Error::MissingTag(name))?;
            if entry.count != expected {
                return Err(Error::InvalidTag(name));
            }
            entry.u64_values(self.tiff.source, self.tiff.endian, name)
        };
        let end = self.tiff.source.size();
        let offsets = values(offsets)?;
        let byte_counts = if self.ifd.has(counts) {
            values(counts)?
        } else {
            // Some old writers leave them out: each strip then goes up to the next one.
            let mut sorted = offsets.clone();
            sorted.sort_unstable();
            let next = |offset: &u64| {
                let index = sorted.partition_point(|other| other <= offset);
                sorted
                    .get(index)
                    .map_or(end, |&next| next.min(end))
                    .saturating_sub(*offset)
            };
            offsets.iter().map(next).collect()
        };
        for (&offset, &count) in offsets.iter().zip(&byte_counts) {
            if offset.checked_add(count).is_none_or(|last| last > end) {
                return Err(Error::Corrupt("strip outside file"));
            }
        }
        Ok((offsets, byte_counts))
    }

    /// The alpha sample among the ones that follow the colours.
    fn alpha(&self, colours: usize, extra: usize) -> Result<Option<Alpha>, Error> {
        let kinds = match self.ifd.entry(tag::EXTRA_SAMPLES) {
            Some(entry) if entry.count > extra as u64 => {
                return Err(Error::InvalidTag("ExtraSamples"));
            }
            Some(entry) => entry.u16_values(self.tiff.source, self.tiff.endian, "ExtraSamples")?,
            None => Vec::new(),
        };
        if kinds.iter().any(|&kind| kind > 2) {
            return Err(Error::InvalidTag("ExtraSamples"));
        }
        let declared = kinds.iter().position(|&kind| kind != 0);
        Ok(match declared {
            Some(position) => Some(Alpha {
                index: colours + position,
                associated: kinds[position] == 1,
            }),
            // Many writers leave the tag out for their alpha sample.
            None if extra == 1 && kinds.is_empty() => Some(Alpha {
                index: colours,
                associated: false,
            }),
            None => None,
        })
    }

    fn palette(&self, entries: usize) -> Result<Vec<[u8; 3]>, Error> {
        let entry = self
            .ifd
            .entry(tag::COLOR_MAP)
            .ok_or(Error::MissingTag("ColorMap"))?;
        if entry.count != 3 * entries as u64 {
            return Err(Error::InvalidTag("ColorMap"));
        }
        let map = entry.u16_values(self.tiff.source, self.tiff.endian, "ColorMap")?;
        // Some writers store 8-bit colours instead of 16-bit ones.
        let shift = if map.iter().all(|&value| value < 256) {
            0
        } else {
            8
        };
        let colour =
            |index: usize| [0, 1, 2].map(|channel| (map[channel * entries + index] >> shift) as u8);
        Ok((0..entries).map(colour).collect())
    }

    fn subsampling(&self) -> Result<(usize, usize), Error> {
        let Some(entry) = self.ifd.entry(tag::YCBCR_SUBSAMPLING) else {
            return Ok((2, 2));
        };
        let values = entry.u16_values(self.tiff.source, self.tiff.endian, "YCbCrSubSampling")?;
        match values.as_slice() {
            [horizontal @ (1 | 2 | 4), vertical @ (1 | 2 | 4)] => {
                Ok((usize::from(*horizontal), usize::from(*vertical)))
            }
            [horizontal, vertical] => Err(Error::UnsupportedSubSampling(*horizontal, *vertical)),
            _ => Err(Error::InvalidTag("YCbCrSubSampling")),
        }
    }

    fn ycbcr_matrix(&self) -> Result<Option<YCbCrMatrix>, Error> {
        const LUMA: [f32; 3] = [0.299, 0.587, 0.114];
        const REFERENCE: [f32; 6] = [0.0, 255.0, 128.0, 255.0, 128.0, 255.0];
        let read = |tag, name, values: &mut [f32]| {
            let Some(entry) = self.ifd.entry(tag) else {
                return Ok(());
            };
            // A few writers store these with another type: the defaults are what they mean.
            let Ok(read) = entry.rationals(self.tiff.source, self.tiff.endian, name) else {
                return Ok(());
            };
            if read.len() != values.len() || read.iter().any(|value| !value.is_finite()) {
                return Err(Error::InvalidTag(name));
            }
            for (value, read) in values.iter_mut().zip(read) {
                *value = read as f32;
            }
            Ok(())
        };
        let (mut luma, mut reference) = (LUMA, REFERENCE);
        read(tag::YCBCR_COEFFICIENTS, "YCbCrCoefficients", &mut luma)?;
        read(
            tag::REFERENCE_BLACK_WHITE,
            "ReferenceBlackWhite",
            &mut reference,
        )?;
        if luma[1] <= 0.0 || reference.as_chunks::<2>().0.iter().any(|[b, w]| w <= b) {
            return Err(Error::InvalidTag("YCbCrCoefficients/ReferenceBlackWhite"));
        }
        let near = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.001);
        let usual = near(&luma, &LUMA) && near(&reference, &REFERENCE);
        Ok((!usual).then_some(YCbCrMatrix { luma, reference }))
    }
}

/// The part of a page to decode.
#[derive(Clone, Copy)]
pub(crate) struct Area {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl Area {
    fn pixels(self) -> usize {
        self.width * self.height
    }
}

/// Buffers of a thread.
struct Scratch<T> {
    /// A strip or tile, decompressed.
    chunk: Vec<u8>,
    /// Subsampled YCbCr, or one row while it is reordered.
    other: Vec<u8>,
    /// The samples of a band, and of a row in its final channels.
    band: Vec<T>,
    row: Vec<T>,
    /// The start of a row that is not needed, when samples are smaller than bytes.
    other_row: Vec<T>,
}

impl Layout {
    pub(crate) fn parse(tiff: &Tiff<'_>, ifd: &Ifd) -> Result<Self, Error> {
        parse_layout(tiff, ifd)
    }

    /// Like `parse`, for a file that is not in memory.
    pub(crate) fn parse_streamed(tiff: &Tiff<'_>, ifd: &Ifd) -> Result<Self, Error> {
        let mut layout = parse_layout(tiff, ifd)?;
        let largest = layout.byte_counts.iter().max();
        layout.input_bytes = layout.input_size(largest.copied().unwrap_or(0));
        Ok(layout)
    }

    pub(crate) fn whole(&self) -> Area {
        Area {
            x: 0,
            y: 0,
            width: self.width as usize,
            height: self.height as usize,
        }
    }

    /// The width and height of a tile, or of a strip.
    pub(crate) fn chunk_size(&self) -> (usize, usize) {
        (self.chunk_width, self.chunk_height)
    }

    pub(crate) fn check_limits(&self, options: &Options, area: Area) -> Result<(), Error> {
        let pixels = (area.width as u64)
            .checked_mul(area.height as u64)
            .filter(|&pixels| pixels <= options.max_pixels);
        // Rust allocates no more than `isize::MAX` bytes at once, which matters on 32 bits.
        let most = options.max_alloc.min(isize::MAX as u64);
        pixels
            .and_then(|pixels| {
                self.output_bytes(pixels)
                    .checked_add(self.band_bytes(area)?)
            })
            .filter(|&bytes| bytes <= most)
            .map(|_| ())
            .ok_or(Error::Limits)
    }

    fn channels(&self) -> usize {
        usize::from(self.samples_per_pixel)
    }

    /// Size of the largest image made of this many pixels.
    fn output_bytes(&self, pixels: u64) -> u64 {
        // RGBA samples of 16 bits, or those of the file.
        let bytes = (self.output_channels(true) * self.sample_bytes()).max(8);
        pixels.saturating_mul(bytes as u64)
    }

    /// Size of a sample of `SampleData`.
    fn sample_bytes(&self) -> usize {
        let bytes = usize::from(self.bits.div_ceil(8)).next_power_of_two();
        if self.float { bytes.max(4) } else { bytes }
    }

    /// Size of the buffers one thread needs to decode a part of the page.
    fn band_bytes(&self, area: Area) -> Option<u64> {
        let channels = self.channels() as u64;
        let chunk = (self.chunk_width as u64)
            .checked_mul(self.chunk_height as u64)?
            .checked_mul(channels * u64::from(self.bits).div_ceil(8))?;
        let band = area.width as u64 * self.chunk_height.min(area.height) as u64;
        // A JPEG chunk also has its components before their upsampling, and its coefficients if it
        // is progressive.
        let jpeg = matches!(self.compression, Compression::Jpeg | Compression::OldJpeg);
        chunk
            .checked_mul(if jpeg { 4 } else { 2 })?
            .checked_add(band.checked_mul(channels * self.sample_bytes().max(4) as u64)?)?
            .checked_add(self.input_bytes)
    }

    /// Splits large uncompressed strips, so that threads can share them.
    fn split_uncompressed_strips(&mut self) -> Result<(), Error> {
        let row_bytes = self.row_bytes()?;
        let rows = (262_144 / row_bytes.max(1)).max(1);
        if self.compression != Compression::None
            || self.tiled
            || self.planar
            || self.ycbcr.subsampling != (1, 1)
            || self.chunk_height < 2 * rows
        {
            return Ok(());
        }
        let height = self.height as usize;
        let (mut offsets, mut byte_counts) = (Vec::new(), Vec::new());
        // Strips of a multiple of `rows` rows, so that every part has the same height.
        if self.offsets.len() > 1 && self.chunk_height % rows != 0 {
            return Ok(());
        }
        for (strip, (&offset, &count)) in self.offsets.iter().zip(&self.byte_counts).enumerate() {
            let strip_rows = self.chunk_height.min(height - strip * self.chunk_height);
            for start in (0..strip_rows).step_by(rows) {
                let part = (rows.min(strip_rows - start) * row_bytes) as u64;
                let start = (start * row_bytes) as u64;
                if start + part > count {
                    return Err(Error::Decompression);
                }
                offsets.push(offset + start);
                byte_counts.push(part);
            }
        }
        (self.offsets, self.byte_counts, self.chunk_height) = (offsets, byte_counts, rows);
        Ok(())
    }

    /// Bytes of a row of a strip or tile.
    fn row_bytes(&self) -> Result<usize, Error> {
        let channels = if self.planar { 1 } else { self.channels() };
        self.chunk_width
            .checked_mul(channels * usize::from(self.bits))
            .map(|bits| bits.div_ceil(8))
            .ok_or(Error::Limits)
    }

    /// Makes an image of `channels` samples per pixel: `job` fills the rows of `area` that are in
    /// one band.
    fn for_each_band<T: Raw, O: Copy + Default + Send>(
        &self,
        options: &Options,
        area: Area,
        channels: usize,
        job: impl Fn(&mut Scratch<T>, Area, &mut [O]) -> Result<(), Error> + Sync,
    ) -> Result<Vec<O>, Error> {
        let first = area.y / self.chunk_height;
        let last = (area.y + area.height - 1) / self.chunk_height;
        let part = |band: usize| {
            let start = area.y.max(band * self.chunk_height);
            let end = (area.y + area.height).min((band + 1) * self.chunk_height);
            Area {
                y: start,
                height: end - start,
                ..area
            }
        };
        // `check_limits` has made sure that one thread has enough memory.
        let memory = (options.max_alloc - self.output_bytes(area.pixels() as u64))
            / self.band_bytes(area).unwrap_or(1).max(1);
        let threads = parallel::threads(options.max_threads, last - first + 1, area.pixels())
            .min(usize::try_from(memory).unwrap_or(usize::MAX));
        let row = area.width * channels;
        let scratch = || Scratch {
            chunk: Vec::new(),
            other: Vec::new(),
            band: Vec::new(),
            row: Vec::new(),
            other_row: Vec::new(),
        };
        if threads <= 1 {
            // Cleared band by band, the memory is still in the cache when `job` writes it.
            let mut out = Vec::with_capacity(area.height * row);
            let mut scratch = scratch();
            for part in (first..=last).map(part) {
                let start = out.len();
                out.resize(start + part.height * row, O::default());
                job(&mut scratch, part, &mut out[start..])?;
            }
            return Ok(out);
        }
        let mut out = vec![O::default(); area.height * row];
        let mut rest = out.as_mut_slice();
        let parts = (first..=last).map(part).map(|part| {
            let rows;
            (rows, rest) = std::mem::take(&mut rest).split_at_mut(part.height * row);
            (part, rows)
        });
        parallel::for_each(threads, parts, scratch, |scratch, (part, rows)| {
            job(scratch, part, rows)
        })?;
        Ok(out)
    }

    /// Decodes a part of the page to RGBA.
    pub(crate) fn image<S: Sample>(
        &self,
        tiff: &Tiff<'_>,
        options: &Options,
        area: Area,
    ) -> Result<Image<S>, Error> {
        self.check_limits(options, area)?;
        // An 8-bit image has 8 bits whatever the file; a 16-bit one keeps the depth of the file.
        let depth = S::depth(self.output_bits);
        let eight = S::depth(16) == 8;
        let highest = u16::highest(depth);
        let from_u16 = S::from_u16;
        // Every path rounds once, like `Image::to_rgba8`.
        let data = if self.float {
            self.rgba(tiff, options, area, highest, |value: f32| {
                let value = value.to_u16();
                from_u16(if eight { value.to_u8().into() } else { value })
            })?
        } else if self.bits > 8 {
            if eight && self.output_bits == 16 {
                self.rgba(tiff, options, area, highest, |value: u16| {
                    from_u16(value.to_u8().into())
                })?
            } else {
                let from = u16::highest(self.output_bits);
                self.rgba(tiff, options, area, highest, |value: u16| {
                    from_u16(if eight { value.scale(from, 255) } else { value })
                })?
            }
        } else {
            let from = u8::highest(self.output_bits);
            let factor = if eight {
                u8::factor(from, 255)
            } else {
                Some(1)
            };
            match factor {
                Some(factor) => self.rgba(tiff, options, area, highest, |value: u8| {
                    from_u16(value.times(factor).into())
                })?,
                None => self.rgba(tiff, options, area, highest, |value: u8| {
                    from_u16(value.scale(from, 255).into())
                })?,
            }
        };
        Ok(Image::new(
            area.width as u32,
            area.height as u32,
            depth,
            self.alpha.is_some(),
            data,
        ))
    }

    fn rgba<T: Raw, S: Sample>(
        &self,
        tiff: &Tiff<'_>,
        options: &Options,
        area: Area,
        opaque: u16,
        convert: impl Fn(T) -> S + Sync,
    ) -> Result<Vec<S>, Error> {
        let opaque = S::from_u16(opaque);
        let width = area.width;
        let channels = self.output_channels(false);
        self.for_each_band::<T, S>(options, area, 4, |scratch, part, out| {
            let mut samples = std::mem::take(&mut scratch.band);
            samples.resize(out.len() / 4 * self.channels(), T::default());
            self.read_band(tiff, scratch, part, &mut samples)?;
            if self.signed {
                for sample in &mut samples {
                    *sample = sample.offset();
                }
            }
            let rows = samples.chunks_exact(width * self.channels());
            for (row, out) in rows.zip(out.chunks_exact_mut(width * 4)) {
                let row = if self.stored_as_output(false) {
                    row
                } else {
                    scratch.row.resize(width * channels, T::default());
                    self.convert_row(row, &mut scratch.row, false);
                    &scratch.row
                };
                let pixels = out.as_chunks_mut::<4>().0.iter_mut();
                match channels {
                    1 => {
                        for (pixel, &value) in pixels.zip(row) {
                            let value = convert(value);
                            *pixel = [value, value, value, opaque];
                        }
                    }
                    2 => {
                        for (pixel, &[value, alpha]) in pixels.zip(row.as_chunks::<2>().0) {
                            let value = convert(value);
                            *pixel = [value, value, value, convert(alpha)];
                        }
                    }
                    3 => {
                        for (pixel, &[r, g, b]) in pixels.zip(row.as_chunks::<3>().0) {
                            *pixel = [convert(r), convert(g), convert(b), opaque];
                        }
                    }
                    _ => {
                        for (pixel, &[r, g, b, a]) in pixels.zip(row.as_chunks::<4>().0) {
                            *pixel = [convert(r), convert(g), convert(b), convert(a)];
                        }
                    }
                }
            }
            scratch.band = samples;
            Ok(())
        })
    }

    /// Decodes a part of the page to its own channels and sample type.
    pub(crate) fn samples(
        &self,
        tiff: &Tiff<'_>,
        options: &Options,
        area: Area,
    ) -> Result<Samples, Error> {
        self.check_limits(options, area)?;
        // The operations that signed integers may need do the same to their bits. Collecting them
        // in place costs nothing.
        macro_rules! integers {
            ($unsigned:ty, $signed:ty, $plain:ident, $negative:ident) => {{
                let data: Vec<$unsigned> = self.native(tiff, options, area)?;
                if self.signed {
                    let data = data.into_iter().map(|value| value as $signed);
                    SampleData::$negative(data.collect())
                } else {
                    SampleData::$plain(data)
                }
            }};
        }
        let data = match self.sample_bytes() {
            8 if self.float => SampleData::F64(self.native(tiff, options, area)?),
            _ if self.float => SampleData::F32(self.native(tiff, options, area)?),
            1 => integers!(u8, i8, U8, I8),
            2 => integers!(u16, i16, U16, I16),
            4 => integers!(u32, i32, U32, I32),
            _ => integers!(u64, i64, U64, I64),
        };
        let colours = self.output_colours();
        // Other channels keep their place after the colours.
        let place = |alpha: Alpha| alpha.index - (self.channels() - self.extra_channels());
        let alpha = self.alpha.map(|alpha| (colours + place(alpha)) as u16);
        Ok(Samples {
            width: area.width as u32,
            height: area.height as u32,
            channels: self.output_channels(true) as u16,
            colours: colours as u16,
            alpha,
            data,
        })
    }

    fn native<T: Raw>(
        &self,
        tiff: &Tiff<'_>,
        options: &Options,
        area: Area,
    ) -> Result<Vec<T>, Error> {
        let channels = self.output_channels(true);
        if self.compression == Compression::None
            && !self.tiled
            && !self.planar
            && !self.reversed
            && self.stored_as_output(true)
            && area.width == self.width as usize
        {
            // One copy, without clearing the memory first: threads would only wait for it.
            let mut data = Vec::with_capacity(area.pixels() * channels);
            let row_bytes = self.row_bytes()?;
            let (mut row, end) = (area.y, area.y + area.height);
            while row < end {
                let skipped = row % self.chunk_height;
                let rows = (self.chunk_height - skipped).min(end - row);
                let strip = self.input(tiff, row / self.chunk_height)?;
                let bytes = strip.get(skipped * row_bytes..(skipped + rows) * row_bytes);
                T::append(
                    bytes.ok_or(Error::Decompression)?,
                    self.bits,
                    tiff.endian,
                    &mut data,
                );
                row += rows;
            }
            return Ok(data);
        }
        self.for_each_band::<T, T>(options, area, channels, |scratch, part, out| {
            if self.stored_as_output(true) {
                return self.read_band(tiff, scratch, part, out);
            }
            let mut samples = std::mem::take(&mut scratch.band);
            samples.resize(out.len() / channels * self.channels(), T::default());
            self.read_band(tiff, scratch, part, &mut samples)?;
            let rows = samples.chunks_exact(area.width * self.channels());
            for (row, out) in rows.zip(out.chunks_exact_mut(area.width * channels)) {
                self.convert_row(row, out, true);
            }
            scratch.band = samples;
            Ok(())
        })
    }

    /// Colour channels of a decoded image: gray or RGB.
    fn output_colours(&self) -> usize {
        match self.photometric.colour_channels() {
            Some(1) if self.photometric != Photometric::Palette => 1,
            _ => 3,
        }
    }

    /// Channels of the file after its colours.
    fn extra_channels(&self) -> usize {
        self.channels() - self.photometric.colour_channels().unwrap_or(0)
    }

    /// Channels of a decoded image: its colours, then alpha or, for `Samples`, every other channel.
    fn output_channels(&self, native: bool) -> usize {
        let others = if native {
            self.extra_channels()
        } else {
            usize::from(self.alpha.is_some())
        };
        self.output_colours() + others
    }

    /// The meaning of the samples `read_chunk` gives.
    fn decoded_photometric(&self) -> Photometric {
        if self.jpeg_rgb {
            Photometric::Rgb
        } else {
            self.photometric
        }
    }

    /// Whether the samples of the file are those of the image, without any conversion.
    fn stored_as_output(&self, native: bool) -> bool {
        matches!(
            self.decoded_photometric(),
            Photometric::BlackIsZero | Photometric::TransparencyMask | Photometric::Rgb
        ) && self.alpha.is_none_or(|alpha| !alpha.associated)
            && self.channels() == self.output_channels(native)
            && (!native || matches!(self.bits, 8 | 16 | 32 | 64))
    }

    /// Reads the samples of a part of a band, interleaved.
    fn read_band<T: Raw>(
        &self,
        tiff: &Tiff<'_>,
        scratch: &mut Scratch<T>,
        part: Area,
        out: &mut [T],
    ) -> Result<(), Error> {
        let (width, channels) = (self.width as usize, self.channels());
        let (band, skipped) = (part.y / self.chunk_height, part.y % self.chunk_height);
        // The dictionary coders can stop after the last row that is needed. The other ones only
        // know the whole chunk, or are as fast without this.
        let rows = match self.compression {
            _ if self.tiled => self.chunk_height,
            Compression::Jpeg | Compression::OldJpeg | Compression::WebP => {
                let first = band * self.chunk_height;
                self.chunk_height.min(self.height as usize - first)
            }
            _ => skipped + part.height,
        };
        if self.bits == 8
            && !self.tiled
            && !self.planar
            && self.ycbcr.subsampling == (1, 1)
            && (part.width, part.height) == (width, rows)
        {
            if let Some(bytes) = T::as_bytes(out) {
                return self.read_chunk(tiff, band, bytes, &mut scratch.other);
            }
        }
        let row_bytes = self.row_bytes()?;
        let across = width.div_ceil(self.chunk_width);
        let down = (self.height as usize).div_ceil(self.chunk_height);
        let planes = if self.planar { channels } else { 1 };
        // Interleaved samples per pixel of a chunk.
        let interleaved = if self.planar { 1 } else { channels };
        let chunk_bytes = row_bytes * rows;
        // Every byte is overwritten, or the chunk is an error.
        scratch.chunk.resize(chunk_bytes * planes, 0);
        for column in part.x / self.chunk_width..(part.x + part.width).div_ceil(self.chunk_width) {
            for (plane, chunk) in scratch.chunk.chunks_exact_mut(chunk_bytes).enumerate() {
                let index = plane * across * down + band * across + column;
                self.read_chunk(tiff, index, chunk, &mut scratch.other)?;
            }
            // The columns of the page that come from this chunk.
            let left = column * self.chunk_width;
            let start = left.max(part.x);
            let count = (left + self.chunk_width).min(part.x + part.width) - start;
            let before = (start - left) * interleaved;
            let targets = out.chunks_exact_mut(part.width * channels);
            for (y, row) in (skipped..).zip(targets) {
                let row = &mut row[(start - part.x) * channels..][..count * channels];
                let bytes = |plane: usize| &scratch.chunk[plane * chunk_bytes + y * row_bytes..];
                if !self.planar {
                    let bytes = &bytes(0)[..row_bytes];
                    self.unpack(bytes, before, tiff.endian, &mut scratch.other_row, row);
                    continue;
                }
                scratch
                    .row
                    .resize((count * channels).max(scratch.row.len()), T::default());
                let samples = &mut scratch.row[..count * channels];
                for (plane, samples) in samples.chunks_exact_mut(count).enumerate() {
                    let bytes = &bytes(plane)[..row_bytes];
                    self.unpack(bytes, before, tiff.endian, &mut scratch.other_row, samples);
                }
                interleave(samples, count, row);
            }
        }
        Ok(())
    }

    /// Reads the samples of a row of a chunk, except the `skipped` first ones.
    fn unpack<T: Raw>(
        &self,
        bytes: &[u8],
        skipped: usize,
        endian: Endian,
        scratch: &mut Vec<T>,
        out: &mut [T],
    ) {
        let bits = skipped * usize::from(self.bits);
        if bits % 8 == 0 {
            T::unpack(&bytes[bits / 8..], self.bits, endian, out);
        } else {
            scratch.resize(skipped + out.len(), T::default());
            T::unpack(bytes, self.bits, endian, scratch);
            out.copy_from_slice(&scratch[skipped..]);
        }
    }

    /// The data of a strip or tile.
    fn input<'a>(&self, tiff: &Tiff<'a>, index: usize) -> Result<Cow<'a, [u8]>, Error> {
        // `parse_layout` has checked the number of strips, and that they are inside the file.
        let location = self.offsets.get(index).zip(self.byte_counts.get(index));
        let (&offset, &count) = location.ok_or(Error::Corrupt("missing strip"))?;
        tiff.source.read(offset, self.input_size(count) as usize)
    }

    /// The bytes to read of a strip or tile of `count` bytes. No coder makes data much larger: the
    /// rest cannot be needed, and may be huge.
    fn input_size(&self, count: u64) -> u64 {
        let most = (4 * self.chunk_width as u64).saturating_mul(self.chunk_height as u64);
        let most = most.saturating_mul(self.channels() as u64 * u64::from(self.bits).div_ceil(8));
        count.min(most.saturating_add(1 << 20))
    }

    /// Reads a strip or tile as rows of packed samples.
    fn read_chunk(
        &self,
        tiff: &Tiff<'_>,
        index: usize,
        out: &mut [u8],
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let input = &*self.input(tiff, index)?;
        let channels = if self.planar { 1 } else { self.channels() };
        let context = Context {
            compression: self.compression,
            reversed: self.reversed,
            width: self.chunk_width,
            channels,
            two_dimensional: self.two_dimensional,
            jpeg_tables: &self.jpeg_tables,
            old_jpeg: self.old_jpeg.as_ref(),
            jpeg_rgb: self.jpeg_rgb,
        };
        let row_bytes = self.row_bytes()?;
        if self.ycbcr.subsampling != (1, 1) {
            let (horizontal, vertical) = self.ycbcr.subsampling;
            let rows = out.len() / row_bytes;
            // Units of `horizontal * vertical` luma samples, one Cb and one Cr.
            let unit = horizontal * vertical + 2;
            let unit_row = self.chunk_width.div_ceil(horizontal) * unit;
            scratch.resize(unit_row * rows.div_ceil(vertical), 0);
            decompress(&context, input, scratch)?;
            for (y, row) in out.chunks_exact_mut(row_bytes).enumerate() {
                let units = scratch[y / vertical * unit_row..].chunks_exact(unit);
                let first = y % vertical * horizontal;
                for (pixels, unit) in row.chunks_mut(3 * horizontal).zip(units) {
                    let (luma, chroma) = unit.split_at(horizontal * vertical);
                    for (pixel, &luma) in pixels.chunks_exact_mut(3).zip(&luma[first..]) {
                        pixel.copy_from_slice(&[luma, chroma[0], chroma[1]]);
                    }
                }
            }
            return Ok(());
        }
        decompress(&context, input, out)?;
        if self.predictor != 1 {
            for row in out.chunks_exact_mut(row_bytes) {
                self.undo_predictor(row, channels, tiff.endian, scratch);
            }
        }
        Ok(())
    }

    /// Adds back to each sample of a row the one before it in its channel.
    fn undo_predictor(
        &self,
        row: &mut [u8],
        channels: usize,
        endian: Endian,
        scratch: &mut Vec<u8>,
    ) {
        if self.predictor == 3 {
            // The bytes of the row are grouped by weight, highest first.
            accumulate_bytes(row, channels, scratch);
            scratch.clear();
            scratch.extend_from_slice(row);
            let size = usize::from(self.bits / 8);
            let count = row.len() / size;
            for (weight, bytes) in scratch.chunks_exact(count).enumerate() {
                let position = match endian {
                    Endian::Big => weight,
                    Endian::Little => size - 1 - weight,
                };
                for (sample, &byte) in row.chunks_exact_mut(size).zip(bytes) {
                    sample[position] = byte;
                }
            }
            return;
        }
        match (self.bits, endian) {
            (16, Endian::Little) => accumulate(row, channels, u16::from_le_bytes, u16::to_le_bytes),
            (16, Endian::Big) => accumulate(row, channels, u16::from_be_bytes, u16::to_be_bytes),
            (32, Endian::Little) => accumulate(row, channels, u32::from_le_bytes, u32::to_le_bytes),
            (32, Endian::Big) => accumulate(row, channels, u32::from_be_bytes, u32::to_be_bytes),
            (64, Endian::Little) => accumulate(row, channels, u64::from_le_bytes, u64::to_le_bytes),
            (64, Endian::Big) => accumulate(row, channels, u64::from_be_bytes, u64::to_be_bytes),
            _ => accumulate_bytes(row, channels, scratch),
        }
    }

    /// Converts a row to the channels of the image: gray or RGB, and straight alpha. The ones of
    /// `Samples` span the full range of their type; the other ones keep the range of the file.
    fn convert_row<T: Raw>(&self, row: &[T], out: &mut [T], native: bool) {
        let highest = T::highest(self.bits);
        // Palettes have 8-bit colours whatever the depth of the file.
        let to = if native || self.photometric == Photometric::Palette {
            T::FULL
        } else {
            highest
        };
        match T::factor(highest, to) {
            Some(factor) => self.convert_scaled(row, out, to, native, |v| v.times(factor)),
            None => self.convert_scaled(row, out, to, native, |v| v.scale(highest, to)),
        }
    }

    #[inline(always)]
    fn convert_scaled<T: Raw>(
        &self,
        row: &[T],
        out: &mut [T],
        to: T,
        native: bool,
        scale: impl Fn(T) -> T + Copy,
    ) {
        let highest = T::highest(self.bits);
        match self.decoded_photometric() {
            Photometric::WhiteIsZero => {
                self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| {
                    [scale(pixel[0].invert(highest))]
                })
            }
            Photometric::Rgb => {
                self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| {
                    [pixel[0], pixel[1], pixel[2]].map(scale)
                })
            }
            Photometric::Palette => {
                self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| {
                    let colour = self.palette.get(usize::from(pixel[0].to_u16()));
                    colour.copied().unwrap_or_default().map(T::from_u8)
                });
            }
            Photometric::Cmyk => {
                self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| {
                    [pixel[0], pixel[1], pixel[2]].map(|ink| scale(ink.ink(pixel[3], highest)))
                })
            }
            Photometric::YCbCr => {
                self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| {
                    let [y, cb, cr] = [pixel[0], pixel[1], pixel[2]].map(T::to_u8);
                    match &self.ycbcr.custom {
                        None => jpeg::ycbcr_to_rgb(y, cb, cr),
                        Some(matrix) => matrix.rgb(y, cb, cr),
                    }
                    .map(T::from_u8)
                })
            }
            lab @ (Photometric::CieLab | Photometric::IccLab) => {
                self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| {
                    let values = [pixel[0], pixel[1], pixel[2]].map(T::to_u16);
                    lab_to_rgb(values, self.bits, lab == Photometric::CieLab).map(T::from_u16)
                });
            }
            _ => self.convert_pixels(row, out, to, native, scale, |pixel: &[T]| [scale(pixel[0])]),
        }
    }

    #[inline(always)]
    fn convert_pixels<T: Raw, const COLOURS: usize>(
        &self,
        row: &[T],
        out: &mut [T],
        to: T,
        native: bool,
        scale: impl Fn(T) -> T,
        colours: impl Fn(&[T]) -> [T; COLOURS],
    ) {
        // What follows the colours.
        let others = match self.alpha {
            _ if native => self.channels() - self.extra_channels()..self.channels(),
            Some(alpha) => alpha.index..alpha.index + 1,
            None => 0..0,
        };
        if others.is_empty() {
            let out = out.as_chunks_mut::<COLOURS>().0;
            // The usual numbers of channels as constants, for the compiler to vectorize.
            match self.channels() {
                1 => {
                    for (out, pixel) in out.iter_mut().zip(row.as_chunks::<1>().0) {
                        *out = colours(pixel);
                    }
                }
                3 => {
                    for (out, pixel) in out.iter_mut().zip(row.as_chunks::<3>().0) {
                        *out = colours(pixel);
                    }
                }
                channels => {
                    for (out, pixel) in out.iter_mut().zip(row.chunks_exact(channels)) {
                        *out = colours(pixel);
                    }
                }
            }
            return;
        }
        let associated = self.alpha.filter(|alpha| alpha.associated);
        let pixels = row.chunks_exact(self.channels());
        for (out, pixel) in out.chunks_exact_mut(COLOURS + others.len()).zip(pixels) {
            let mut colour = colours(pixel);
            if let Some(alpha) = associated {
                let opacity = scale(pixel[alpha.index]);
                colour = colour.map(|value| value.divide(opacity, to));
            }
            let (target, rest) = out.split_at_mut(COLOURS);
            target.copy_from_slice(&colour);
            for (out, &sample) in rest.iter_mut().zip(&pixel[others.clone()]) {
                *out = scale(sample);
            }
        }
    }
}

/// Converts CIE L*a*b* values relative to a D50 white, as printing uses, to sRGB.
// shortcut: the WhitePoint tag is ignored, to read if files with another white turn up.
fn lab_to_rgb(lab: [u16; 3], bits: u8, signed: bool) -> [u16; 3] {
    let value = |stored: u16| match (bits, signed) {
        (8, true) => f32::from(stored as i8),
        (8, false) => f32::from(stored) - 128.0,
        (_, true) => f32::from(stored as i16) / 256.0,
        (_, false) => f32::from(stored) / 256.0 - 128.0,
    };
    // In 16 bits, ICC profiles store 100 as 0xFF00.
    let highest = match (bits, signed) {
        (8, _) => 255.0,
        (_, true) => 65535.0,
        (_, false) => 65280.0,
    };
    let y = (f32::from(lab[0]) * 100.0 / highest + 16.0) / 116.0;
    let light = |value: f32| {
        if value > 6.0 / 29.0 {
            value * value * value
        } else {
            (value - 4.0 / 29.0) * (108.0 / 841.0)
        }
    };
    let x = light(y + value(lab[1]) / 500.0);
    let z = light(y - value(lab[2]) / 200.0);
    let y = light(y);
    // From shares of the D50 white to linear sRGB, by way of the Bradford adaptation to D65.
    [
        [3.021_727, -1.616_867, -0.404_86],
        [-0.943_748, 1.916_141, 0.027_607],
        [0.069_371, -0.228_991, 1.159_62],
    ]
    .map(|[by_x, by_y, by_z]: [f32; 3]| {
        let linear = by_x * x + by_y * y + by_z * z;
        let value = if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        // `as` clamps.
        (value * 65535.0 + 0.5) as u16
    })
}

/// Interleaves the planes of a row, of `count` samples each.
pub(crate) fn interleave<T: Copy>(planes: &[T], count: usize, row: &mut [T]) {
    if planes.len() == 3 * count {
        // The usual case, for the compiler to vectorize.
        let (red, rest) = planes.split_at(count);
        let (green, blue) = rest.split_at(count);
        let pixels = row.as_chunks_mut::<3>().0.iter_mut();
        for (pixel, ((&red, &green), &blue)) in pixels.zip(red.iter().zip(green).zip(blue)) {
            *pixel = [red, green, blue];
        }
        return;
    }
    let channels = planes.len() / count;
    for (channel, plane) in planes.chunks_exact(count).enumerate() {
        for (pixel, &sample) in row.chunks_exact_mut(channels).zip(plane) {
            pixel[channel] = sample;
        }
    }
}

fn accumulate_bytes(row: &mut [u8], channels: usize, scratch: &mut Vec<u8>) {
    match channels {
        1 if row.len() >= 16 => accumulate_wide::<16>(row, &[1, 2, 4, 8], scratch),
        2 if row.len() >= 16 => accumulate_wide::<16>(row, &[2, 4, 8], scratch),
        3 if row.len() >= 24 => accumulate_wide::<24>(row, &[3, 6, 12], scratch),
        4 if row.len() >= 32 => accumulate_wide::<32>(row, &[4, 8, 16], scratch),
        _ => accumulate(row, channels, |[byte]| byte, |byte| [byte]),
    }
}

/// Adds up samples of one byte in a few passes, each of which the compiler vectorizes: every one
/// adds the sums of twice as many samples, `steps` bytes before. The last one adds the `WIDTH`
/// sums before.
fn accumulate_wide<const WIDTH: usize>(row: &mut [u8], steps: &[usize], scratch: &mut Vec<u8>) {
    scratch.resize(2 * row.len(), 0);
    let (mut from, mut to) = scratch.split_at_mut(row.len());
    from.copy_from_slice(row);
    for &step in steps {
        to[..step].copy_from_slice(&from[..step]);
        let pairs = from[step..].iter().zip(&*from);
        for (target, (&sample, &before)) in to[step..].iter_mut().zip(pairs) {
            *target = sample.wrapping_add(before);
        }
        (from, to) = (to, from);
    }
    let mut sums = [0u8; WIDTH];
    let (samples, rest) = from.as_chunks::<WIDTH>();
    let (targets, last) = row.as_chunks_mut::<WIDTH>();
    for (target, samples) in targets.iter_mut().zip(samples) {
        for (sum, &sample) in sums.iter_mut().zip(samples) {
            *sum = sum.wrapping_add(sample);
        }
        *target = sums;
    }
    for (target, (&sum, &sample)) in last.iter_mut().zip(sums.iter().zip(rest)) {
        *target = sum.wrapping_add(sample);
    }
}

/// Adds to each sample of `SIZE` bytes the one `channels` before it.
#[inline(always)]
fn accumulate<T: Copy + Default + WrappingAdd, const SIZE: usize>(
    row: &mut [u8],
    channels: usize,
    read: impl Fn([u8; SIZE]) -> T,
    write: impl Fn(T) -> [u8; SIZE],
) {
    let samples = row.as_chunks_mut::<SIZE>().0;
    // The usual numbers of channels as constants: the sums stay in registers.
    match channels {
        1 => accumulate_pixels::<T, SIZE, 1>(samples, read, write),
        3 => accumulate_pixels::<T, SIZE, 3>(samples, read, write),
        4 => accumulate_pixels::<T, SIZE, 4>(samples, read, write),
        _ => {
            for index in channels..samples.len() {
                let sum = read(samples[index]).add(read(samples[index - channels]));
                samples[index] = write(sum);
            }
        }
    }
}

#[inline(always)]
fn accumulate_pixels<T: Copy + Default + WrappingAdd, const SIZE: usize, const CHANNELS: usize>(
    samples: &mut [[u8; SIZE]],
    read: impl Fn([u8; SIZE]) -> T,
    write: impl Fn(T) -> [u8; SIZE],
) {
    let mut sums = [T::default(); CHANNELS];
    for pixel in samples.as_chunks_mut::<CHANNELS>().0 {
        for (sum, sample) in sums.iter_mut().zip(pixel) {
            *sum = sum.add(read(*sample));
            *sample = write(*sum);
        }
    }
}

trait WrappingAdd {
    fn add(self, other: Self) -> Self;
}

macro_rules! wrapping_add {
    ($($type:ty)+) => {
        $(impl WrappingAdd for $type {
            #[inline(always)]
            fn add(self, other: Self) -> Self {
                self.wrapping_add(other)
            }
        })+
    };
}

wrapping_add!(u8 u16 u32 u64);

impl YCbCrMatrix {
    fn rgb(&self, y: u8, cb: u8, cr: u8) -> [u8; 3] {
        let [y_black, y_white, cb_black, cb_white, cr_black, cr_white] = self.reference;
        let [red, green, blue] = self.luma;
        let y = (f32::from(y) - y_black) * 255.0 / (y_white - y_black);
        let cb = (f32::from(cb) - cb_black) * 127.0 / (cb_white - cb_black);
        let cr = (f32::from(cr) - cr_black) * 127.0 / (cr_white - cr_black);
        let r = y + cr * (2.0 - 2.0 * red);
        let b = y + cb * (2.0 - 2.0 * blue);
        let g = (y - red * r - blue * b) / green;
        // `as` clamps.
        [r, g, b].map(|value| (value + 0.5) as u8)
    }
}
