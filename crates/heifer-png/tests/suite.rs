//! The files of PngSuite, against the pixels of libpng.

mod common;

use common::{
    TYPES, bits, chunk, file, ihdr, random_file, read_all, rgba, rows, small, wide, zlib,
};
use heifer_png::{
    ColorType, EncodeOptions, Image, Speed, decode, decode_samples, encode_samples, read_info,
    read_metadata,
};

const FOLDER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pngsuite/");

fn color_type(number: u8) -> ColorType {
    match number {
        0 => ColorType::Gray,
        2 => ColorType::Rgb,
        3 => ColorType::Palette,
        4 => ColorType::GrayAlpha,
        _ => ColorType::Rgba,
    }
}

fn sum(image: &Image) -> u64 {
    let fnv = |sum: u64, byte: u8| (sum ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    let start = 0xcbf2_9ce4_8422_2325;
    if image.bit_depth == 16 {
        let bytes = image.data.iter().flat_map(|value| value.to_be_bytes());
        bytes.fold(start, fnv)
    } else {
        image
            .data
            .iter()
            .fold(start, |sum, &value| fnv(sum, value as u8))
    }
}

/// The name, the file and the expected numbers of each picture.
fn suite() -> Vec<(String, Vec<u8>, Vec<u32>, u64)> {
    let list = std::fs::read_to_string(format!("{FOLDER}expected.txt")).unwrap();
    let lines = list.lines().filter(|line| !line.starts_with('#'));
    let suite: Vec<_> = lines
        .map(|line| {
            let mut fields = line.split(' ');
            let name = fields.next().unwrap().to_owned();
            let sum = u64::from_str_radix(fields.next_back().unwrap(), 16).unwrap();
            let numbers = fields.map(|field| field.parse().unwrap()).collect();
            let data = std::fs::read(format!("{FOLDER}{name}")).unwrap();
            (name, data, numbers, sum)
        })
        .collect();
    assert_eq!(suite.len(), 60);
    suite
}

#[test]
fn pixels_of_libpng() {
    for (name, data, numbers, expected) in suite() {
        let image = read_all(&data, &small(1)).unwrap_or_else(|error| panic!("{name}: {error}"));
        let info = read_info(&data).unwrap();
        assert_eq!(numbers[..2], [info.width, info.height], "{name}");
        assert_eq!(numbers[2], u32::from(info.bit_depth), "{name}");
        assert_eq!(color_type(numbers[3] as u8), info.color_type, "{name}");
        assert_eq!(numbers[4] == 1, info.interlaced, "{name}");
        assert_eq!(info.animation, None, "{name}");
        assert_eq!(info.has_alpha, image.has_alpha, "{name}");
        assert_eq!(image.bit_depth, if numbers[2] == 16 { 16 } else { 8 });
        assert_eq!(sum(&image), expected, "{name}");
    }
}

#[test]
fn gamma_of_the_suite() {
    for (name, data, ..) in suite() {
        let expected = match name.as_str() {
            "ftbbn0g01.png" => None,
            "ftbbn0g02.png" => Some(45_455),
            // The interlaced ones have lost it.
            _ => (!name.contains("ibas") && !name.contains("ift")).then_some(100_000),
        };
        let gamma = read_metadata(&data).unwrap().gamma;
        assert_eq!(gamma, expected, "{name}");
    }
}

#[test]
fn the_suite_encoded_again() {
    for (name, data, ..) in suite() {
        let samples = decode_samples(&data).unwrap();
        for speed in [Speed::Fastest, Speed::Fast, Speed::Medium, Speed::Slow] {
            let mut options = EncodeOptions::default();
            options.speed = speed;
            let file = encode_samples(&samples, &options).unwrap();
            let again = decode(&file).unwrap();
            assert_eq!(wide(&again), rgba(&samples), "{name} {speed:?}");
        }
    }
}

/// Undoes filters and passes one bit at a time, as the specification says it, without any of the
/// ways to go faster.
fn slow_decode(size: (u32, u32), depth: u8, color: u8, interlaced: bool, data: &[u8]) -> Vec<u16> {
    let bits = bits(depth, color);
    let channels = bits / u32::from(depth);
    let back = bits.div_ceil(8) as usize;
    let mut out = vec![0; (size.0 * size.1 * channels) as usize];
    let whole = [[0, 0, 1, 1]];
    let passes = [
        [0, 0, 8, 8],
        [4, 0, 8, 8],
        [0, 4, 4, 8],
        [2, 0, 4, 4],
        [0, 2, 2, 4],
        [1, 0, 2, 2],
        [0, 1, 1, 2],
    ];
    let mut at = 0;
    for &[x0, y0, dx, dy] in if interlaced { &passes[..] } else { &whole } {
        let width = size.0.saturating_sub(x0).div_ceil(dx);
        let length = (width * bits).div_ceil(8) as usize;
        let mut above = vec![0u8; length];
        if width == 0 {
            continue;
        }
        for y in (y0..size.1).step_by(dy as usize) {
            let filter = data[at];
            let mut row = data[at + 1..at + 1 + length].to_vec();
            at += 1 + length;
            for i in 0..length {
                let a = if i >= back {
                    i32::from(row[i - back])
                } else {
                    0
                };
                let b = i32::from(above[i]);
                let c = if i >= back {
                    i32::from(above[i - back])
                } else {
                    0
                };
                let p = a + b - c;
                let paeth = [a, b, c].into_iter().min_by_key(|v| (p - v).abs()).unwrap();
                let guess = [0, a, b, (a + b) / 2, paeth][usize::from(filter)];
                row[i] = row[i].wrapping_add(guess as u8);
            }
            for x in 0..width {
                for channel in 0..channels {
                    let first = (x * channels + channel) * u32::from(depth);
                    let bit = |n: u32| row[(n / 8) as usize] >> (7 - n % 8) & 1;
                    let value = (first..first + u32::from(depth))
                        .fold(0, |value, n| value << 1 | u16::from(bit(n)));
                    let pixel = (y * size.0 + x0 + x * dx) * channels + channel;
                    out[pixel as usize] = value;
                }
            }
            above = row;
        }
    }
    assert_eq!(at, data.len());
    out
}

#[test]
fn every_type_and_size_against_a_slow_decoder() {
    let sizes = [1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33, 67];
    for (depth, color) in TYPES {
        for interlaced in [false, true] {
            for (index, &width) in sizes.iter().enumerate() {
                for height in [1, 5, sizes[sizes.len() - 1 - index]] {
                    let size = (width, height);
                    let data = random_file(size, depth, color, interlaced);
                    let chunks = common::split(&data);
                    let body = |name: &[u8]| {
                        let chunk = chunks.iter().find(|chunk| &chunk[4..8] == name);
                        chunk.map_or(&[][..], |chunk| &chunk[8..chunk.len() - 4])
                    };
                    let (length, _) = rows(width, height, bits(depth, color), interlaced);
                    let rows = heifer_deflate::decode_to_vec(body(b"IDAT"), length).unwrap();
                    let values = slow_decode(size, depth, color, interlaced, &rows);
                    let expected: Vec<u16> = if color == 3 {
                        let (palette, alpha) = (body(b"PLTE"), body(b"tRNS"));
                        let pixel = |&index: &u16| {
                            let index = usize::from(index);
                            let rgb = &palette[index * 3..][..3];
                            let alpha = *alpha.get(index).unwrap_or(&255);
                            [rgb[0], rgb[1], rgb[2], alpha].map(|value| u16::from(value) * 257)
                        };
                        values.iter().flat_map(pixel).collect()
                    } else {
                        let most = (1u32 << depth) - 1;
                        let scale = |value: u16| (u32::from(value) * 65535 / most) as u16;
                        let channels = usize::from(bits(depth, color) as u16 / u16::from(depth));
                        let pixel = |p: &[u16]| match p.len() {
                            1 => [p[0], p[0], p[0], most as u16],
                            2 => [p[0], p[0], p[0], p[1]],
                            3 => [p[0], p[1], p[2], most as u16],
                            _ => [p[0], p[1], p[2], p[3]],
                        };
                        let pixels = values.chunks(channels).flat_map(pixel);
                        pixels.map(scale).collect()
                    };
                    let image = read_all(&data, &small(1)).unwrap();
                    let what = format!("{size:?}, {depth} bits, type {color}, {interlaced}");
                    assert!(wide(&image) == expected, "{what}");
                }
            }
        }
    }
}

#[test]
fn a_transparent_color() {
    // Gray levels, of which one is transparent, whatever the depth.
    for (depth, value, row) in [
        (1, 1, vec![0b0100_0000]),
        (2, 2, vec![0b0110_1100]),
        (4, 9, vec![0x39, 0x09]),
        (8, 77, vec![1, 77, 78, 77]),
    ] {
        let data = file(&[
            ihdr(4, 1, depth, 0, false),
            chunk(b"tRNS", &[0, value]),
            chunk(b"IDAT", &zlib(&[vec![0], row.clone()].concat())),
            chunk(b"IEND", &[]),
        ]);
        let image = read_all(&data, &small(1)).unwrap();
        assert!(image.has_alpha && read_info(&data).unwrap().has_alpha);
        let level = u16::from(value) * 255 / ((1 << depth) - 1);
        for pixel in image.data.chunks(4) {
            assert_eq!(pixel[3], if pixel[0] == level { 0 } else { 255 }, "{depth}");
        }
        assert!(image.data.chunks(4).any(|pixel| pixel[3] == 0));
    }
    // All of the 16 bits count: a colour of the same high bytes stays opaque.
    let data = file(&[
        ihdr(2, 1, 16, 2, false),
        chunk(b"tRNS", &[1, 2, 3, 4, 5, 6]),
        chunk(b"IDAT", &zlib(&[0, 1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 7])),
        chunk(b"IEND", &[]),
    ]);
    let image = read_all(&data, &small(1)).unwrap();
    let expected = [0x102, 0x304, 0x506, 0, 0x102, 0x304, 0x507, 65535];
    assert_eq!(image.data, expected);
}

#[test]
fn an_index_out_of_the_palette_is_opaque_black() {
    let data = file(&[
        ihdr(4, 1, 2, 3, false),
        chunk(b"PLTE", &[10, 20, 30, 40, 50, 60]),
        chunk(b"tRNS", &[7]),
        chunk(b"IDAT", &zlib(&[0, 0b0001_1011])),
        chunk(b"IEND", &[]),
    ]);
    let image = read_all(&data, &small(1)).unwrap();
    let expected = [
        [10, 20, 30, 7],
        [40, 50, 60, 255],
        [0, 0, 0, 255],
        [0, 0, 0, 255],
    ];
    assert_eq!(image.data, expected.concat());
}
