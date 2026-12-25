//! Files made by hand, and what every decoder must respect.

// Each test file uses its own part of these.
#![allow(dead_code)]

use heifer_png::{
    Animation, Error, Image, Metadata, Options, SampleData, Samples, decode_samples_with_options,
    decode_with_options, read_info, read_metadata,
};

/// The CRC-32 of a chunk, one bit at a time: not the code under test.
fn crc(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |crc, _| {
            (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

pub fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let named = [name, data].concat();
    let length = (data.len() as u32).to_be_bytes();
    [&length[..], &named, &crc(&named).to_be_bytes()].concat()
}

/// A file made of these chunks.
pub fn file(chunks: &[Vec<u8>]) -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n".to_vec(), chunks.concat()].concat()
}

/// The chunks of a file, whole.
pub fn split(file: &[u8]) -> Vec<Vec<u8>> {
    let mut rest = &file[8..];
    let mut chunks = Vec::new();
    while !rest.is_empty() {
        let length = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let (chunk, after) = rest.split_at(length + 12);
        chunks.push(chunk.to_vec());
        rest = after;
    }
    chunks
}

pub fn ihdr(width: u32, height: u32, depth: u8, color: u8, interlaced: bool) -> Vec<u8> {
    let mut data = [width.to_be_bytes(), height.to_be_bytes()].concat();
    data.extend([depth, color, 0, 0, u8::from(interlaced)]);
    chunk(b"IHDR", &data)
}

pub fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    heifer_deflate::encode(data, &mut out);
    out
}

/// Rows of `row` bytes, each after a filter byte of 0.
pub fn unfiltered(pixels: &[u8], row: usize) -> Vec<u8> {
    pixels
        .chunks(row)
        .flat_map(|row| [&[0], row].concat())
        .collect()
}

pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() >> 16) as usize % limit
    }

    pub fn bytes(&mut self, count: usize) -> Vec<u8> {
        (0..count).map(|_| (self.next() >> 24) as u8).collect()
    }
}

/// The length of the filtered rows of an image, with those of its seven passes if it is
/// interlaced, and where each row starts.
pub fn rows(width: u32, height: u32, bits: u32, interlaced: bool) -> (usize, Vec<usize>) {
    let passes: &[[u32; 4]] = if interlaced {
        &[
            [0, 0, 8, 8],
            [4, 0, 8, 8],
            [0, 4, 4, 8],
            [2, 0, 4, 4],
            [0, 2, 2, 4],
            [1, 0, 2, 2],
            [0, 1, 1, 2],
        ]
    } else {
        &[[0, 0, 1, 1]]
    };
    let (mut length, mut starts) = (0, Vec::new());
    for &[x, y, every_x, every_y] in passes {
        let width = width.saturating_sub(x).div_ceil(every_x);
        let height = height.saturating_sub(y).div_ceil(every_y);
        if width > 0 {
            for _ in 0..height {
                starts.push(length);
                length += 1 + (width * bits).div_ceil(8) as usize;
            }
        }
    }
    (length, starts)
}

/// Bits per pixel of a colour type.
pub fn bits(depth: u8, color: u8) -> u32 {
    let channels = match color {
        2 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    };
    u32::from(depth) * channels
}

/// A file with every filter, random pixels, and a full palette if it needs one.
pub fn random_file(size: (u32, u32), depth: u8, color: u8, interlaced: bool) -> Vec<u8> {
    let mut random = Random(u64::from(depth) << 8 | u64::from(color) << 4 | 1);
    let (length, starts) = rows(size.0, size.1, bits(depth, color), interlaced);
    let mut data = random.bytes(length);
    for (index, start) in starts.into_iter().enumerate() {
        data[start] = index as u8 % 5;
    }
    let mut chunks = vec![ihdr(size.0, size.1, depth, color, interlaced)];
    if color == 3 {
        let colors = 1 << depth;
        chunks.push(chunk(b"PLTE", &random.bytes(3 * colors)));
        chunks.push(chunk(b"tRNS", &random.bytes(colors / 2 + 1)));
    }
    chunks.push(chunk(b"IDAT", &zlib(&data)));
    chunks.push(chunk(b"IEND", &[]));
    file(&chunks)
}

/// The colour types and depths of the specification.
pub const TYPES: [(u8, u8); 15] = [
    (1, 0),
    (2, 0),
    (4, 0),
    (8, 0),
    (16, 0),
    (8, 2),
    (16, 2),
    (1, 3),
    (2, 3),
    (4, 3),
    (8, 3),
    (8, 4),
    (16, 4),
    (8, 6),
    (16, 6),
];

/// Small limits, so that a damaged size is refused at once.
pub fn small(max_threads: usize) -> Options {
    let mut options = Options::new();
    options.max_pixels = 1 << 20;
    options.max_alloc = 1 << 24;
    options.max_threads = max_threads;
    options
}

/// The error of a function, which must not hide a panic in a thread.
pub fn sound<T>(result: Result<T, Error>) -> Result<T, Error> {
    assert_ne!(
        result.as_ref().err(),
        Some(&Error::Corrupt("a thread stopped"))
    );
    result
}

/// Gives a file to every function that reads one, and checks that they agree.
pub fn read_all(data: &[u8], options: &Options) -> Result<Image, Error> {
    let info = sound(read_info(data));
    let _: Result<Metadata, Error> = sound(read_metadata(data));
    let deep = sound(decode_with_options::<u16>(data, options));
    let eight = sound(decode_with_options::<u8>(data, options));
    let samples = sound(decode_samples_with_options(data, options));
    if let Ok(image) = &deep {
        let info = info.expect("the description of a file that can be decoded");
        assert_eq!((info.width, info.height), (image.width, image.height));
        let pixels = u64::from(image.width) * u64::from(image.height);
        assert!(pixels <= options.max_pixels);
        assert_eq!(image.data.len() as u64, pixels * 4);
        let eight = eight.expect("the same file in 8 bits");
        assert_eq!(eight.data, image.to_rgba8());
        let samples = samples.expect("the same file by channels");
        assert_eq!(rgba(&samples), wide(image));
    } else {
        assert!(eight.is_err() && samples.is_err());
    }
    // Animations have limits of their own: the number of frames is that of the chunks.
    if let Ok(Some(frames)) = sound(Animation::<u8>::new(data, options)) {
        for frame in frames.take(100) {
            let Ok(frame) = sound(frame) else { break };
            let pixels = u64::from(frame.image.width) * u64::from(frame.image.height);
            assert_eq!(frame.image.data.len() as u64, pixels * 4);
        }
    }
    deep
}

/// Samples of 8 or 16 bits, as 16 bits.
pub fn wide(image: &Image) -> Vec<u16> {
    let scale = if image.bit_depth == 8 { 257 } else { 1 };
    image.data.iter().map(|&value| value * scale).collect()
}

/// Samples as RGBA of 16 bits.
pub fn rgba(samples: &Samples) -> Vec<u16> {
    let values: Vec<u16> = match &samples.data {
        SampleData::U8(values) => values.iter().map(|&value| u16::from(value) * 257).collect(),
        SampleData::U16(values) => values.clone(),
        other => panic!("other samples: {other:?}"),
    };
    let pixel = |p: &[u16]| match *p {
        [gray] => [gray, gray, gray, 65535],
        [gray, alpha] => [gray, gray, gray, alpha],
        [red, green, blue] => [red, green, blue, 65535],
        [red, green, blue, alpha] => [red, green, blue, alpha],
        _ => panic!("{} channels", p.len()),
    };
    values
        .chunks(usize::from(samples.channels))
        .flat_map(pixel)
        .collect()
}
