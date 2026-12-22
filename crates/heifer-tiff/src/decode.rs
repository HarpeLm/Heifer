//! TIFF tag interpretation and pixel decoding.

use heifer_core::Image;

use crate::Options;
use crate::compression::decompress;
use crate::error::Error;
use crate::ifd::{Endian, Ifd, IfdEntry, Tiff, read_u16, write_u16};
use crate::tags::{Compression, Orientation, Photometric, tag};

/// The layout of a decoded page, parsed from its IFD.
pub(crate) struct Layout {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bits: u8,
    pub(crate) output_bits: u8,
    pub(crate) spp: u8,
    pub(crate) compression: Compression,
    pub(crate) photometric: Photometric,
    pub(crate) orientation: Orientation,
    pub(crate) predictor: u16,
    pub(crate) planar: u16,
    pub(crate) fill_order: u16,
    pub(crate) has_alpha: bool,
    pub(crate) colour_channels: usize,
    pub(crate) color_map: Option<Vec<u16>>,
    pub(crate) data: DataLayout,
}

pub(crate) enum DataLayout {
    Strips {
        rows_per_strip: u32,
        offsets: Vec<u64>,
        byte_counts: Vec<u64>,
    },
    Tiles {
        width: u32,
        length: u32,
        offsets: Vec<u64>,
        byte_counts: Vec<u64>,
    },
}

pub(crate) fn decode(data: &[u8], options: &Options) -> Result<Image, Error> {
    let tiff = Tiff::parse(data)?;
    let ifd = tiff.ifd(tiff.first_ifd)?;
    let layout = parse_layout(&tiff, &ifd, options)?;
    decode_layout(&tiff, &layout)
}

pub(crate) fn decode_page(data: &[u8], page: usize, options: &Options) -> Result<Image, Error> {
    let tiff = Tiff::parse(data)?;
    let mut offset = tiff.first_ifd;
    let mut seen: Vec<u64> = Vec::new();
    for _ in 0..page {
        if offset == 0 {
            return Err(Error::Corrupt("page index out of range"));
        }
        if seen.contains(&offset) {
            return Err(Error::Corrupt("IFD cycle"));
        }
        if seen.len() >= 1024 {
            return Err(Error::Corrupt("too many IFDs"));
        }
        seen.push(offset);
        offset = tiff.ifd(offset)?.next;
    }
    if offset == 0 {
        return Err(Error::Corrupt("page index out of range"));
    }
    if seen.contains(&offset) {
        return Err(Error::Corrupt("IFD cycle"));
    }
    let ifd = tiff.ifd(offset)?;
    let layout = parse_layout(&tiff, &ifd, options)?;
    decode_layout(&tiff, &layout)
}

pub(crate) fn decode_all(data: &[u8], options: &Options) -> Result<Vec<Image>, Error> {
    let tiff = Tiff::parse(data)?;
    let mut images = Vec::new();
    let mut offset = tiff.first_ifd;
    let mut seen: Vec<u64> = Vec::new();
    let mut total_bytes = 0u64;
    while offset != 0 {
        if seen.contains(&offset) || seen.len() >= 1024 {
            return Err(Error::Corrupt("IFD cycle"));
        }
        seen.push(offset);
        let ifd = tiff.ifd(offset)?;
        let layout = parse_layout(&tiff, &ifd, options)?;
        let pixels = u64::from(layout.width)
            .checked_mul(u64::from(layout.height))
            .ok_or(Error::Limits)?;
        let bytes = pixels.checked_mul(8).ok_or(Error::Limits)?;
        total_bytes = total_bytes.checked_add(bytes).ok_or(Error::Limits)?;
        if total_bytes > options.max_alloc {
            return Err(Error::Limits);
        }
        images.push(decode_layout(&tiff, &layout)?);
        offset = ifd.next;
    }
    Ok(images)
}

pub(crate) fn parse_layout(tiff: &Tiff<'_>, ifd: &Ifd, options: &Options) -> Result<Layout, Error> {
    let data = tiff.data;
    let endian = tiff.endian;

    let width = required_u32(ifd, data, endian, tag::IMAGE_WIDTH, "ImageWidth")?;
    let height = required_u32(ifd, data, endian, tag::IMAGE_LENGTH, "ImageLength")?;
    if width == 0 || height == 0 {
        return Err(Error::InvalidTag("ImageWidth/ImageLength"));
    }

    let spp =
        optional_u16(ifd, data, endian, tag::SAMPLES_PER_PIXEL, "SamplesPerPixel")?.unwrap_or(1);
    if !(1..=4).contains(&spp) {
        return Err(Error::UnsupportedSamplesPerPixel(spp));
    }

    let bits_values = if let Some(entry) = ifd.entry(tag::BITS_PER_SAMPLE) {
        if entry.count != 1 && entry.count != u64::from(spp) {
            return Err(Error::InvalidTag("BitsPerSample"));
        }
        entry.u16_values(data, endian, "BitsPerSample")?
    } else {
        vec![1]
    };
    let bits_value = *bits_values
        .first()
        .ok_or(Error::InvalidTag("BitsPerSample"))?;
    if bits_values.iter().any(|&value| value != bits_value)
        || (bits_values.len() != 1 && bits_values.len() != usize::from(spp))
    {
        return Err(Error::InvalidTag("BitsPerSample"));
    }
    if !matches!(bits_value, 1 | 2 | 4 | 8 | 16) {
        return Err(Error::UnsupportedBitsPerSample(bits_value));
    }
    let bits = bits_value as u8;

    let photometric_value = required_u16(
        ifd,
        data,
        endian,
        tag::PHOTOMETRIC_INTERPRETATION,
        "PhotometricInterpretation",
    )?;
    let photometric = Photometric::from_u16(photometric_value);
    let colour_channels = photometric
        .colour_channels()
        .ok_or(Error::UnsupportedPhotometric(photometric_value))?;
    if usize::from(spp) < colour_channels {
        return Err(Error::InvalidTag("SamplesPerPixel"));
    }
    if usize::from(spp) > colour_channels + 1 {
        return Err(Error::UnsupportedSamplesPerPixel(spp));
    }
    let has_alpha = usize::from(spp) > colour_channels;

    let compression = Compression::from_u16(
        optional_u16(ifd, data, endian, tag::COMPRESSION, "Compression")?.unwrap_or(1),
    );
    if let Compression::Other(value) = compression {
        return Err(Error::UnsupportedCompression(value));
    }

    let planar = optional_u16(
        ifd,
        data,
        endian,
        tag::PLANAR_CONFIGURATION,
        "PlanarConfiguration",
    )?
    .unwrap_or(1);
    if planar != 1 && planar != 2 {
        return Err(Error::UnsupportedPlanarConfiguration(planar));
    }

    let predictor = optional_u16(ifd, data, endian, tag::PREDICTOR, "Predictor")?.unwrap_or(1);
    if predictor != 1 && predictor != 2 {
        return Err(Error::UnsupportedPredictor(predictor));
    }
    if predictor == 2 && bits < 8 {
        return Err(Error::InvalidTag("Predictor"));
    }

    let fill_order = optional_u16(ifd, data, endian, tag::FILL_ORDER, "FillOrder")?.unwrap_or(1);
    if fill_order != 1 && fill_order != 2 {
        return Err(Error::UnsupportedFillOrder(fill_order));
    }

    let sample_formats = if let Some(entry) = ifd.entry(tag::SAMPLE_FORMAT) {
        if entry.count != 1 && entry.count != u64::from(spp) {
            return Err(Error::InvalidTag("SampleFormat"));
        }
        entry.u16_values(data, endian, "SampleFormat")?
    } else {
        vec![1]
    };
    if sample_formats.iter().any(|&value| value != 1)
        || (sample_formats.len() != 1 && sample_formats.len() != usize::from(spp))
    {
        let value = sample_formats.first().copied().unwrap_or(1);
        return Err(Error::UnsupportedSampleFormat(value));
    }

    if let Some(entry) = ifd.entry(tag::EXTRA_SAMPLES) {
        if entry.count > u64::from(spp) {
            return Err(Error::InvalidTag("ExtraSamples"));
        }
        let extra = entry.u16_values(data, endian, "ExtraSamples")?;
        if extra.len() > usize::from(spp) - colour_channels {
            return Err(Error::InvalidTag("ExtraSamples"));
        }
        if extra.iter().any(|&value| value > 2) {
            return Err(Error::InvalidTag("ExtraSamples"));
        }
        let alpha = extra.iter().any(|&value| value == 1 || value == 2);
        if alpha && !has_alpha {
            return Err(Error::InvalidTag("ExtraSamples"));
        }
    }

    if photometric == Photometric::Palette && bits > 8 {
        return Err(Error::UnsupportedBitsPerSample(bits_value));
    }
    if photometric == Photometric::Cmyk && spp != 4 {
        return Err(Error::UnsupportedSamplesPerPixel(spp));
    }
    if photometric == Photometric::YCbCr {
        if bits != 8 {
            return Err(Error::UnsupportedBitsPerSample(bits_value));
        }
        if spp != 3 {
            return Err(Error::UnsupportedSamplesPerPixel(spp));
        }
        let subsampling = match ifd.entry(tag::YCBCR_SUBSAMPLING) {
            Some(entry) => {
                if entry.count != 2 {
                    return Err(Error::InvalidTag("YCbCrSubSampling"));
                }
                let values = entry.u16_values(data, endian, "YCbCrSubSampling")?;
                match values.as_slice() {
                    [horizontal, vertical] => [*horizontal, *vertical],
                    _ => return Err(Error::InvalidTag("YCbCrSubSampling")),
                }
            }
            None => [2, 2],
        };
        if subsampling != [1, 1] {
            return Err(Error::UnsupportedSubSampling(
                subsampling[0],
                subsampling[1],
            ));
        }
    }
    if photometric == Photometric::TransparencyMask && spp != 1 {
        return Err(Error::UnsupportedSamplesPerPixel(spp));
    }

    let color_map = if photometric == Photometric::Palette {
        let entry = ifd
            .entry(tag::COLOR_MAP)
            .ok_or(Error::MissingTag("ColorMap"))?;
        let entries = 1u64 << bits;
        if entry.count != 3 * entries {
            return Err(Error::InvalidTag("ColorMap"));
        }
        let values = entry.u16_values(data, endian, "ColorMap")?;
        if values.len() < 3 * entries as usize {
            return Err(Error::InvalidTag("ColorMap"));
        }
        Some(values)
    } else {
        None
    };

    let orientation = Orientation::from_u16(
        optional_u16(ifd, data, endian, tag::ORIENTATION, "Orientation")?.unwrap_or(1),
    );

    let output_bits = match photometric {
        Photometric::Palette | Photometric::YCbCr => 8,
        _ => bits,
    };

    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(Error::Limits)?;
    if pixels > options.max_pixels {
        return Err(Error::Limits);
    }
    let plane_bytes = pixels
        .checked_mul(u64::from(spp))
        .and_then(|value| value.checked_mul(2))
        .ok_or(Error::Limits)?;
    let output_bytes = pixels.checked_mul(8).ok_or(Error::Limits)?;
    if plane_bytes.checked_add(output_bytes).ok_or(Error::Limits)? > options.max_alloc {
        return Err(Error::Limits);
    }

    let samples_per_pixel = if planar == 1 { usize::from(spp) } else { 1 };
    let planes: u64 = if planar == 2 { u64::from(spp) } else { 1 };
    let has_tiles = ifd.has(tag::TILE_OFFSETS)
        || ifd.has(tag::TILE_WIDTH)
        || ifd.has(tag::TILE_LENGTH)
        || ifd.has(tag::TILE_BYTE_COUNTS);
    let data_layout = if has_tiles {
        let tile_width = required_u32(ifd, data, endian, tag::TILE_WIDTH, "TileWidth")?;
        let tile_length = required_u32(ifd, data, endian, tag::TILE_LENGTH, "TileLength")?;
        if tile_width == 0 || tile_length == 0 {
            return Err(Error::InvalidTag("TileWidth/TileLength"));
        }
        let per_plane = u64::from(div_ceil(width, tile_width))
            .checked_mul(u64::from(div_ceil(height, tile_length)))
            .ok_or(Error::Limits)?;
        let expected = per_plane.checked_mul(planes).ok_or(Error::Limits)?;
        let expected_usize = usize::try_from(expected).map_err(|_| Error::Limits)?;
        let tile_row_bytes = row_bytes(tile_width, samples_per_pixel, bits)?;
        let tile_length_usize = usize::try_from(tile_length).map_err(|_| Error::Limits)?;
        let tile_bytes = tile_row_bytes
            .checked_mul(tile_length_usize)
            .ok_or(Error::Limits)?;
        if tile_bytes as u64 > options.max_alloc {
            return Err(Error::Limits);
        }
        let offsets = exact_u64_values(
            ifd,
            data,
            endian,
            tag::TILE_OFFSETS,
            "TileOffsets",
            expected,
        )?;
        let byte_counts = exact_u64_values(
            ifd,
            data,
            endian,
            tag::TILE_BYTE_COUNTS,
            "TileByteCounts",
            expected,
        )?;
        validate_offsets(data, &offsets, &byte_counts, expected_usize)?;
        DataLayout::Tiles {
            width: tile_width,
            length: tile_length,
            offsets,
            byte_counts,
        }
    } else {
        let offsets_entry = ifd
            .entry(tag::STRIP_OFFSETS)
            .ok_or(Error::MissingTag("StripOffsets"))?;
        let byte_counts_entry = ifd
            .entry(tag::STRIP_BYTE_COUNTS)
            .ok_or(Error::MissingTag("StripByteCounts"))?;
        let rows_per_strip =
            optional_u32(ifd, data, endian, tag::ROWS_PER_STRIP, "RowsPerStrip")?.unwrap_or(height);
        if rows_per_strip == 0 {
            return Err(Error::InvalidTag("RowsPerStrip"));
        }
        let per_plane = u64::from(div_ceil(height, rows_per_strip));
        let expected = per_plane.checked_mul(planes).ok_or(Error::Limits)?;
        let expected_usize = usize::try_from(expected).map_err(|_| Error::Limits)?;
        if offsets_entry.count != expected || byte_counts_entry.count != expected {
            return Err(Error::InvalidTag("StripOffsets/StripByteCounts"));
        }
        let offsets = offsets_entry.u64_values(data, endian, "StripOffsets")?;
        let byte_counts = byte_counts_entry.u64_values(data, endian, "StripByteCounts")?;
        validate_offsets(data, &offsets, &byte_counts, expected_usize)?;
        DataLayout::Strips {
            rows_per_strip,
            offsets,
            byte_counts,
        }
    };

    Ok(Layout {
        width,
        height,
        bits,
        output_bits,
        spp: u8::try_from(spp).map_err(|_| Error::Limits)?,
        compression,
        photometric,
        orientation,
        predictor,
        planar,
        fill_order,
        has_alpha,
        colour_channels,
        color_map,
        data: data_layout,
    })
}

fn decode_layout(tiff: &Tiff<'_>, layout: &Layout) -> Result<Image, Error> {
    let width = usize::try_from(layout.width).map_err(|_| Error::Limits)?;
    let height = usize::try_from(layout.height).map_err(|_| Error::Limits)?;
    let pixels = width.checked_mul(height).ok_or(Error::Limits)?;
    let spp = usize::from(layout.spp);
    let mut planes: Vec<Vec<u16>> = Vec::with_capacity(spp);
    for _ in 0..spp {
        planes.push(vec![0u16; pixels]);
    }
    let samples_per_pixel = if layout.planar == 1 { spp } else { 1 };

    match &layout.data {
        DataLayout::Strips {
            rows_per_strip,
            offsets,
            byte_counts,
        } => {
            let rows_per_strip_u32 = *rows_per_strip;
            let rows_per_strip = usize::try_from(rows_per_strip_u32).map_err(|_| Error::Limits)?;
            let per_plane = usize::try_from(div_ceil(layout.height, rows_per_strip_u32))
                .map_err(|_| Error::Limits)?;
            let total = per_plane
                .checked_mul(if layout.planar == 2 { spp } else { 1 })
                .ok_or(Error::Limits)?;
            let row_bytes = row_bytes(layout.width, samples_per_pixel, layout.bits)?;
            for strip in 0..total {
                let (plane, strip_in_plane) = if layout.planar == 2 {
                    (Some(strip / per_plane), strip % per_plane)
                } else {
                    (None, strip)
                };
                let y0 = strip_in_plane
                    .checked_mul(rows_per_strip)
                    .ok_or(Error::Corrupt("strip position"))?;
                if y0 >= height {
                    return Err(Error::Corrupt("strip position"));
                }
                let rows = (height - y0).min(rows_per_strip);
                let expected = row_bytes.checked_mul(rows).ok_or(Error::Limits)?;
                let mut raw = strip_data(
                    tiff,
                    offsets,
                    byte_counts,
                    strip,
                    expected,
                    layout.compression,
                )?;
                if layout.predictor == 2 {
                    undo_predictor(
                        &mut raw,
                        row_bytes,
                        rows,
                        samples_per_pixel,
                        layout.bits,
                        tiff.endian,
                    )?;
                }
                for row in 0..rows {
                    let start = row.checked_mul(row_bytes).ok_or(Error::Decompression)?;
                    let end = start.checked_add(row_bytes).ok_or(Error::Decompression)?;
                    let row_data = raw.get(start..end).ok_or(Error::Decompression)?;
                    let offset = (y0 + row)
                        .checked_mul(width)
                        .ok_or(Error::Corrupt("pixel row"))?;
                    let format = RowFormat {
                        bits: layout.bits,
                        endian: tiff.endian,
                        fill_order: layout.fill_order,
                    };
                    if let Some(plane) = plane {
                        fill_planar_row(row_data, width, format, &mut planes[plane], offset)?;
                    } else {
                        fill_chunky_row(row_data, width, spp, format, &mut planes, offset)?;
                    }
                }
            }
        }
        DataLayout::Tiles {
            width: tile_width,
            length: tile_length,
            offsets,
            byte_counts,
        } => {
            let tile_width_u32 = *tile_width;
            let tile_length_u32 = *tile_length;
            let tile_width = usize::try_from(tile_width_u32).map_err(|_| Error::Limits)?;
            let tile_length = usize::try_from(tile_length_u32).map_err(|_| Error::Limits)?;
            let across = usize::try_from(div_ceil(layout.width, tile_width_u32))
                .map_err(|_| Error::Limits)?;
            let down = usize::try_from(div_ceil(layout.height, tile_length_u32))
                .map_err(|_| Error::Limits)?;
            let per_plane = across.checked_mul(down).ok_or(Error::Limits)?;
            let total = per_plane
                .checked_mul(if layout.planar == 2 { spp } else { 1 })
                .ok_or(Error::Limits)?;
            let tile_row_bytes = row_bytes(tile_width_u32, samples_per_pixel, layout.bits)?;
            let expected = tile_row_bytes
                .checked_mul(tile_length)
                .ok_or(Error::Limits)?;
            for tile in 0..total {
                let (plane, tile_in_plane) = if layout.planar == 2 {
                    (Some(tile / per_plane), tile % per_plane)
                } else {
                    (None, tile)
                };
                let tile_x = tile_in_plane % across;
                let tile_y = tile_in_plane / across;
                let tile_x_offset = tile_x
                    .checked_mul(tile_width)
                    .ok_or(Error::Corrupt("tile position"))?;
                let tile_y_offset = tile_y
                    .checked_mul(tile_length)
                    .ok_or(Error::Corrupt("tile position"))?;
                let copy_width = width.saturating_sub(tile_x_offset).min(tile_width);
                let copy_height = height.saturating_sub(tile_y_offset).min(tile_length);
                let mut raw = strip_data(
                    tiff,
                    offsets,
                    byte_counts,
                    tile,
                    expected,
                    layout.compression,
                )?;
                if layout.predictor == 2 {
                    undo_predictor(
                        &mut raw,
                        tile_row_bytes,
                        tile_length,
                        samples_per_pixel,
                        layout.bits,
                        tiff.endian,
                    )?;
                }
                for row in 0..copy_height {
                    let start = row
                        .checked_mul(tile_row_bytes)
                        .ok_or(Error::Decompression)?;
                    let end = start
                        .checked_add(tile_row_bytes)
                        .ok_or(Error::Decompression)?;
                    let row_data = raw.get(start..end).ok_or(Error::Decompression)?;
                    let offset = (tile_y_offset + row)
                        .checked_mul(width)
                        .and_then(|value| value.checked_add(tile_x_offset))
                        .ok_or(Error::Corrupt("tile position"))?;
                    let format = RowFormat {
                        bits: layout.bits,
                        endian: tiff.endian,
                        fill_order: layout.fill_order,
                    };
                    if let Some(plane) = plane {
                        fill_planar_row(row_data, copy_width, format, &mut planes[plane], offset)?;
                    } else {
                        fill_chunky_row(row_data, copy_width, spp, format, &mut planes, offset)?;
                    }
                }
            }
        }
    }

    combine(layout, &planes, pixels)
}

fn combine(layout: &Layout, planes: &[Vec<u16>], pixels: usize) -> Result<Image, Error> {
    let output_max = max_value(layout.output_bits);
    let input_max = max_value(layout.bits);
    let mut out = vec![0u16; pixels.checked_mul(4).ok_or(Error::Limits)?];
    for pixel in 0..pixels {
        let alpha_plane = if layout.has_alpha {
            Some(planes[layout.colour_channels][pixel])
        } else {
            None
        };
        let (red, green, blue, alpha) = match layout.photometric {
            Photometric::WhiteIsZero => {
                let value = input_max.saturating_sub(planes[0][pixel]);
                let alpha = alpha_plane
                    .map(|value| scale(value, input_max, output_max))
                    .unwrap_or(output_max);
                (value, value, value, alpha)
            }
            Photometric::BlackIsZero | Photometric::TransparencyMask => {
                let value = planes[0][pixel];
                let alpha = alpha_plane
                    .map(|value| scale(value, input_max, output_max))
                    .unwrap_or(output_max);
                (value, value, value, alpha)
            }
            Photometric::Rgb => {
                let alpha = alpha_plane
                    .map(|value| scale(value, input_max, output_max))
                    .unwrap_or(output_max);
                (planes[0][pixel], planes[1][pixel], planes[2][pixel], alpha)
            }
            Photometric::Palette => {
                let index = usize::from(planes[0][pixel]);
                let entries = 1usize << layout.bits;
                if index >= entries {
                    return Err(Error::Corrupt("palette index"));
                }
                let map = layout
                    .color_map
                    .as_ref()
                    .ok_or(Error::InvalidTag("ColorMap"))?;
                let red = map[index] >> 8;
                let green = map[entries + index] >> 8;
                let blue = map[2 * entries + index] >> 8;
                let alpha = alpha_plane
                    .map(|value| scale(value, input_max, output_max))
                    .unwrap_or(output_max);
                (red, green, blue, alpha)
            }
            Photometric::Cmyk => {
                let max = u32::from(input_max);
                let cyan = u32::from(planes[0][pixel]);
                let magenta = u32::from(planes[1][pixel]);
                let yellow = u32::from(planes[2][pixel]);
                let black = u32::from(planes[3][pixel]);
                let convert =
                    |ink: u32| -> u16 { (((max - ink) * (max - black) + max / 2) / max) as u16 };
                (convert(cyan), convert(magenta), convert(yellow), output_max)
            }
            Photometric::YCbCr => {
                let y = f32::from(planes[0][pixel]);
                let cb = f32::from(planes[1][pixel]) - 128.0;
                let cr = f32::from(planes[2][pixel]) - 128.0;
                let red = (y + 1.402 * cr).clamp(0.0, 255.0).round() as u16;
                let green = (y - 0.344_136 * cb - 0.714_136 * cr)
                    .clamp(0.0, 255.0)
                    .round() as u16;
                let blue = (y + 1.772 * cb).clamp(0.0, 255.0).round() as u16;
                (red, green, blue, output_max)
            }
            Photometric::Other(value) => return Err(Error::UnsupportedPhotometric(value)),
        };
        let offset = pixel.checked_mul(4).ok_or(Error::Limits)?;
        out[offset] = red;
        out[offset + 1] = green;
        out[offset + 2] = blue;
        out[offset + 3] = alpha;
    }
    Ok(Image::new(
        layout.width,
        layout.height,
        layout.output_bits,
        layout.has_alpha,
        out,
    ))
}

fn scale(value: u16, from_max: u16, to_max: u16) -> u16 {
    if from_max == to_max || from_max == 0 {
        value.min(to_max)
    } else {
        let scaled =
            (u32::from(value) * u32::from(to_max) + u32::from(from_max) / 2) / u32::from(from_max);
        scaled.min(u32::from(to_max)) as u16
    }
}

fn strip_data(
    tiff: &Tiff<'_>,
    offsets: &[u64],
    byte_counts: &[u64],
    index: usize,
    expected: usize,
    compression: Compression,
) -> Result<Vec<u8>, Error> {
    let offset = *offsets.get(index).ok_or(Error::Corrupt("missing strip"))?;
    let count = *byte_counts
        .get(index)
        .ok_or(Error::Corrupt("missing strip"))?;
    let start = usize::try_from(offset).map_err(|_| Error::Corrupt("strip offset"))?;
    let count = usize::try_from(count).map_err(|_| Error::Corrupt("strip size"))?;
    let end = start
        .checked_add(count)
        .ok_or(Error::Corrupt("strip outside file"))?;
    let input = tiff
        .data
        .get(start..end)
        .ok_or(Error::Corrupt("strip outside file"))?;
    decompress(compression, input, expected)
}

#[derive(Clone, Copy)]
struct RowFormat {
    bits: u8,
    endian: Endian,
    fill_order: u16,
}

fn fill_chunky_row(
    row: &[u8],
    width: usize,
    spp: usize,
    format: RowFormat,
    planes: &mut [Vec<u16>],
    offset: usize,
) -> Result<(), Error> {
    for x in 0..width {
        for channel in 0..spp {
            let index = x
                .checked_mul(spp)
                .and_then(|value| value.checked_add(channel))
                .ok_or(Error::Decompression)?;
            let value = read_sample(row, index, format)?;
            let destination = offset.checked_add(x).ok_or(Error::Decompression)?;
            let plane = planes.get_mut(channel).ok_or(Error::Corrupt("plane"))?;
            let sample = plane.get_mut(destination).ok_or(Error::Corrupt("pixel"))?;
            *sample = value;
        }
    }
    Ok(())
}

fn fill_planar_row(
    row: &[u8],
    width: usize,
    format: RowFormat,
    plane: &mut [u16],
    offset: usize,
) -> Result<(), Error> {
    for x in 0..width {
        let value = read_sample(row, x, format)?;
        let destination = offset.checked_add(x).ok_or(Error::Decompression)?;
        let sample = plane.get_mut(destination).ok_or(Error::Corrupt("pixel"))?;
        *sample = value;
    }
    Ok(())
}

fn read_sample(row: &[u8], index: usize, format: RowFormat) -> Result<u16, Error> {
    let RowFormat {
        bits,
        endian,
        fill_order,
    } = format;
    match bits {
        8 => {
            let mut byte = *row.get(index).ok_or(Error::Decompression)?;
            if fill_order == 2 {
                byte = byte.reverse_bits();
            }
            Ok(u16::from(byte))
        }
        16 => {
            let offset = index.checked_mul(2).ok_or(Error::Decompression)?;
            let end = offset.checked_add(2).ok_or(Error::Decompression)?;
            let bytes = row.get(offset..end).ok_or(Error::Decompression)?;
            let mut first = bytes[0];
            let mut second = bytes[1];
            if fill_order == 2 {
                first = first.reverse_bits();
                second = second.reverse_bits();
            }
            Ok(endian.u16([first, second]))
        }
        1 | 2 | 4 => {
            let bit = index
                .checked_mul(usize::from(bits))
                .ok_or(Error::Decompression)?;
            let mut byte = *row.get(bit / 8).ok_or(Error::Decompression)?;
            if fill_order == 2 {
                byte = byte.reverse_bits();
            }
            let shift = 8 - usize::from(bits) - (bit % 8);
            let mask = (1u16 << bits) - 1;
            Ok((u16::from(byte) >> shift) & mask)
        }
        _ => Err(Error::UnsupportedBitsPerSample(u16::from(bits))),
    }
}

fn undo_predictor(
    data: &mut [u8],
    row_bytes: usize,
    rows: usize,
    stride: usize,
    bits: u8,
    endian: Endian,
) -> Result<(), Error> {
    if bits == 8 {
        for row in 0..rows {
            let start = row.checked_mul(row_bytes).ok_or(Error::Decompression)?;
            let end = start.checked_add(row_bytes).ok_or(Error::Decompression)?;
            let row_data = data.get_mut(start..end).ok_or(Error::Decompression)?;
            for index in stride..row_data.len() {
                row_data[index] = row_data[index].wrapping_add(row_data[index - stride]);
            }
        }
    } else if bits == 16 {
        let samples = row_bytes / 2;
        for row in 0..rows {
            let start = row.checked_mul(row_bytes).ok_or(Error::Decompression)?;
            let end = start.checked_add(row_bytes).ok_or(Error::Decompression)?;
            let row_data = data.get_mut(start..end).ok_or(Error::Decompression)?;
            for index in stride..samples {
                let previous_offset = (index - stride)
                    .checked_mul(2)
                    .ok_or(Error::Decompression)?;
                let current_offset = index.checked_mul(2).ok_or(Error::Decompression)?;
                let previous = read_u16(row_data, previous_offset, endian)
                    .map_err(|_| Error::Decompression)?;
                let current =
                    read_u16(row_data, current_offset, endian).map_err(|_| Error::Decompression)?;
                write_u16(
                    row_data,
                    current_offset,
                    current.wrapping_add(previous),
                    endian,
                )
                .map_err(|_| Error::Decompression)?;
            }
        }
    } else {
        return Err(Error::UnsupportedPredictor(2));
    }
    Ok(())
}

fn row_bytes(width: u32, samples: usize, bits: u8) -> Result<usize, Error> {
    let bits_total = u64::from(width)
        .checked_mul(samples as u64)
        .and_then(|value| value.checked_mul(u64::from(bits)))
        .ok_or(Error::Limits)?;
    let bytes = bits_total.checked_add(7).ok_or(Error::Limits)? / 8;
    usize::try_from(bytes).map_err(|_| Error::Limits)
}

fn max_value(bits: u8) -> u16 {
    if bits >= 16 {
        u16::MAX
    } else {
        ((1u32 << bits) - 1) as u16
    }
}

fn div_ceil(value: u32, divisor: u32) -> u32 {
    value / divisor + u32::from(value % divisor != 0)
}

fn validate_offsets(
    data: &[u8],
    offsets: &[u64],
    byte_counts: &[u64],
    expected: usize,
) -> Result<(), Error> {
    if offsets.len() < expected || byte_counts.len() < expected {
        return Err(Error::InvalidTag("StripOffsets/StripByteCounts"));
    }
    for index in 0..expected {
        let offset = usize::try_from(offsets[index])
            .map_err(|_| Error::Corrupt("strip offset outside file"))?;
        let count = usize::try_from(byte_counts[index])
            .map_err(|_| Error::Corrupt("strip size outside file"))?;
        let end = offset
            .checked_add(count)
            .ok_or(Error::Corrupt("strip outside file"))?;
        if end > data.len() {
            return Err(Error::Corrupt("strip outside file"));
        }
    }
    Ok(())
}

fn required_u16(
    ifd: &Ifd,
    data: &[u8],
    endian: Endian,
    tag: u16,
    name: &'static str,
) -> Result<u16, Error> {
    ifd.entry(tag)
        .ok_or(Error::MissingTag(name))?
        .scalar_u16(data, endian, name)
}

fn required_u32(
    ifd: &Ifd,
    data: &[u8],
    endian: Endian,
    tag: u16,
    name: &'static str,
) -> Result<u32, Error> {
    ifd.entry(tag)
        .ok_or(Error::MissingTag(name))?
        .scalar_u32(data, endian, name)
}

fn optional_u16(
    ifd: &Ifd,
    data: &[u8],
    endian: Endian,
    tag: u16,
    name: &'static str,
) -> Result<Option<u16>, Error> {
    match ifd.entry(tag) {
        Some(entry) => entry.scalar_u16(data, endian, name).map(Some),
        None => Ok(None),
    }
}

fn optional_u32(
    ifd: &Ifd,
    data: &[u8],
    endian: Endian,
    tag: u16,
    name: &'static str,
) -> Result<Option<u32>, Error> {
    match ifd.entry(tag) {
        Some(entry) => entry.scalar_u32(data, endian, name).map(Some),
        None => Ok(None),
    }
}

fn exact_u64_values(
    ifd: &Ifd,
    data: &[u8],
    endian: Endian,
    tag: u16,
    name: &'static str,
    expected: u64,
) -> Result<Vec<u64>, Error> {
    let entry: &IfdEntry = ifd.entry(tag).ok_or(Error::MissingTag(name))?;
    if entry.count != expected {
        return Err(Error::InvalidTag(name));
    }
    entry.u64_values(data, endian, name)
}
