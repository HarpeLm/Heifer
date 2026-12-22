//! Integration tests for the TIFF decoder and encoder.

use heifer_tiff::{
    ByteOrder, Compression, EncodeOptions, Error, Image, Options, Orientation, Photometric, decode,
    decode_all, decode_page, decode_rgba8, encode, encode_pages, orient, page_count, read_info,
};
use heifer_tiff::{
    SampleData, Samples, decode_samples, decode_samples_with_options, encode_samples,
};
use heifer_tiff::{
    decode_all_with_options, decode_page_with_options, decode_rgba8_with_options,
    decode_with_options, read_info_with_options,
};

fn gradient(width: u32, height: u32, alpha: bool) -> Image<u8> {
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            data.push((x * 7 + y * 3) as u8);
            data.push(((x * 5) ^ y.wrapping_mul(11)) as u8);
            data.push((x + y * 13) as u8);
            data.push(if alpha { (x * 17 + y * 29) as u8 } else { 255 });
        }
    }
    Image::new(width, height, 8, alpha, data)
}

fn as16(image: &Image<u8>) -> Image {
    Image::new(
        image.width,
        image.height,
        image.bit_depth,
        image.has_alpha,
        image.data.iter().map(|&value| u16::from(value)).collect(),
    )
}

fn gradient16(width: u32, height: u32, alpha: bool) -> Image<u16> {
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            data.push((x * 4111 + y * 997) as u16);
            data.push(((x * 2731) ^ y.wrapping_mul(3571)) as u16);
            data.push((x * 1237 + y * 7919) as u16);
            data.push(if alpha {
                (x * 65521 + y * 3001) as u16
            } else {
                65535
            });
        }
    }
    Image::new(width, height, 16, alpha, data)
}

#[test]
fn round_trip_all_compressions_orders_depths_and_strips() {
    for compression in [
        Compression::None,
        Compression::PackBits,
        Compression::Lzw,
        Compression::Deflate,
    ] {
        for byte_order in [ByteOrder::Little, ByteOrder::Big] {
            for predictor in [false, true] {
                for rows_per_strip in [1, 3, 0] {
                    let mut options = EncodeOptions::default();
                    options.compression = compression;
                    options.byte_order = byte_order;
                    options.predictor = predictor;
                    options.rows_per_strip = rows_per_strip;

                    // 8-bit RGB and RGBA, odd dimensions.
                    for alpha in [false, true] {
                        let image = gradient(7, 5, alpha);
                        let encoded = encode(&image, &options).unwrap();
                        let info = read_info(&encoded).unwrap();
                        assert_eq!((info.width, info.height), (7, 5));
                        assert_eq!(info.bit_depth, 8);
                        assert_eq!(info.samples_per_pixel, if alpha { 4 } else { 3 });
                        assert_eq!(info.has_alpha, alpha);
                        assert_eq!(info.photometric, Photometric::Rgb);
                        assert_eq!(info.compression, compression);
                        assert_eq!(info.orientation, Orientation::TopLeft);
                        assert_eq!(info.page_count, 1);
                        let decoded = decode(&encoded).unwrap();
                        assert_eq!(decoded, as16(&image));
                        assert_eq!(decoded.to_rgba8(), image.data);
                        let rgba = decode_rgba8(&encoded).unwrap();
                        assert_eq!(rgba.data, image.data);
                        assert_eq!(rgba.has_alpha, alpha);
                        assert_eq!(rgba.bit_depth, 8);
                    }

                    // 16-bit RGB and RGBA.
                    for alpha in [false, true] {
                        let image = gradient16(5, 4, alpha);
                        let encoded = encode(&image, &options).unwrap();
                        let info = read_info(&encoded).unwrap();
                        assert_eq!(info.bit_depth, 16);
                        assert_eq!(info.samples_per_pixel, if alpha { 4 } else { 3 });
                        let decoded = decode(&encoded).unwrap();
                        assert_eq!(decoded, image);
                        let rgba =
                            decode_rgba8_with_options(&encoded, &Options::default()).unwrap();
                        assert_eq!(rgba.data, image.to_rgba8());
                    }
                }
            }
        }
    }
}

#[test]
fn round_trip_single_pixel_and_large_strip() {
    for (width, height) in [(1, 1), (1, 23), (23, 1)] {
        let image = gradient(width, height, true);
        for compression in [Compression::None, Compression::PackBits, Compression::Lzw] {
            let mut options = EncodeOptions::default();
            options.compression = compression;
            options.rows_per_strip = 2;
            let encoded = encode(&image, &options).unwrap();
            assert_eq!(decode(&encoded).unwrap(), as16(&image));
        }
    }
}

#[test]
fn multi_page_round_trip() {
    let images = vec![
        gradient(3, 2, false),
        gradient(5, 4, true),
        gradient(1, 1, false),
    ];
    let mut options = EncodeOptions::default();
    options.compression = Compression::PackBits;
    options.byte_order = ByteOrder::Big;
    let encoded = encode_pages(&images, &options).unwrap();
    assert_eq!(page_count(&encoded).unwrap(), 3);
    let info = read_info(&encoded).unwrap();
    assert_eq!(info.page_count, 3);
    assert_eq!((info.width, info.height), (3, 2));
    assert!(!info.has_alpha);
    let expected: Vec<Image> = images.iter().map(as16).collect();
    let decoded = decode_all(&encoded).unwrap();
    assert_eq!(decoded, expected);
    for (index, image) in expected.iter().enumerate() {
        assert_eq!(&decode_page(&encoded, index).unwrap(), image);
    }
    assert!(decode_page(&encoded, 3).is_err());
    assert!(decode_page(&encoded, usize::MAX).is_err());
}

#[test]
fn encoder_rejects_invalid_images_and_options() {
    let image = gradient(2, 2, false);
    let mut options = EncodeOptions::default();
    for (compression, code) in [
        (Compression::Other(42), 42),
        (Compression::OldJpeg, 6),
        (Compression::Zstd, 50000),
    ] {
        options.compression = compression;
        assert_eq!(
            encode(&image, &options),
            Err(Error::UnsupportedCompression(code))
        );
    }
    // Only gray samples can be black and white ones.
    options.compression = Compression::Group4;
    assert!(matches!(
        encode(&image, &options),
        Err(Error::InvalidImage(_))
    ));
    assert!(matches!(
        encode_pages::<u8>(&[], &EncodeOptions::default()),
        Err(Error::InvalidImage(_))
    ));

    let bad = Image::new(2, 2, 8, false, vec![0u8; 15]);
    assert!(matches!(
        encode(&bad, &EncodeOptions::default()),
        Err(Error::InvalidImage(_))
    ));

    let wrong_depth = Image::new(1, 1, 10, false, vec![0u8; 4]);
    assert_eq!(
        encode(&wrong_depth, &EncodeOptions::default()),
        Err(Error::UnsupportedBitsPerSample(10))
    );
    let sixteen_in_u8 = Image::new(1, 1, 16, false, vec![0u8; 4]);
    assert_eq!(
        encode(&sixteen_in_u8, &EncodeOptions::default()),
        Err(Error::UnsupportedBitsPerSample(16))
    );
    let too_high = Image::new(1, 1, 8, false, vec![256u16, 0, 0, 0]);
    assert!(matches!(
        encode(&too_high, &EncodeOptions::default()),
        Err(Error::InvalidImage(_))
    ));
    let zero: Image<u8> = Image::new(0, 2, 8, false, vec![]);
    assert!(matches!(
        encode(&zero, &EncodeOptions::default()),
        Err(Error::InvalidImage(_))
    ));
}

// --- Hand-built TIFF fixtures -------------------------------------------------------------

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

struct Entry {
    tag: u16,
    field_type: u16,
    values: Vec<u64>,
}

impl Entry {
    fn short(tag: u16, values: &[u16]) -> Self {
        Self {
            tag,
            field_type: 3,
            values: values.iter().map(|&value| u64::from(value)).collect(),
        }
    }

    fn long(tag: u16, values: &[u32]) -> Self {
        Self {
            tag,
            field_type: 4,
            values: values.iter().map(|&value| u64::from(value)).collect(),
        }
    }
}

fn push16(out: &mut Vec<u8>, value: u16, endian: Endian) {
    match endian {
        Endian::Little => out.extend_from_slice(&value.to_le_bytes()),
        Endian::Big => out.extend_from_slice(&value.to_be_bytes()),
    }
}

fn push32(out: &mut Vec<u8>, value: u32, endian: Endian) {
    match endian {
        Endian::Little => out.extend_from_slice(&value.to_le_bytes()),
        Endian::Big => out.extend_from_slice(&value.to_be_bytes()),
    }
}

fn push64(out: &mut Vec<u8>, value: u64, endian: Endian) {
    match endian {
        Endian::Little => out.extend_from_slice(&value.to_le_bytes()),
        Endian::Big => out.extend_from_slice(&value.to_be_bytes()),
    }
}

fn patch32(out: &mut [u8], offset: usize, value: u32, endian: Endian) {
    let bytes = match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    };
    out[offset..offset + 4].copy_from_slice(&bytes);
}

fn patch64(out: &mut [u8], offset: usize, value: u64, endian: Endian) {
    let bytes = match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    };
    out[offset..offset + 8].copy_from_slice(&bytes);
}

/// Builds a single-page TIFF with one IFD. `blocks` are the strip or tile payloads; when
/// `offset_tags` is set, the offsets and counts of the blocks are added as entries of the
/// right integer type (LONG in classic TIFF, LONG8 in BigTIFF).
fn build_tiff(
    endian: Endian,
    bigtiff: bool,
    blocks: &[Vec<u8>],
    mut entries: Vec<Entry>,
    offset_tags: Option<(u16, u16)>,
) -> Vec<u8> {
    let mut out = Vec::new();
    match endian {
        Endian::Little => out.extend_from_slice(b"II"),
        Endian::Big => out.extend_from_slice(b"MM"),
    }
    if bigtiff {
        push16(&mut out, 43, endian);
        push16(&mut out, 8, endian);
        push16(&mut out, 0, endian);
        push64(&mut out, 0, endian);
    } else {
        push16(&mut out, 42, endian);
        push32(&mut out, 0, endian);
    }
    let mut offsets = Vec::new();
    let mut counts = Vec::new();
    for block in blocks {
        if out.len() % 2 != 0 {
            out.push(0);
        }
        offsets.push(out.len() as u64);
        counts.push(block.len() as u64);
        out.extend_from_slice(block);
    }
    if let Some((offset_tag, count_tag)) = offset_tags {
        let field_type = if bigtiff { 16 } else { 4 };
        entries.push(Entry {
            tag: offset_tag,
            field_type,
            values: offsets,
        });
        entries.push(Entry {
            tag: count_tag,
            field_type,
            values: counts,
        });
    }
    entries.sort_by_key(|entry| entry.tag);
    if out.len() % 2 != 0 {
        out.push(0);
    }
    let ifd_offset = out.len() as u64;
    if bigtiff {
        patch64(&mut out, 8, ifd_offset, endian);
        push64(&mut out, entries.len() as u64, endian);
    } else {
        patch32(&mut out, 4, ifd_offset as u32, endian);
        push16(&mut out, entries.len() as u16, endian);
    }
    let mut external: Vec<(usize, Vec<u8>)> = Vec::new();
    for entry in entries {
        let size = match entry.field_type {
            3 => 2,
            4 => 4,
            16 => 8,
            _ => unreachable!("test fixture field type"),
        };
        let mut bytes = Vec::new();
        for &value in &entry.values {
            match size {
                2 => push16(&mut bytes, value as u16, endian),
                4 => push32(&mut bytes, value as u32, endian),
                8 => push64(&mut bytes, value, endian),
                _ => unreachable!(),
            }
        }
        push16(&mut out, entry.tag, endian);
        push16(&mut out, entry.field_type, endian);
        if bigtiff {
            push64(&mut out, entry.values.len() as u64, endian);
        } else {
            push32(&mut out, entry.values.len() as u32, endian);
        }
        let inline_size = if bigtiff { 8 } else { 4 };
        if bytes.len() <= inline_size {
            out.extend_from_slice(&bytes);
            out.resize(out.len() + (inline_size - bytes.len()), 0);
        } else {
            let field = out.len();
            if bigtiff {
                push64(&mut out, 0, endian);
            } else {
                push32(&mut out, 0, endian);
            }
            external.push((field, bytes));
        }
    }
    if bigtiff {
        push64(&mut out, 0, endian);
    } else {
        push32(&mut out, 0, endian);
    }
    for (field, bytes) in external {
        if out.len() % 2 != 0 {
            out.push(0);
        }
        let offset = out.len() as u64;
        if bigtiff {
            patch64(&mut out, field, offset, endian);
        } else {
            patch32(&mut out, field, offset as u32, endian);
        }
        out.extend_from_slice(&bytes);
    }
    out
}

fn base_entries(
    width: u32,
    height: u32,
    bits: &[u16],
    photometric: u16,
    samples: u16,
) -> Vec<Entry> {
    vec![
        Entry::long(256, &[width]),
        Entry::long(257, &[height]),
        Entry::short(258, bits),
        Entry::short(262, &[photometric]),
        Entry::short(277, &[samples]),
    ]
}

#[test]
fn fixture_packed_grayscale_low_bits_and_white_is_zero() {
    let entries = {
        let mut entries = base_entries(5, 3, &[1], 0, 1);
        entries.push(Entry::long(278, &[2]));
        entries
    };
    // Rows: 10110, 01001, 10000 (MSB first) packed into one byte each.
    let blocks = vec![vec![0b1011_0000, 0b0100_1000], vec![0b1000_0000]];
    let tiff = build_tiff(Endian::Little, false, &blocks, entries, Some((273, 279)));
    let info = read_info(&tiff).unwrap();
    assert_eq!(info.bit_depth, 1);
    assert_eq!(info.photometric, Photometric::WhiteIsZero);
    let image = decode(&tiff).unwrap();
    assert_eq!((image.width, image.height, image.bit_depth), (5, 3, 1));
    assert!(!image.has_alpha);
    let rows: Vec<Vec<u8>> = image
        .to_rgba8()
        .chunks(5 * 4)
        .map(|row| row.chunks(4).map(|pixel| pixel[0]).collect())
        .collect();
    // WhiteIsZero inverts: 1 is black, 0 is white.
    assert_eq!(rows[0], vec![0, 255, 0, 0, 255]);
    assert_eq!(rows[1], vec![255, 0, 255, 255, 0]);
    assert_eq!(rows[2], vec![0, 255, 255, 255, 255]);

    // Two-bit BlackIsZero packed four samples per byte.
    let entries = base_entries(4, 1, &[2], 1, 1);
    let block = vec![0b00_01_10_11];
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    assert_eq!(image.bit_depth, 2);
    let values: Vec<u16> = image.data.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(values, vec![0, 1, 2, 3]);
}

#[test]
fn fixture_fill_order_two_and_sixteen_bit_big_endian() {
    // 4-bit BlackIsZero, fill order 2: each byte of the packed row has its bits reversed.
    let mut entries = base_entries(3, 1, &[4], 1, 1);
    entries.push(Entry::short(266, &[2]));
    let block = vec![0x07u8.reverse_bits(), 0xF0u8.reverse_bits()];
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    let values: Vec<u16> = image.data.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(values, vec![0, 7, 15]);

    // 16-bit big-endian grayscale samples.
    let entries = base_entries(2, 1, &[16], 1, 1);
    let mut block = Vec::new();
    push16(&mut block, 0x1234, Endian::Big);
    push16(&mut block, 0xABCD, Endian::Big);
    let tiff = build_tiff(Endian::Big, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    assert_eq!(image.bit_depth, 16);
    let values: Vec<u16> = image.data.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(values, vec![0x1234, 0xABCD]);
}

#[test]
fn fixture_palette_and_alpha() {
    let mut entries = base_entries(3, 1, &[4], 3, 1);
    let mut map = Vec::with_capacity(3 * 16);
    for index in 0..16u16 {
        map.push(index * 0x1111);
    }
    for index in 0..16u16 {
        map.push((15 - index) * 0x1111);
    }
    for index in 0..16u16 {
        map.push(if index % 2 == 0 { 0xFFFF } else { 0x0000 });
    }
    entries.push(Entry {
        tag: 320,
        field_type: 3,
        values: map.iter().map(|&value| u64::from(value)).collect(),
    });
    // Three 4-bit indices: 1, 15, 8 -> bytes 0x1F, 0x80.
    let tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0x1F, 0x80]],
        entries,
        Some((273, 279)),
    );
    let image = decode(&tiff).unwrap();
    assert_eq!(image.bit_depth, 8);
    assert!(!image.has_alpha);
    let pixels: Vec<[u16; 4]> = image
        .data
        .chunks(4)
        .map(|pixel| [pixel[0], pixel[1], pixel[2], pixel[3]])
        .collect();
    assert_eq!(pixels[0], [0x11, 0xEE, 0, 255]);
    assert_eq!(pixels[1], [0xFF, 0x00, 0, 255]);
    assert_eq!(pixels[2], [0x88, 0x77, 255, 255]);
    let info = read_info(&tiff).unwrap();
    assert_eq!(info.photometric, Photometric::Palette);
}

#[test]
fn fixture_planar_rgb_and_tiles() {
    // Planar configuration 2: three strips, one per channel.
    let mut entries = base_entries(2, 2, &[8, 8, 8], 2, 3);
    entries.push(Entry::short(284, &[2]));
    let blocks = vec![
        vec![10, 20, 30, 40],
        vec![50, 60, 70, 80],
        vec![90, 100, 110, 120],
    ];
    let tiff = build_tiff(Endian::Little, false, &blocks, entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    assert_eq!(
        image.data,
        vec![
            10, 50, 90, 255, 20, 60, 100, 255, 30, 70, 110, 255, 40, 80, 120, 255
        ]
    );

    // Tiled RGB 5x4 with 4x4 tiles: the second tile only contributes one column.
    let mut entries = base_entries(5, 4, &[8, 8, 8], 2, 3);
    entries.push(Entry::short(259, &[1]));
    entries.push(Entry::long(322, &[4]));
    entries.push(Entry::long(323, &[4]));
    let mut tile0 = vec![0u8; 4 * 4 * 3];
    let mut tile1 = vec![0u8; 4 * 4 * 3];
    for y in 0..4 {
        for x in 0..4 {
            let pixel = (y * 4 + x) * 3;
            tile0[pixel] = (x * 10) as u8;
            tile0[pixel + 1] = (y * 10) as u8;
            tile0[pixel + 2] = 7;
        }
        let pixel = y * 12;
        tile1[pixel] = 200;
        tile1[pixel + 1] = y as u8;
        tile1[pixel + 2] = 99;
    }
    let tiff = build_tiff(
        Endian::Big,
        false,
        &[tile0, tile1],
        entries,
        Some((324, 325)),
    );
    let image = decode(&tiff).unwrap();
    assert_eq!((image.width, image.height), (5, 4));
    for y in 0..4usize {
        for x in 0..5usize {
            let pixel = (y * 5 + x) * 4;
            if x < 4 {
                assert_eq!(image.data[pixel], (x * 10) as u16);
                assert_eq!(image.data[pixel + 1], (y * 10) as u16);
                assert_eq!(image.data[pixel + 2], 7);
            } else {
                assert_eq!(image.data[pixel], 200);
                assert_eq!(image.data[pixel + 1], y as u16);
                assert_eq!(image.data[pixel + 2], 99);
            }
        }
    }
}

#[test]
fn fixture_bigtiff_little_and_big_endian() {
    for endian in [Endian::Little, Endian::Big] {
        let mut entries = base_entries(2, 1, &[8, 8, 8], 2, 3);
        entries.push(Entry::short(259, &[1]));
        let block = vec![1, 2, 3, 4, 5, 6];
        let tiff = build_tiff(endian, true, &[block], entries, Some((273, 279)));
        let image = decode(&tiff).unwrap();
        assert_eq!(image.data, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        assert_eq!(page_count(&tiff).unwrap(), 1);
    }
}

#[test]
fn fixture_cmyk_ycbcr_and_grayscale_alpha() {
    // CMYK: white, cyan, black.
    let mut entries = base_entries(3, 1, &[8, 8, 8, 8], 5, 4);
    entries.push(Entry::short(259, &[1]));
    let block = vec![0, 0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255];
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    assert_eq!(&image.data[0..4], &[255, 255, 255, 255]);
    assert_eq!(&image.data[4..8], &[0, 255, 255, 255]);
    assert_eq!(&image.data[8..12], &[0, 0, 0, 255]);
    assert!(!image.has_alpha);

    // YCbCr 4:4:4: neutral gray and red.
    let mut entries = base_entries(2, 1, &[8, 8, 8], 6, 3);
    entries.push(Entry::short(259, &[1]));
    entries.push(Entry::short(530, &[1, 1]));
    let block = vec![128, 128, 128, 76, 85, 255];
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    assert_eq!(&image.data[0..3], &[128, 128, 128]);
    assert!((i32::from(image.data[4]) - 255).abs() <= 2);
    assert!(image.data[5] <= 2);
    assert!(image.data[6] <= 2);
    assert_eq!(image.bit_depth, 8);

    // Without a tag, YCbCr has one chroma sample for 2x2 pixels: four Y, one Cb and one Cr.
    let mut entries = base_entries(3, 2, &[8, 8, 8], 6, 3);
    entries.push(Entry::short(259, &[1]));
    let block = vec![10, 20, 30, 40, 128, 128, 50, 0, 60, 0, 128, 128];
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    let values: Vec<u16> = image.data.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(values, vec![10, 20, 50, 30, 40, 60]);

    let mut entries = base_entries(3, 1, &[8, 8, 8], 6, 3);
    entries.push(Entry::short(530, &[3, 1]));
    let tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0; 9]],
        entries,
        Some((273, 279)),
    );
    assert_eq!(
        decode(&tiff).err(),
        Some(Error::UnsupportedSubSampling(3, 1))
    );

    // BlackIsZero with an unassociated alpha sample.
    let mut entries = base_entries(2, 1, &[8, 8], 1, 2);
    entries.push(Entry::short(259, &[1]));
    entries.push(Entry::short(338, &[2]));
    let tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![10, 20, 30, 40]],
        entries,
        Some((273, 279)),
    );
    let image = decode(&tiff).unwrap();
    assert!(image.has_alpha);
    assert_eq!(image.data, vec![10, 10, 10, 20, 30, 30, 30, 40]);
}

#[test]
fn fixture_transparency_mask() {
    let mut entries = base_entries(4, 1, &[1], 4, 1);
    entries.push(Entry::short(259, &[1]));
    let block = vec![0b1010_0000];
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let image = decode(&tiff).unwrap();
    assert_eq!(image.bit_depth, 1);
    assert!(!image.has_alpha);
    let values: Vec<u16> = image.data.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(values, vec![1, 0, 1, 0]);
}

#[test]
fn orientation_maps_every_orientation() {
    let mut data = Vec::new();
    for value in 1..=6u8 {
        data.extend_from_slice(&[value, 0, 0, 255]);
    }
    let image = Image::new(2, 3, 8, false, data);
    let reds = |img: &Image<u8>| -> Vec<u8> { img.data.chunks(4).map(|pixel| pixel[0]).collect() };
    assert_eq!(
        reds(&orient(&image, Orientation::TopLeft)),
        vec![1, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        reds(&orient(&image, Orientation::TopRight)),
        vec![2, 1, 4, 3, 6, 5]
    );
    assert_eq!(
        reds(&orient(&image, Orientation::BottomRight)),
        vec![6, 5, 4, 3, 2, 1]
    );
    assert_eq!(
        reds(&orient(&image, Orientation::BottomLeft)),
        vec![5, 6, 3, 4, 1, 2]
    );
    let transpose = orient(&image, Orientation::LeftTop);
    assert_eq!((transpose.width, transpose.height), (3, 2));
    assert_eq!(reds(&transpose), vec![1, 3, 5, 2, 4, 6]);
    let cw = orient(&image, Orientation::RightTop);
    assert_eq!((cw.width, cw.height), (3, 2));
    assert_eq!(reds(&cw), vec![5, 3, 1, 6, 4, 2]);
    let transverse = orient(&image, Orientation::RightBottom);
    assert_eq!((transverse.width, transverse.height), (3, 2));
    assert_eq!(reds(&transverse), vec![6, 4, 2, 5, 3, 1]);
    let ccw = orient(&image, Orientation::LeftBottom);
    assert_eq!((ccw.width, ccw.height), (3, 2));
    assert_eq!(reds(&ccw), vec![2, 4, 6, 1, 3, 5]);
    assert_eq!(orient(&image, Orientation::Other(99)), image);
    // Invalid data length is returned unchanged instead of panicking.
    let broken = Image::new(2, 2, 8, false, vec![0u8; 3]);
    assert_eq!(orient(&broken, Orientation::TopRight), broken);
}

#[test]
fn orientation_tag_is_reported_not_applied() {
    let image = gradient(3, 2, false);
    let encoded = encode(&image, &EncodeOptions::default()).unwrap();
    let mut tagged = encoded.clone();
    // Rebuild the same page with Orientation = 6 in place of the existing Orientation = 1
    // entry (both SHORT count 1, so the value field is inline).
    let first_ifd = u32::from_le_bytes(tagged[4..8].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(tagged[first_ifd..first_ifd + 2].try_into().unwrap()) as usize;
    let mut found = false;
    for index in 0..count {
        let entry = first_ifd + 2 + index * 12;
        let tag = u16::from_le_bytes(tagged[entry..entry + 2].try_into().unwrap());
        if tag == 274 {
            tagged[entry + 8..entry + 10].copy_from_slice(&6u16.to_le_bytes());
            found = true;
        }
    }
    assert!(found);
    let info = read_info(&tagged).unwrap();
    assert_eq!(info.orientation, Orientation::RightTop);
    let decoded = decode(&tagged).unwrap();
    assert_eq!(decoded, as16(&image));
    assert_eq!(
        orient(&decoded, info.orientation),
        as16(&image.rotate_ccw(3))
    );
}

// --- Robustness ---------------------------------------------------------------------------

#[test]
fn malformed_headers_and_ifds_are_errors() {
    assert_eq!(decode(&[]), Err(Error::UnexpectedEof));
    assert_eq!(decode(b"II*\0"), Err(Error::UnexpectedEof));
    assert_eq!(decode(b"XX*\0\x08\0\0\0"), Err(Error::InvalidHeader));
    assert_eq!(decode(b"II+\0\x08\0\0\0"), Err(Error::UnexpectedEof));
    assert_eq!(
        decode(b"II+\0\x09\0\0\0\x0c\0\0\0\0\0\0\0"),
        Err(Error::UnsupportedBigTiff)
    );
    assert_eq!(
        decode(b"II\x01\0\x08\0\0\0\0\0\0\0"),
        Err(Error::InvalidHeader)
    );
    assert_eq!(decode(b"II*\0\x04\0\0\0"), Err(Error::InvalidHeader));
    assert_eq!(decode(b"II*\0\xff\0\0\0"), Err(Error::UnexpectedEof));
    assert_eq!(page_count(&[]), Err(Error::UnexpectedEof));
}

#[test]
fn unsupported_tags_and_limits() {
    // Unsupported compression (JBIG).
    let mut entries = base_entries(1, 1, &[8], 1, 1);
    entries.push(Entry::short(259, &[34661]));
    let tiff = build_tiff(Endian::Little, false, &[vec![0]], entries, Some((273, 279)));
    assert_eq!(
        decode(&tiff).err(),
        Some(Error::UnsupportedCompression(34661))
    );

    // Unsupported photometric interpretation, bit depth, sample format and planar config.
    let mut entries = base_entries(1, 1, &[8], 10, 1);
    entries.push(Entry::short(259, &[1]));
    let tiff = build_tiff(Endian::Little, false, &[vec![0]], entries, Some((273, 279)));
    assert_eq!(decode(&tiff).err(), Some(Error::UnsupportedPhotometric(10)));

    let mut entries = base_entries(1, 1, &[20], 1, 1);
    entries.push(Entry::short(259, &[1]));
    let tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0; 4]],
        entries,
        Some((273, 279)),
    );
    assert_eq!(
        decode(&tiff).err(),
        Some(Error::UnsupportedBitsPerSample(20))
    );

    let mut entries = base_entries(1, 1, &[8], 1, 1);
    entries.push(Entry::short(339, &[5]));
    let tiff = build_tiff(Endian::Little, false, &[vec![0]], entries, Some((273, 279)));
    assert_eq!(decode(&tiff).err(), Some(Error::UnsupportedSampleFormat(5)));

    let mut entries = base_entries(1, 1, &[8], 1, 1);
    entries.push(Entry::short(284, &[3]));
    let tiff = build_tiff(Endian::Little, false, &[vec![0]], entries, Some((273, 279)));
    assert_eq!(
        decode(&tiff).err(),
        Some(Error::UnsupportedPlanarConfiguration(3))
    );

    // Missing required tag.
    let entries = vec![Entry::short(262, &[1])];
    let tiff = build_tiff(Endian::Little, false, &[vec![0]], entries, Some((273, 279)));
    assert_eq!(decode(&tiff).err(), Some(Error::MissingTag("ImageWidth")));

    // Pixel and allocation limits.
    let image = gradient(4, 4, false);
    let encoded = encode(&image, &EncodeOptions::default()).unwrap();
    let options = Options {
        max_pixels: 15,
        ..Options::default()
    };
    assert_eq!(
        decode_with_options(&encoded, &options).err(),
        Some(Error::Limits)
    );
    assert_eq!(
        read_info_with_options(&encoded, &options).err(),
        Some(Error::Limits)
    );
    let options = Options {
        max_alloc: 100,
        ..Options::default()
    };
    assert_eq!(
        decode_with_options(&encoded, &options).err(),
        Some(Error::Limits)
    );
    assert_eq!(
        decode_all_with_options(&encoded, &options).err(),
        Some(Error::Limits)
    );
    assert_eq!(
        decode_rgba8_with_options(&encoded, &options).err(),
        Some(Error::Limits)
    );

    // A huge tile declaration is rejected before decoding or allocating it.
    let mut entries = base_entries(1, 1, &[8, 8, 8], 2, 3);
    entries.push(Entry::short(259, &[1]));
    entries.push(Entry::long(322, &[1_000_000]));
    entries.push(Entry::long(323, &[1_000_000]));
    let tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0, 0, 0]],
        entries,
        Some((324, 325)),
    );
    // max_pixels allows the 1x1 page; the tile itself exceeds max_alloc.
    let small = Options {
        max_pixels: 1,
        max_alloc: 1024,
        ..Options::default()
    };
    assert_eq!(
        decode_with_options(&tiff, &small).err(),
        Some(Error::Limits)
    );
}

#[test]
fn corrupt_offsets_compression_and_cycles() {
    // Strip outside the file.
    let mut entries = base_entries(2, 2, &[8], 1, 1);
    entries.push(Entry::short(259, &[1]));
    let mut tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0, 0, 0, 0]],
        entries,
        Some((273, 279)),
    );
    // Truncating the file makes the metadata unreadable.
    tiff.truncate(tiff.len() - 2);
    assert!(decode(&tiff).is_err());

    // A strip whose offset points outside the file is rejected before decompression.
    let mut entries = base_entries(2, 2, &[8], 1, 1);
    entries.push(Entry::short(259, &[1]));
    let mut tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0, 0, 0, 0]],
        entries,
        Some((273, 279)),
    );
    let first_ifd = u32::from_le_bytes(tiff[4..8].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(tiff[first_ifd..first_ifd + 2].try_into().unwrap()) as usize;
    for index in 0..count {
        let entry = first_ifd + 2 + index * 12;
        let tag = u16::from_le_bytes(tiff[entry..entry + 2].try_into().unwrap());
        if tag == 273 {
            tiff[entry + 8..entry + 12].copy_from_slice(&0xFFFF_0000u32.to_le_bytes());
        }
    }
    assert_eq!(
        decode(&tiff).err(),
        Some(Error::Corrupt("strip outside file"))
    );

    // Malformed LZW strip.
    let mut entries = base_entries(4, 4, &[8], 1, 1);
    entries.push(Entry::short(259, &[5]));
    let tiff = build_tiff(
        Endian::Little,
        false,
        &[vec![0xFF, 0xFF]],
        entries,
        Some((273, 279)),
    );
    assert_eq!(decode(&tiff).err(), Some(Error::Decompression));

    // A valid page whose next IFD pointer loops back to itself.
    let image = gradient(2, 2, false);
    let encoded = encode(&image, &EncodeOptions::default()).unwrap();
    let first_ifd = u32::from_le_bytes(encoded[4..8].try_into().unwrap()) as usize;
    let entries =
        u16::from_le_bytes(encoded[first_ifd..first_ifd + 2].try_into().unwrap()) as usize;
    let next = first_ifd + 2 + entries * 12;
    let mut cyclic = encoded.clone();
    cyclic[next..next + 4].copy_from_slice(&(first_ifd as u32).to_le_bytes());
    assert_eq!(page_count(&cyclic), Err(Error::Corrupt("IFD cycle")));
    assert_eq!(decode_all(&cyclic), Err(Error::Corrupt("IFD cycle")));
    assert!(decode(&cyclic).is_ok());
    assert_eq!(
        decode_page_with_options::<u16>(&cyclic, 1, &Options::default()),
        Err(Error::Corrupt("IFD cycle"))
    );
}

// --- Samples, metadata and the other codings ----------------------------------------------

fn samples(width: u32, height: u32, channels: u16, bits: u8) -> Samples {
    let count = width * height * u32::from(channels);
    let values = (0..count).map(|index| index.wrapping_mul(index).wrapping_mul(2654435) >> 9);
    let data = match bits {
        8 => SampleData::U8(values.map(|value| value as u8).collect()),
        16 => SampleData::U16(values.map(|value| value as u16).collect()),
        _ => SampleData::F32(values.map(|value| value as f32 / 1e6 - 1.5).collect()),
    };
    Samples::new(width, height, channels, data)
}

#[test]
fn samples_round_trip_whatever_the_number_of_threads() {
    // Wide and tall enough for several threads and strips.
    for (width, height) in [(1, 1), (2, 3), (9, 5), (301, 700)] {
        for channels in 1..=4 {
            for bits in [8, 16, 32] {
                let image = samples(width, height, channels, bits);
                for compression in [
                    Compression::None,
                    Compression::PackBits,
                    Compression::Lzw,
                    Compression::Deflate,
                ] {
                    for byte_order in [ByteOrder::Little, ByteOrder::Big] {
                        let mut options = EncodeOptions::default();
                        options.compression = compression;
                        options.byte_order = byte_order;
                        let encoded = encode_samples(&image, &options).unwrap();
                        assert_eq!(decode_samples(&encoded).unwrap(), image);
                        let info = read_info(&encoded).unwrap();
                        assert_eq!(info.samples_per_pixel, channels);
                        assert_eq!(info.has_alpha, channels % 2 == 0);
                        assert_eq!(info.is_float, bits == 32);

                        options.max_threads = 1;
                        assert_eq!(encode_samples(&image, &options).unwrap(), encoded);
                        let one = Options {
                            max_threads: 1,
                            ..Options::default()
                        };
                        assert_eq!(decode_samples_with_options(&encoded, &one).unwrap(), image);
                        assert_eq!(
                            decode_rgba8_with_options(&encoded, &one).unwrap(),
                            decode_rgba8(&encoded).unwrap()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn encode_samples_rejects_what_does_not_fit() {
    let options = EncodeOptions::default();
    let image = samples(2, 2, 3, 8);
    for (channels, colours, alpha) in [
        (4, 3, None),
        (0, 1, None),
        (3, 2, None),
        (2, 3, None),
        (3, 1, Some(0)),
        (3, 1, Some(3)),
    ] {
        let wrong = Samples {
            channels,
            colours,
            alpha,
            ..image.clone()
        };
        assert!(matches!(
            encode_samples(&wrong, &options),
            Err(Error::InvalidImage(_))
        ));
    }
}

#[test]
fn associated_alpha_is_divided_out() {
    let tiff = |kind| {
        let mut entries = base_entries(3, 1, &[8; 4], 2, 4);
        entries.push(Entry::short(338, &[kind]));
        // Half transparent, transparent, and brighter than its alpha allows.
        let block = vec![64, 32, 0, 128, 9, 9, 9, 0, 200, 100, 50, 100];
        build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)))
    };
    let straight = vec![128, 64, 0, 128, 0, 0, 0, 0, 255, 255, 128, 100];
    let associated = tiff(1);
    assert_eq!(decode_rgba8(&associated).unwrap().data, straight);
    assert_eq!(
        decode_samples(&associated).unwrap().data,
        SampleData::U8(straight.clone())
    );
    let wide: Vec<u16> = straight.iter().map(|&value| u16::from(value)).collect();
    assert_eq!(decode(&associated).unwrap().data, wide);
    assert_eq!(decode_rgba8(&tiff(2)).unwrap().data[..4], [64, 32, 0, 128]);
}

/// Turns the strips of a classic little-endian file into fill order 2.
fn reverse_fill_order(tiff: &mut [u8]) {
    let u32_at =
        |tiff: &[u8], at: usize| u32::from_le_bytes(tiff[at..at + 4].try_into().unwrap()) as usize;
    let ifd = u32_at(tiff, 4);
    let count = usize::from(u16::from_le_bytes([tiff[ifd], tiff[ifd + 1]]));
    let entry = |tiff: &[u8], tag: u16| {
        (0..count)
            .map(|index| ifd + 2 + 12 * index)
            .find(|&at| tiff[at..at + 2] == tag.to_le_bytes())
            .unwrap()
    };
    let values = |tiff: &[u8], tag| {
        let at = entry(tiff, tag);
        let count = u32_at(tiff, at + 4);
        let start = if count == 1 {
            at + 8
        } else {
            u32_at(tiff, at + 8)
        };
        (0..count)
            .map(|index| u32_at(tiff, start + 4 * index))
            .collect::<Vec<_>>()
    };
    let (offsets, counts) = (values(tiff, 273), values(tiff, 279));
    for (offset, count) in offsets.into_iter().zip(counts) {
        for byte in &mut tiff[offset..offset + count] {
            *byte = byte.reverse_bits();
        }
    }
    // The orientation tag, whose value 1 is the default, makes room for the fill order.
    let at = entry(tiff, 274);
    tiff[at..at + 2].copy_from_slice(&266u16.to_le_bytes());
    tiff[at + 8] = 2;
}

#[test]
fn fill_order_two_applies_to_compressed_data() {
    let image = samples(40, 30, 3, 8);
    for compression in [
        Compression::None,
        Compression::PackBits,
        Compression::Lzw,
        Compression::Deflate,
    ] {
        let mut options = EncodeOptions::default();
        options.compression = compression;
        options.rows_per_strip = 7;
        let mut encoded = encode_samples(&image, &options).unwrap();
        reverse_fill_order(&mut encoded);
        assert_eq!(decode_samples(&encoded).unwrap(), image, "{compression:?}");
    }
}

#[test]
fn samples_of_every_type_keep_their_values() {
    // Extreme values, whose predictor differences wrap around.
    macro_rules! check {
        ($($kind:ident $type:ty),+) => {
            $(
                let values = (0..7 * 5 * 6).map(|index| match index % 4 {
                    0 => <$type>::MIN,
                    1 => <$type>::MAX,
                    _ => (index * 37 % 127) as $type,
                });
                let mut image =
                    Samples::new(7, 5, 6, SampleData::$kind(values.collect()));
                for alpha in [None, Some(3)] {
                    image.alpha = alpha;
                    for byte_order in [ByteOrder::Little, ByteOrder::Big] {
                        for compression in [Compression::None, Compression::Deflate] {
                            let mut options = EncodeOptions::default();
                            options.byte_order = byte_order;
                            options.compression = compression;
                            let file = encode_samples(&image, &options).unwrap();
                            assert_eq!(decode_samples(&file).as_ref(), Ok(&image));
                            assert_eq!(decode(&file).unwrap().has_alpha, alpha.is_some());
                        }
                    }
                }
            )+
        };
    }
    check!(
        U8 u8, U16 u16, U32 u32, U64 u64, I8 i8, I16 i16, I32 i32, I64 i64, F32 f32, F64 f64
    );
}

#[test]
fn stored_samples_become_the_nearest_type() {
    let image = |bits, format, photometric, block: Vec<u8>, endian| {
        let mut entries = base_entries(2, 1, &[bits], photometric, 1);
        entries.push(Entry::short(339, &[format]));
        build_tiff(endian, false, &[block], entries, Some((273, 279)))
    };
    let data = |file: Vec<u8>| decode_samples(&file).unwrap().data;
    let gray = |file: Vec<u8>| {
        let pixels = decode(&file).unwrap().data;
        [pixels[0], pixels[4]]
    };
    // 24 bits span the range of 32.
    let block = vec![0x12, 0x34, 0x56, 0xFF, 0xFF, 0xFF];
    let file = image(24, 1, 1, block, Endian::Big);
    assert_eq!(gray(file.clone()), [0x1234, 0xFFFF]);
    assert_eq!(data(file), SampleData::U32(vec![0x1234_5612, u32::MAX]));

    // Black is the lowest signed value, or the highest one.
    let block = vec![0x00, 0x80, 0xFF, 0x7F];
    let file = image(16, 2, 1, block.clone(), Endian::Little);
    assert!(read_info(&file).unwrap().is_signed);
    assert_eq!(gray(file.clone()), [0, 65535]);
    assert_eq!(data(file), SampleData::I16(vec![i16::MIN, i16::MAX]));
    let file = image(16, 2, 0, block, Endian::Little);
    assert_eq!(gray(file.clone()), [65535, 0]);
    assert_eq!(data(file), SampleData::I16(vec![i16::MAX, i16::MIN]));

    let half = vec![0xB8, 0x00, 0x42, 0x00];
    assert_eq!(
        data(image(16, 3, 1, half, Endian::Big)),
        SampleData::F32(vec![-0.5, 3.0])
    );

    // Integer images have the usual range only.
    let mut entries = base_entries(3, 1, &[32], 1, 1);
    entries.push(Entry::short(339, &[3]));
    let block = [-0.5f32, 0.5, 3.0].map(f32::to_le_bytes).concat();
    let tiff = build_tiff(Endian::Little, false, &[block], entries, Some((273, 279)));
    let gray = |data: Vec<u16>| data.chunks(4).map(|pixel| pixel[0]).collect::<Vec<_>>();
    assert_eq!(gray(decode(&tiff).unwrap().data), [0, 32768, 65535]);
    let rgba = decode_rgba8(&tiff).unwrap().data;
    assert_eq!([rgba[0], rgba[4], rgba[8]], [0, 128, 255]);
}

/// The files in `tests/data` were written by libtiff 4.7.2 from synthetic images.
#[test]
fn fax_files_have_every_run_length() {
    // Each length twice, white then black, as long as they fit in a row.
    let width = 5300;
    let mut rows = vec![Vec::new()];
    for length in (0..64).chain((1..42).map(|index| 64 * index)) {
        if rows[rows.len() - 1].len() + 2 * length > width {
            rows.push(Vec::new());
        }
        let row = rows.last_mut().unwrap();
        row.extend(std::iter::repeat_n(255u8, length));
        row.extend(std::iter::repeat_n(0, length));
    }
    for row in &mut rows {
        row.resize(width, 255);
    }
    for (file, compression) in [
        (
            &include_bytes!("data/fax_rle.tif")[..],
            Compression::CcittRle,
        ),
        (include_bytes!("data/fax_g3_1d.tif"), Compression::Group3),
        (include_bytes!("data/fax_g3_2d.tif"), Compression::Group3),
        (include_bytes!("data/fax_g4.tif"), Compression::Group4),
    ] {
        assert_eq!(read_info(file).unwrap().compression, compression);
        let image = decode_samples(file).unwrap();
        assert_eq!((image.width, image.channels), (width as u32, 1));
        assert_eq!(image.data, SampleData::U8(rows.concat()), "{compression:?}");
        for length in 0..file.len() {
            let _ = decode_samples(&file[..length]);
        }
    }
}

/// JPEG has the same pixels as in libtiff 4.7.2 with libjpeg-turbo: these are the checksums of
/// what `TIFFReadRGBAImageOriented` gives.
#[test]
fn jpeg_files_have_the_pixels_of_libtiff() {
    for (file, checksum) in [
        (
            &include_bytes!("data/jpeg_420.tif")[..],
            0xdc56_e911_dc4d_d561,
        ),
        (
            include_bytes!("data/jpeg_422_restart.tif"),
            0x1608_dfb8_58c6_a842,
        ),
        (
            include_bytes!("data/jpeg_rgb_tiles.tif"),
            0xf5c6_2b42_587e_919b,
        ),
        (include_bytes!("data/jpeg_gray.tif"), 0xeb08_ec4c_90a7_5358),
    ] {
        assert_eq!(read_info(file).unwrap().compression, Compression::Jpeg);
        let image = decode_rgba8(file).unwrap();
        // FNV-1a.
        let sum = image
            .data
            .iter()
            .fold(0xcbf2_9ce4_8422_2325u64, |sum, &byte| {
                (sum ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            });
        assert_eq!(sum, checksum);
    }
}

/// L*a*b* to sRGB, with values from the ICC colour management of Pillow.
#[test]
fn lab_colours() {
    let rgb = |photometric, bits, block: Vec<u8>| {
        let entries = base_entries(4, 1, &[bits; 3], photometric, 3);
        let file = build_tiff(Endian::Big, false, &[block], entries, Some((273, 279)));
        decode_rgba8(&file).unwrap().data
    };
    // White, black, a red and a blue.
    let lab = [[255, 0, 0], [0, 0, 0], [138, 80, 67], [82, 68, -112i32]];
    let expected = [
        [254, 255, 254, 255],
        [1, 0, 1, 255],
        [251, 9, 11, 255],
        [32, 14, 255, 255],
    ];
    let near = |pixels: Vec<u8>| {
        for (pixel, expected) in pixels.chunks(4).zip(expected) {
            for (value, expected) in pixel.iter().zip(expected) {
                assert!(value.abs_diff(expected) <= 2, "{pixels:?}");
            }
        }
    };
    let eight = |offset: i32| {
        let bytes = lab.map(|[l, a, b]| [l as u8, (a + offset) as u8, (b + offset) as u8]);
        bytes.concat()
    };
    near(rgb(8, 8, eight(0)));
    near(rgb(9, 8, eight(128)));
    let sixteen = |white: i32, offset: i32| {
        let values = lab.map(|[l, a, b]| {
            [l * white / 255, (a + offset) * 256, (b + offset) * 256]
                .map(|value| (value as u16).to_be_bytes())
                .concat()
        });
        values.concat()
    };
    near(rgb(8, 16, sixteen(65535, 0)));
    near(rgb(9, 16, sixteen(65280, 128)));
}

/// Files written by libzstd, liblzma and libwebp from `gradient`.
#[test]
fn modern_compressions() {
    let expected = gradient(90, 70, false);
    for (file, compression) in [
        (&include_bytes!("data/zstd.tif")[..], Compression::Zstd),
        (include_bytes!("data/lzma.tif"), Compression::Lzma),
        (include_bytes!("data/webp.tif"), Compression::WebP),
    ] {
        assert_eq!(read_info(file).unwrap().compression, compression);
        assert_eq!(decode_rgba8(file).as_ref(), Ok(&expected));
        for length in 0..file.len() {
            let _ = decode_samples(&file[..length]);
        }
    }
}

const BASELINE_JPEG: &[u8] = include_bytes!("data/baseline.jpg");
const JPEG_SIZE: (u32, u32) = (45, 37);

fn jpeg_file(jpeg: &[u8], compression: u16, tags: (u16, u16)) -> Vec<u8> {
    let mut entries = base_entries(JPEG_SIZE.0, JPEG_SIZE.1, &[8; 3], 6, 3);
    entries.push(Entry::short(259, &[compression]));
    build_tiff(Endian::Big, false, &[jpeg.to_vec()], entries, Some(tags))
}

/// `jpegtran` made the progressive file from the coefficients of the other one.
#[test]
fn progressive_jpeg_has_the_pixels_of_the_baseline_one() {
    let baseline = decode_rgba8(&jpeg_file(BASELINE_JPEG, 7, (273, 279))).unwrap();
    // Close to the source, too.
    let source = gradient(JPEG_SIZE.0, JPEG_SIZE.1, false);
    let pairs = baseline.data.iter().zip(&source.data);
    let difference: u32 = pairs.map(|(&a, &b)| u32::from(a.abs_diff(b))).sum();
    assert!(difference < 45 * baseline.data.len() as u32);

    let progressive = include_bytes!("data/progressive.jpg");
    let file = jpeg_file(progressive, 7, (273, 279));
    assert_eq!(decode_rgba8(&file).as_ref(), Ok(&baseline));
    for length in 0..progressive.len() {
        let _ = decode_rgba8(&jpeg_file(&progressive[..length], 7, (273, 279)));
    }
}

#[test]
fn old_jpeg_as_a_stream_or_in_pieces() {
    let baseline = decode_rgba8(&jpeg_file(BASELINE_JPEG, 7, (273, 279))).unwrap();
    // The stream is where JPEGInterchangeFormat says.
    let stream = jpeg_file(BASELINE_JPEG, 6, (513, 514));
    assert_eq!(decode_rgba8(&stream).as_ref(), Ok(&baseline));

    // Tags give the place of each table, and of the coefficients.
    let (mut quantization, mut dc, mut ac) = (Vec::new(), Vec::new(), Vec::new());
    let mut at = 2;
    let coefficients = loop {
        let length = usize::from(BASELINE_JPEG[at + 2]) << 8 | usize::from(BASELINE_JPEG[at + 3]);
        let content = 8 + at as u32 + 5;
        match (BASELINE_JPEG[at + 1], BASELINE_JPEG[at + 4] >> 4) {
            (0xDB, _) => quantization.push(content),
            (0xC4, 0) => dc.push(content),
            (0xC4, _) => ac.push(content),
            (0xDA, _) => break at + 2 + length,
            _ => {}
        }
        at += 2 + length;
    };
    let mut entries = base_entries(JPEG_SIZE.0, JPEG_SIZE.1, &[8; 3], 6, 3);
    entries.push(Entry::short(259, &[6]));
    entries.push(Entry::short(512, &[1]));
    entries.push(Entry::short(530, &[2, 2]));
    entries.push(Entry::long(273, &[8 + coefficients as u32]));
    entries.push(Entry::long(
        279,
        &[(BASELINE_JPEG.len() - coefficients) as u32],
    ));
    for (tag, tables) in [(519, quantization), (520, dc), (521, ac)] {
        // Cb and Cr share theirs.
        assert_eq!(tables.len(), 2);
        entries.push(Entry::long(tag, &[tables[0], tables[1], tables[1]]));
    }
    let pieces = build_tiff(
        Endian::Little,
        false,
        &[BASELINE_JPEG.to_vec()],
        entries,
        None,
    );
    assert_eq!(decode_rgba8(&pieces).as_ref(), Ok(&baseline));
}

#[test]
fn files_with_unusual_tags() {
    // Tiles whose offsets are under the tags of strips.
    let mut entries = base_entries(3, 2, &[8], 1, 1);
    entries.push(Entry::long(322, &[2]));
    entries.push(Entry::long(323, &[2]));
    let tiles = [vec![1, 2, 4, 5], vec![3, 0, 6, 0]];
    let file = build_tiff(Endian::Little, false, &tiles, entries, Some((273, 279)));
    let expected = SampleData::U8(vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(decode_samples(&file).unwrap().data, expected);

    // No StripByteCounts: the sizes are under a private tag.
    let mut entries = base_entries(3, 2, &[8], 1, 1);
    entries.push(Entry::long(278, &[1]));
    let strips = [vec![1, 2, 3], vec![4, 5, 6]];
    let file = build_tiff(Endian::Little, false, &strips, entries, Some((273, 40000)));
    assert_eq!(decode_samples(&file).unwrap().data, expected);

    // A palette for 16-bit samples.
    let mut map = vec![0; 3 * 65536];
    (map[40000], map[65536 + 40000], map[2 * 65536 + 40000]) = (0x1100, 0x2200, 0x3300);
    let mut entries = base_entries(1, 1, &[16], 3, 1);
    entries.push(Entry::short(320, &map));
    let sample = 40000u16.to_le_bytes().to_vec();
    let file = build_tiff(Endian::Little, false, &[sample], entries, Some((273, 279)));
    assert_eq!(decode_rgba8(&file).unwrap().data, [0x11, 0x22, 0x33, 255]);
}

#[test]
fn channels_without_a_meaning_are_not_alpha() {
    let file = |extra: Option<&[u16]>| {
        let mut entries = base_entries(1, 1, &[8; 5], 2, 5);
        entries.extend(extra.map(|kinds| Entry::short(338, kinds)));
        build_tiff(
            Endian::Little,
            false,
            &[vec![1, 2, 3, 4, 5]],
            entries,
            Some((273, 279)),
        )
    };
    for (extra, alpha, opacity) in [
        (None, None, 255),
        (Some(&[0, 0][..]), None, 255),
        (Some(&[0, 2]), Some(4), 5),
    ] {
        let file = file(extra);
        let samples = decode_samples(&file).unwrap();
        assert_eq!((samples.channels, samples.colours), (5, 3));
        assert_eq!(samples.alpha, alpha);
        assert_eq!(samples.data, SampleData::U8(vec![1, 2, 3, 4, 5]));
        assert_eq!(decode_rgba8(&file).unwrap().data, [1, 2, 3, opacity]);
        assert_eq!(
            decode_samples(&encode_samples(&samples, &EncodeOptions::default()).unwrap()),
            Ok(samples)
        );
    }
}

#[test]
fn damaged_files_never_panic() {
    let mut state = 1u32;
    let mut random = move || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as usize
    };
    let mut options = EncodeOptions::default();
    let mut files: Vec<Vec<u8>> = vec![
        include_bytes!("data/fax_g3_2d.tif").to_vec(),
        include_bytes!("data/fax_g4.tif").to_vec(),
        include_bytes!("data/jpeg_420.tif").to_vec(),
        include_bytes!("data/jpeg_422_restart.tif").to_vec(),
        include_bytes!("data/jpeg_gray.tif").to_vec(),
        include_bytes!("data/zstd.tif").to_vec(),
        include_bytes!("data/lzma.tif").to_vec(),
        include_bytes!("data/webp.tif").to_vec(),
        jpeg_file(include_bytes!("data/progressive.jpg"), 7, (273, 279)),
        jpeg_file(BASELINE_JPEG, 6, (513, 514)),
    ];
    for compression in [Compression::Lzw, Compression::Deflate] {
        options.compression = compression;
        for bits in [8, 16, 32] {
            files.push(encode_samples(&samples(20, 20, 3, bits), &options).unwrap());
        }
    }
    let limits = Options {
        max_pixels: 1 << 20,
        max_alloc: 1 << 25,
        max_threads: 1,
    };
    for file in &files {
        for _ in 0..200 {
            let mut damaged = file.clone();
            for _ in 0..1 + random() % 4 {
                let index = random() % damaged.len();
                damaged[index] = random() as u8;
            }
            let _ = decode_samples_with_options(&damaged, &limits);
            let _ = decode_with_options(&damaged, &limits);
        }
    }
}
