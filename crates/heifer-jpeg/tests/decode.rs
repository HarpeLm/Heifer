//! Decoding of files built here: every kind of scan, colours, damaged and hostile files.

use std::process::Command;
use std::time::{Duration, Instant};

use heifer_jpeg::{
    ColorType, EncodeOptions, Error, Options, Samples, decode, decode_rgba8, decode_samples,
    decode_samples_with_options, decode_with_options, encode_samples, read_info, read_metadata,
};

/// A generator of numbers (xorshift).
struct Random(u32);

impl Random {
    fn below(&mut self, limit: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 % limit
    }
}

/// Some components, their first and last coefficients, and the bits before and after the scan.
type Scan = (&'static [usize], usize, usize, u8, u8);

const PROGRESSIVE: &[Scan] = &[
    (&[0, 1, 2], 0, 0, 0, 1),
    (&[0], 1, 5, 0, 2),
    (&[2], 1, 63, 0, 1),
    (&[1], 1, 63, 0, 1),
    (&[0], 6, 63, 0, 2),
    (&[0], 1, 63, 2, 1),
    (&[0, 1, 2], 0, 0, 1, 0),
    (&[2], 1, 63, 1, 0),
    (&[1], 1, 63, 1, 0),
    (&[0], 1, 63, 1, 0),
];

/// An image to write, by its coefficients.
#[derive(Clone)]
struct File {
    width: usize,
    height: usize,
    /// Name and sampling factors.
    components: Vec<(u8, usize, usize)>,
    /// Quantized blocks of each component, with their padding, in zigzag order.
    blocks: Vec<Vec<[i32; 64]>>,
    progressive: bool,
    scans: Vec<Scan>,
    interval: usize,
}

fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
    let length = (data.len() as u16 + 2).to_be_bytes();
    [&[0xFF, marker], &length[..], data].concat()
}

/// The segments that every file of these tests has: codes of 8 bits, equal to their symbols.
fn tables() -> Vec<u8> {
    let steps: Vec<u8> = (0..64).map(|index| 3 + index / 4).collect();
    let codes = |class: u8, count: u8| {
        let mut data = vec![class, 0, 0, 0, 0, 0, 0, 0, count, 0, 0, 0, 0, 0, 0, 0, 0];
        data.extend(0..count);
        segment(0xC4, &data)
    };
    [
        segment(0xDB, &[&[0][..], &steps].concat()),
        codes(0, 12),
        codes(16, 255),
    ]
    .concat()
}

#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    buffer: u32,
    count: u32,
}

impl Bits {
    fn put(&mut self, value: i32, size: u32) {
        for shift in (0..size).rev() {
            self.buffer = self.buffer << 1 | (value >> shift & 1) as u32;
            self.count += 1;
            if self.count == 8 {
                self.out.push(self.buffer as u8);
                if self.buffer as u8 == 0xFF {
                    self.out.push(0);
                }
                self.count = 0;
            }
        }
    }

    fn end(&mut self) {
        while self.count != 0 {
            self.put(1, 1);
        }
    }

    /// Writes `run` zeros and a value.
    fn value(&mut self, run: usize, value: i32) {
        let size = 32 - value.unsigned_abs().leading_zeros();
        self.put((run << 4) as i32 | size as i32, 8);
        self.put(if value < 0 { value - 1 } else { value }, size);
    }
}

impl File {
    /// An image with random coefficients.
    fn new(width: usize, height: usize, factors: &[(usize, usize)], seed: u32) -> Self {
        let mut random = Random(seed | 1);
        let widest = factors.iter().map(|factor| factor.0).max().unwrap();
        let tallest = factors.iter().map(|factor| factor.1).max().unwrap();
        let blocks = |&(horizontal, vertical): &(usize, usize)| {
            let across = width.div_ceil(8 * widest) * horizontal;
            let down = height.div_ceil(8 * tallest) * vertical;
            let mut block = || {
                let mut block = [0; 64];
                block[0] = random.below(400) as i32 - 200;
                for _ in 0..random.below(8) {
                    let at = random.below(63).min(random.below(63)) as usize;
                    block[1 + at] = random.below(40) as i32 - 20;
                }
                block
            };
            (0..across * down).map(|_| block()).collect()
        };
        let components = (1..)
            .zip(factors)
            .map(|(id, factor)| (id, factor.0, factor.1));
        Self {
            width,
            height,
            blocks: factors.iter().map(blocks).collect(),
            components: components.collect(),
            progressive: false,
            scans: vec![(&[0, 1, 2, 3][..factors.len()], 0, 63, 0, 0)],
            interval: 0,
        }
    }

    fn with(&self, progressive: bool, scans: &[Scan], interval: usize) -> Self {
        Self {
            progressive,
            scans: scans.to_vec(),
            interval,
            ..self.clone()
        }
    }

    fn header(&self) -> Vec<u8> {
        let mut frame = vec![8];
        frame.extend((self.height as u16).to_be_bytes());
        frame.extend((self.width as u16).to_be_bytes());
        frame.push(self.components.len() as u8);
        for &(id, horizontal, vertical) in &self.components {
            frame.extend([id, (horizontal << 4 | vertical) as u8, 0]);
        }
        let interval = (self.interval as u16).to_be_bytes();
        [
            tables(),
            segment(if self.progressive { 0xC2 } else { 0xC0 }, &frame),
            segment(0xDD, &interval),
        ]
        .concat()
    }

    fn write(&self) -> Vec<u8> {
        self.write_after(&[])
    }

    /// The file, with other segments at its start.
    fn write_after(&self, segments: &[u8]) -> Vec<u8> {
        let scans: Vec<_> = self.scans.iter().map(|scan| self.scan(scan)).collect();
        [
            &[0xFF, 0xD8],
            segments,
            &self.header(),
            &scans.concat(),
            &[0xFF, 0xD9],
        ]
        .concat()
    }

    fn scan(&self, &(parts, start, end, high, low): &Scan) -> Vec<u8> {
        let widest = self.components.iter().map(|part| part.1).max().unwrap();
        let tallest = self.components.iter().map(|part| part.2).max().unwrap();
        let mut header = vec![parts.len() as u8];
        for &part in parts {
            header.extend([self.components[part].0, 0]);
        }
        header.extend([start as u8, end as u8, high << 4 | low]);
        let (mut across, mut down) = (
            self.width.div_ceil(8 * widest),
            self.height.div_ceil(8 * tallest),
        );
        if let &[only] = parts {
            let (_, horizontal, vertical) = self.components[only];
            across = (self.width * horizontal).div_ceil(widest).div_ceil(8);
            down = (self.height * vertical).div_ceil(tallest).div_ceil(8);
        }
        let mut bits = Bits::default();
        let mut previous = [0; 4];
        for unit in 0..across * down {
            if self.interval > 0 && unit > 0 && unit % self.interval == 0 {
                bits.end();
                let number = (unit / self.interval - 1) % 8;
                bits.out.extend([0xFF, 0xD0 + number as u8]);
                previous = [0; 4];
            }
            for &part in parts {
                let (_, horizontal, vertical) = self.components[part];
                let stride = self.width.div_ceil(8 * widest) * horizontal;
                let (h, v) = if parts.len() == 1 {
                    (1, 1)
                } else {
                    (horizontal, vertical)
                };
                for index in 0..h * v {
                    let x = unit % across * h + index % h;
                    let y = unit / across * v + index / h;
                    let block = &self.blocks[part][y * stride + x];
                    if start == 0 && high > 0 {
                        bits.put(block[0] >> low, 1);
                    } else if start == 0 {
                        let average = block[0] >> low;
                        bits.value(0, average - previous[part]);
                        previous[part] = average;
                    }
                    if end > 0 && high == 0 {
                        first(&mut bits, &block[start.max(1)..=end], low);
                    } else if end > 0 {
                        next(&mut bits, &block[start..=end], low);
                    }
                }
            }
        }
        bits.end();
        [segment(0xDA, &header), bits.out].concat()
    }
}

/// The high bits of a band, or all of them.
fn first(bits: &mut Bits, band: &[i32], low: u8) {
    let mut run = 0;
    for &value in band {
        // Towards zero, unlike a shift.
        let value = value / (1 << low);
        if value == 0 {
            run += 1;
            continue;
        }
        while run > 15 {
            bits.put(0xF0, 8);
            run -= 16;
        }
        bits.value(run, value);
        run = 0;
    }
    if run > 0 {
        bits.put(0, 8);
    }
}

/// One more bit of a band.
fn next(bits: &mut Bits, band: &[i32], low: u8) {
    let mut run = 0;
    let mut corrections = Vec::new();
    let flush = |bits: &mut Bits, corrections: &mut Vec<i32>| {
        for bit in corrections.drain(..) {
            bits.put(bit, 1);
        }
    };
    let last = band.iter().rposition(|value| value.abs() >> low == 1);
    for (index, value) in band.iter().enumerate() {
        let size = value.abs() >> low;
        if size > 1 {
            corrections.push(size & 1);
            continue;
        }
        if size == 0 {
            run += 1;
            if run == 16 && last.is_some_and(|last| last > index) {
                bits.put(0xF0, 8);
                flush(bits, &mut corrections);
                run = 0;
            }
            continue;
        }
        bits.put(run << 4 | 1, 8);
        bits.put(i32::from(*value > 0), 1);
        flush(bits, &mut corrections);
        run = 0;
    }
    if run > 0 || !corrections.is_empty() {
        bits.put(0, 8);
        flush(bits, &mut corrections);
    }
}

fn with_threads(file: &[u8], max_threads: usize) -> Result<Samples, Error> {
    let mut options = Options::new();
    options.max_threads = max_threads;
    decode_samples_with_options(file, &options)
}

/// The result, checked to be that of one thread too.
fn samples(file: &[u8]) -> Result<Samples, Error> {
    let result = with_threads(file, 1);
    for threads in 2..=4 {
        assert_eq!(with_threads(file, threads), result);
    }
    result
}

const SAMPLINGS: [[(usize, usize); 3]; 9] = [
    [(1, 1), (1, 1), (1, 1)],
    [(2, 1), (1, 1), (1, 1)],
    [(1, 2), (1, 1), (1, 1)],
    [(2, 2), (1, 1), (1, 1)],
    [(4, 1), (1, 1), (2, 1)],
    [(2, 2), (2, 1), (1, 2)],
    [(1, 1), (2, 2), (1, 1)],
    [(3, 1), (2, 1), (1, 1)],
    [(1, 4), (1, 3), (1, 2)],
];

/// The scans, their order and the restart markers do not change the pixels.
#[test]
fn every_kind_of_scan() {
    let sizes = [(1, 1), (7, 9), (17, 16), (33, 40), (300, 280)];
    for (index, factors) in SAMPLINGS.iter().enumerate() {
        for (width, height) in sizes {
            let file = File::new(width, height, factors, index as u32 + 9);
            let expected = samples(&file.write()).unwrap();
            assert_eq!(expected.data.len(), width * height * 3);
            let separate: &[Scan] = &[
                (&[2], 0, 63, 0, 0),
                (&[0], 0, 63, 0, 0),
                (&[1], 0, 63, 0, 0),
            ];
            let pair: &[Scan] = &[(&[1], 0, 63, 0, 0), (&[0, 2], 0, 63, 0, 0)];
            let widest = factors.iter().map(|factor| factor.0).max().unwrap();
            let row = width.div_ceil(8 * widest);
            for interval in [0, 1, 5, row, 3 * row] {
                for (progressive, scans) in [
                    (false, &file.scans[..]),
                    (false, separate),
                    (false, pair),
                    (true, PROGRESSIVE),
                ] {
                    let other = file.with(progressive, scans, interval).write();
                    assert_eq!(read_info(&other).unwrap().progressive, progressive);
                    let same = samples(&other).as_ref() == Ok(&expected);
                    assert!(same, "{factors:?} {width}x{height} {interval} {scans:?}");
                }
            }
        }
    }
}

/// A single component has scans of blocks whatever its factors, which say nothing else.
#[test]
fn factors_of_a_gray_image() {
    let expected = samples(&File::new(21, 35, &[(1, 1)], 3).write()).unwrap();
    for factors in [(2, 2), (3, 1), (4, 4), (1, 2)] {
        let mut file = File::new(21, 35, &[(1, 1)], 3);
        let stride = 21usize.div_ceil(8 * factors.0) * factors.0;
        let down = 35usize.div_ceil(8 * factors.1) * factors.1;
        let mut blocks = vec![[0; 64]; stride * down];
        for (y, row) in file.blocks[0].chunks(3).enumerate() {
            blocks[y * stride..][..3].copy_from_slice(row);
        }
        file.blocks[0] = blocks;
        file.components[0] = (1, factors.0, factors.1);
        assert_eq!(
            samples(&file.write()).as_ref(),
            Ok(&expected),
            "{factors:?}"
        );
        let sampling = read_info(&file.write()).unwrap().sampling;
        assert_eq!(sampling[0], (factors.0 as u8, factors.1 as u8));
        assert_eq!(sampling[1], (0, 0));
    }
}

/// The nearest sample is repeated when a ratio is not whole.
#[test]
fn ratios_that_are_not_whole() {
    let mut file = File::new(24, 8, &[(3, 1), (2, 1), (1, 1)], 1);
    file.components = vec![(b'R', 3, 1), (b'G', 2, 1), (b'B', 1, 1)];
    for blocks in &mut file.blocks {
        for (index, block) in blocks.iter_mut().enumerate() {
            *block = [0; 64];
            block[0] = 100 * index as i32;
        }
    }
    let out = samples(&file.write()).unwrap();
    // The steps of 100 * 3 / 8 are between two blocks: samples 0 to 15 fill 24 pixels.
    let green: Vec<u8> = out.data[..72].chunks(3).map(|pixel| pixel[1]).collect();
    let step = green.iter().position(|&value| value != green[0]);
    assert_eq!(step, Some(12));
    // And each pair of samples, three pixels: the second one repeats the nearest.
    file.blocks[1][0][1] = 40;
    let out = samples(&file.write()).unwrap();
    let green: Vec<u8> = out.data[..12 * 3].chunks(3).map(|pixel| pixel[1]).collect();
    for part in green.chunks(3) {
        assert!(part[0] != part[1] && part[1] == part[2], "{green:?}");
    }
}

#[test]
fn matches_djpeg() {
    if Command::new("djpeg").arg("-version").output().is_err() {
        eprintln!("skipped: no djpeg");
        return;
    }
    let path = std::env::temp_dir().join(format!("heifer-jpeg-{}.jpg", std::process::id()));
    for factors in &SAMPLINGS[..7] {
        for size in [(1, 1), (3, 5), (18, 11), (40, 33)] {
            let file = File::new(size.0, size.1, factors, 77);
            for file in [file.clone(), file.with(true, PROGRESSIVE, 0)] {
                let file = file.write();
                std::fs::write(&path, &file).unwrap();
                let out = Command::new("djpeg").arg(&path).output().unwrap();
                assert!(out.stderr.is_empty(), "{out:?}");
                let ours = decode_samples(&file).unwrap().data;
                let theirs = &out.stdout[out.stdout.len() - ours.len()..];
                assert!(ours == theirs, "{factors:?} {size:?}");
            }
        }
    }
    std::fs::remove_file(&path).unwrap();
}

/// A file of 8x8 pixels of one colour.
fn plain(ids: &[u8], colour: &[u8], segments: &[u8]) -> Vec<u8> {
    let mut file = File::new(8, 8, &vec![(1, 1); ids.len()], 1);
    for ((component, &id), (blocks, &value)) in
        (file.components.iter_mut().zip(ids)).zip(file.blocks.iter_mut().zip(colour))
    {
        component.0 = id;
        blocks[0] = [0; 64];
        // Averages are 8 times the sample, and the step of the table is 3.
        blocks[0][0] = (i32::from(value) - 128) * 8 / 3;
    }
    file.write_after(segments)
}

fn adobe(transform: u8) -> Vec<u8> {
    segment(0xEE, &[b"Adobe\0\x64\0\0\0\0", &[transform][..]].concat())
}

fn jfif() -> Vec<u8> {
    segment(0xE0, b"JFIF\0\x01\x02\x01\0\x48\0\x48\0\0")
}

#[test]
fn colours() {
    use ColorType::{Cmyk, Gray, Rgb, YCbCr, Ycck};
    let yes = [152, 104, 200];
    let converted = [253, 109, 109];
    // The names and samples of the components, other segments, and what they should give.
    type Case<'a> = (&'a [u8], &'a [u8], Vec<u8>, ColorType, &'a [u8]);
    let kinds: [Case<'_>; 15] = [
        (&[9], &[152], vec![], Gray, &[152]),
        (&[1, 2, 3], &yes, vec![], YCbCr, &converted),
        (&[0, 1, 2], &yes, vec![], YCbCr, &converted),
        (&[7, 7, 7], &yes, vec![], YCbCr, &converted),
        (b"RGB", &yes, vec![], Rgb, &yes),
        (b"RGB", &yes, jfif(), YCbCr, &converted),
        (b"RGB", &yes, adobe(1), YCbCr, &converted),
        (&[1, 2, 3], &yes, adobe(0), Rgb, &yes),
        (
            &[1, 2, 3],
            &yes,
            [adobe(0), jfif()].concat(),
            YCbCr,
            &converted,
        ),
        (
            &[1, 2, 3, 4],
            &[152, 104, 200, 32],
            vec![],
            Cmyk,
            &[152, 104, 200, 32],
        ),
        (
            &[1, 2, 3, 4],
            &[152, 104, 200, 32],
            jfif(),
            Cmyk,
            &[152, 104, 200, 32],
        ),
        (
            &[1, 2, 3, 4],
            &[152, 104, 200, 32],
            adobe(0),
            Cmyk,
            &[103, 151, 55, 223],
        ),
        (
            &[1, 2, 3, 4],
            &[152, 104, 200, 32],
            adobe(1),
            Ycck,
            &[253, 109, 109, 223],
        ),
        (
            &[1, 2, 3, 4],
            &[152, 104, 200, 32],
            adobe(2),
            Ycck,
            &[253, 109, 109, 223],
        ),
        // An Adobe marker that is too short says nothing.
        (
            b"RGB",
            &yes,
            segment(0xEE, b"Adobe\0\x64\0\0\0\0"),
            Rgb,
            &yes,
        ),
    ];
    for (ids, colour, segments, kind, expected) in kinds {
        let file = plain(ids, colour, &segments);
        let info = read_info(&file).unwrap();
        assert_eq!((info.color_type, info.width, info.height), (kind, 8, 8));
        let out = samples(&file).unwrap();
        assert_eq!(usize::from(out.channels), ids.len());
        let near = |a: &[u8], b: &[u8]| a.iter().zip(b).all(|(&a, &b)| a.abs_diff(b) < 3);
        assert!(near(&out.data, expected), "{ids:?} {:?}", &out.data[..4]);

        let pixel = match out.data[..out.channels.into()] {
            [gray] => [gray, gray, gray, 255],
            [red, green, blue] => [red, green, blue, 255],
            [c, m, y, k] => {
                let mix = |ink: u8| {
                    let left = f64::from(255 - ink) * f64::from(255 - k) / 255.0;
                    left.round() as u8
                };
                [mix(c), mix(m), mix(y), 255]
            }
            _ => unreachable!(),
        };
        assert_eq!(decode_rgba8(&file).unwrap().data, pixel.repeat(64));
        let image = decode(&file).unwrap();
        assert_eq!((image.bit_depth, image.has_alpha), (8, false));
        assert_eq!(image.data, pixel.map(u16::from).repeat(64));
    }
}

/// Replaces the first `from` of a file.
fn replace(file: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = (file.windows(from.len()).position(|part| part == from)).expect("not in the file");
    [&file[..at], to, &file[at + from.len()..]].concat()
}

/// The same error from everything that needs the header.
fn refused(file: &[u8], error: &Error) {
    assert_eq!(read_info(file).as_ref(), Err(error));
    assert_eq!(samples(file).as_ref(), Err(error));
    assert_eq!(decode_rgba8(file).as_ref(), Err(error));
}

#[test]
fn what_is_refused() {
    let file = File::new(16, 16, &SAMPLINGS[3], 5).write();
    for (marker, what) in [
        (0xC3, "lossless coding"),
        (0xC5, "hierarchical coding"),
        (0xC6, "hierarchical coding"),
        (0xC7, "hierarchical coding"),
        (0xDE, "hierarchical coding"),
        (0xC9, "arithmetic coding"),
        (0xCA, "arithmetic coding"),
        (0xCB, "lossless arithmetic coding"),
        (0xCD, "hierarchical coding"),
    ] {
        let other = replace(&file, &[0xFF, 0xC0], &[0xFF, marker]);
        refused(&other, &Error::Unsupported(what));
    }
    let frame = |to: &[u8]| replace(&file, &[8, 0, 16, 0, 16, 3], to);
    refused(
        &frame(&[12, 0, 16, 0, 16, 3]),
        &Error::UnsupportedPrecision(12),
    );
    refused(&frame(&[8, 0, 16, 0, 0, 3]), &Error::Corrupt("frame"));
    refused(&frame(&[8, 0, 16, 0, 16, 4]), &Error::Corrupt("frame"));
    refused(&frame(&[8, 0, 0, 0, 16, 3]), &Error::Corrupt("height"));
    let factors = |to: &[u8]| replace(&file, &[1, 0x22, 0, 2, 0x11, 0], to);
    refused(
        &factors(&[1, 0x52, 0, 2, 0x11, 0]),
        &Error::Corrupt("frame"),
    );
    refused(
        &factors(&[1, 0x20, 0, 2, 0x11, 0]),
        &Error::Corrupt("frame"),
    );
    refused(
        &factors(&[1, 0x22, 4, 2, 0x11, 0]),
        &Error::Corrupt("frame"),
    );
    let two = File::new(16, 16, &[(1, 1); 2], 5).write();
    refused(&two, &Error::Unsupported("number of components"));

    let start = file
        .windows(2)
        .position(|part| part == [0xFF, 0xC0])
        .unwrap();
    let scan = file
        .windows(2)
        .position(|part| part == [0xFF, 0xDA])
        .unwrap();
    refused(b"", &Error::NotJpeg);
    refused(b"\x89PNG\r\n\x1a\n", &Error::NotJpeg);
    refused(&[0xFF, 0xD8], &Error::UnexpectedEof);
    refused(&[0xFF, 0xD8, 0xFF, 0xD9], &Error::Corrupt("no image"));
    refused(&file[..scan], &Error::UnexpectedEof);
    refused(
        &[&file[..start], &file[scan..]].concat(),
        &Error::Corrupt("no frame"),
    );
    let twice = [&file[..scan], &file[start..]].concat();
    refused(&twice, &Error::Corrupt("frame"));
    refused(
        &[0xFF, 0xD8, 0xFF, 0xE0, 0, 1],
        &Error::Corrupt("length of a segment"),
    );
}

/// Only decoding finds these.
#[test]
fn damaged_scans() {
    let whole = File::new(40, 24, &SAMPLINGS[3], 5);
    let file = whole.write();
    let scan = |to: &[u8]| replace(&file, &[0xFF, 0xDA, 0, 12, 3, 1, 0, 2, 0, 3, 0], to);
    let corrupt = |file: &[u8], what| {
        assert!(read_info(file).is_ok());
        assert_eq!(samples(file), Err(Error::Corrupt(what)));
    };
    corrupt(&scan(&[0xFF, 0xDA, 0, 12, 3, 1, 0, 2, 0, 9, 0]), "scan");
    corrupt(&scan(&[0xFF, 0xDA, 0, 12, 3, 1, 0, 2, 0, 1, 0]), "scan");
    corrupt(&scan(&[0xFF, 0xDA, 0, 12, 3, 1, 0, 2, 0, 3, 4]), "scan");
    corrupt(&scan(&[0xFF, 0xDA, 0, 12, 0, 1, 0, 2, 0, 3, 0]), "scan");
    corrupt(
        &scan(&[0xFF, 0xDA, 0, 12, 3, 1, 0, 2, 0, 3, 0x22]),
        "missing table",
    );
    corrupt(
        &replace(&file, &[1, 0x22, 0], &[1, 0x22, 1]),
        "missing table",
    );
    corrupt(
        &file[..file.len() - 9]
            .iter()
            .copied()
            .chain([0xFF, 0xD9])
            .collect::<Vec<_>>(),
        "missing coefficients",
    );
    // Eleven blocks in a unit.
    let large = File::new(40, 24, &[(3, 3), (1, 1), (1, 1)], 5).write();
    corrupt(&large, "scan");
    // More codes than a length has, and more symbols than there are.
    for counts in [[3, 0], [2, 1]] {
        let mut data = vec![0, counts[0], counts[1]];
        data.extend([0; 14]);
        data.extend([0; 3]);
        let bad = [&file[..2], &segment(0xC4, &data), &file[2..]].concat();
        corrupt(&bad, "Huffman table");
    }
    let one: &[Scan] = &[(&[0], 0, 63, 0, 0), (&[0], 0, 63, 0, 0)];
    corrupt(&whole.with(false, one, 0).write(), "repeated scan");
    corrupt(
        &whole.with(false, &one[..1], 0).write(),
        "missing component",
    );

    let progressive = |scans: &[Scan]| whole.with(true, scans, 0).write();
    corrupt(&progressive(&PROGRESSIVE[1..3]), "missing component");
    for scans in [
        // A bit twice, one before the first ones, and one that is left out.
        &[PROGRESSIVE[0], PROGRESSIVE[0]][..],
        &[PROGRESSIVE[0], PROGRESSIVE[7]],
        &[PROGRESSIVE[0], PROGRESSIVE[1], (&[0], 1, 5, 1, 0)],
        &[PROGRESSIVE[0], PROGRESSIVE[1], (&[0], 1, 5, 2, 0)],
    ] {
        corrupt(&progressive(scans), "order of the scans");
    }
    for parameters in [[1, 0, 0], [0, 5, 0], [1, 64, 0], [1, 63, 14], [5, 4, 0]] {
        let good = progressive(&[PROGRESSIVE[0], (&[0], 1, 63, 0, 1)]);
        let bad = replace(
            &good,
            &[1, 0, 1, 63, 1],
            &[&[1, 0], &parameters[..]].concat(),
        );
        corrupt(&bad, "scan");
    }

    // Restart markers: another number, another marker, and one that is left out.
    let file = whole.with(false, &whole.scans, 3).write();
    assert_eq!(samples(&file), samples(&whole.write()));
    corrupt(
        &replace(&file, &[0xFF, 0xD0], &[0xFF, 0xD1]),
        "restart marker",
    );
    corrupt(
        &replace(&file, &[0xFF, 0xD0], &[0xFF, 0xD9]),
        "restart marker",
    );
    corrupt(&replace(&file, &[0xFF, 0xD0], &[]), "restart marker");
}

#[test]
fn markers_with_padding() {
    let whole = File::new(40, 24, &SAMPLINGS[3], 5).with(false, &[(&[0, 1, 2], 0, 63, 0, 0)], 2);
    let file = whole.write();
    let expected = samples(&file).unwrap();
    let scan = file
        .windows(2)
        .position(|part| part == [0xFF, 0xDA])
        .unwrap();
    let mut files = vec![
        [&file[..2], &[0xFF, 0xFF, 0xFF, 1, 0xFF], &file[2..]].concat(),
        [&file[..scan], &[0xFF, 0xFF], &file[scan..]].concat(),
        replace(&file, &[0xFF, 0xD0], &[0xFF, 0xFF, 0xFF, 0xD0]),
        replace(&file, &[0xFF, 0xC0], &[0xFF, 0xC1]),
        [&file[..], &file].concat(),
        file[..file.len() - 2].to_vec(),
    ];
    // Steps of 16 bits, and comments between the segments.
    let steps: Vec<u8> = (0..64).flat_map(|index| [0, 3 + index / 4]).collect();
    let wide = segment(0xDB, &[&[0x10][..], &steps].concat());
    files.push(
        [
            &file[..2],
            &wide,
            &segment(0xFE, b"\xFF\xD8"),
            &file[2 + 69..],
        ]
        .concat(),
    );
    // The height after the scan.
    let end = [&segment(0xDC, &[0, 24])[..], &[0xFF, 0xD9]].concat();
    let unknown = replace(&file, &[8, 0, 24], &[8, 0, 0]);
    let unknown = replace(&unknown, &[0xFF, 0xD9], &end);
    assert_eq!(read_info(&unknown).unwrap().height, 24);
    files.push(unknown);
    for (index, file) in files.iter().enumerate() {
        assert_eq!(samples(file).as_ref(), Ok(&expected), "{index}");
    }
}

/// The frames of Motion JPEG do not have the standard codes.
#[test]
fn standard_codes() {
    let mut random = Random(5);
    let data = (0..40 * 30 * 3).map(|_| random.below(256) as u8).collect();
    let mut options = EncodeOptions::default();
    options.optimize = false;
    let file = encode_samples(&Samples::new(40, 30, 3, data), &options).unwrap();
    let mut without = vec![0xFF, 0xD8];
    let mut at = 2;
    while file[at + 1] != 0xDA {
        let end = at + 2 + usize::from(u16::from_be_bytes([file[at + 2], file[at + 3]]));
        if file[at + 1] != 0xC4 {
            without.extend(&file[at..end]);
        }
        at = end;
    }
    without.extend(&file[at..]);
    assert!(without.len() < file.len());
    assert_eq!(samples(&without), samples(&file));
}

fn kinds(width: usize, height: usize) -> [Vec<u8>; 4] {
    let file = File::new(width, height, &SAMPLINGS[3], 5);
    let separate: &[Scan] = &[
        (&[2], 0, 63, 0, 0),
        (&[0], 0, 63, 0, 0),
        (&[1], 0, 63, 0, 0),
    ];
    [
        file.write(),
        file.with(false, &file.scans, width.div_ceil(16)).write(),
        file.with(false, separate, 0).write(),
        file.with(true, PROGRESSIVE, 0).write(),
    ]
}

/// The good pixels, or an error that says that the file ends too early.
#[test]
fn truncated_files() {
    // The large ones use threads.
    for (width, height, step) in [(25, 21, 1), (300, 280, 1709)] {
        for file in kinds(width, height) {
            let expected = samples(&file).unwrap();
            for end in (0..file.len())
                .step_by(step)
                .chain(file.len() - 3..file.len())
            {
                match samples(&file[..end]) {
                    Ok(out) => {
                        assert!(end >= file.len() - 3, "{end}");
                        assert_eq!(out, expected);
                    }
                    Err(Error::NotJpeg) => assert!(end < 2),
                    Err(error) => assert_eq!(error, Error::UnexpectedEof, "{end}"),
                }
                // The end marker alone may be missing.
                if end >= file.len() - 2 {
                    assert!(samples(&file[..end]).is_ok());
                }
                _ = read_info(&file[..end]);
                _ = read_metadata(&file[..end]);
            }
        }
    }
}

/// A progressive file with an end marker is one that its writer finished.
#[test]
fn fewer_scans() {
    let whole = File::new(40, 24, &SAMPLINGS[3], 5);
    let best = samples(&whole.write()).unwrap();
    let mut last = u64::MAX;
    for count in [1, 6, 9, 10] {
        let file = whole.with(true, &PROGRESSIVE[..count], 0).write();
        let out = samples(&file).unwrap();
        let pairs = out.data.iter().zip(&best.data);
        let error = pairs.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        assert!(error < last);
        last = error;
        let end = samples(&file[..file.len() - 2]);
        assert_eq!(end.err(), (count < 10).then_some(Error::UnexpectedEof));
    }
    assert_eq!(last, 0);
}

/// Damaged files give the same result on every number of threads, and never a panic.
#[test]
fn damaged_bytes() {
    let mut random = Random(99);
    for (width, height, count) in [(25, 21, 1500), (300, 280, 60)] {
        for file in kinds(width, height) {
            for _ in 0..count {
                let mut damaged = file.clone();
                for _ in 0..=random.below(3) {
                    // Half of them in the headers.
                    let most = if random.below(2) == 0 {
                        500
                    } else {
                        file.len()
                    };
                    let at = random.below(most.min(file.len()) as u32) as usize;
                    damaged[at] = random.below(256) as u8;
                }
                let mut options = Options::new();
                options.max_pixels = 1 << 21;
                options.max_threads = 1;
                let expected = decode_samples_with_options(&damaged, &options);
                options.max_threads = 4;
                assert!(decode_samples_with_options(&damaged, &options) == expected);
                _ = read_metadata(&damaged);
                _ = read_info(&damaged);
            }
        }
    }
}

#[test]
fn limits() {
    for (file, bytes) in kinds(300, 280).iter().zip([1.5, 1.5, 1.5, 4.7]) {
        let mut options = Options::new();
        options.max_pixels = 300 * 280 - 1;
        assert_eq!(
            decode_samples_with_options(file, &options),
            Err(Error::Limits)
        );
        options.max_pixels += 1;
        assert!(decode_samples_with_options(file, &options).is_ok());

        // The least memory that is enough does not depend on the threads.
        let needed = |threads: usize| {
            let (mut low, mut high) = (0, 1 << 30);
            while low < high {
                options.max_alloc = (low + high) / 2;
                options.max_threads = threads;
                match decode_with_options::<u8>(file, &options) {
                    Ok(_) => high = options.max_alloc,
                    Err(error) => {
                        assert_eq!(error, Error::Limits);
                        low = options.max_alloc + 1;
                    }
                }
            }
            low
        };
        let mut needed = needed;
        let least = needed(1);
        assert_eq!(needed(4), least);
        let pixels = 300.0 * 280.0;
        assert!(least as f64 > pixels * f64::max(bytes, 5.5), "{least}");
        assert!(least < 2_500_000, "{least}");
    }
}

/// A header that promises a large image, and nothing after it.
#[test]
fn small_files_do_not_allocate_large_images() {
    let start = Instant::now();
    for progressive in [false, true] {
        let mut file = File::new(8, 8, &[(1, 1); 3], 1);
        file.progressive = progressive;
        (file.width, file.height) = (16000, 16000);
        let scan = segment(0xDA, &[3, 1, 0, 2, 0, 3, 0, 0, 0, 0]);
        let file = [
            &[0xFF, 0xD8],
            &file.header()[..],
            &scan,
            &[0; 1000],
            &[0xFF, 0xD9],
        ]
        .concat();
        assert_eq!(read_info(&file).unwrap().width, 16000);
        for _ in 0..1000 {
            assert_eq!(decode_samples(&file), Err(Error::UnexpectedEof));
        }
    }
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// Scans that say nothing about most blocks.
#[test]
fn many_scans() {
    let file = |side: usize| {
        let mut file = File::new(8, 8, &[(1, 1)], 1);
        file.progressive = true;
        (file.width, file.height) = (side, side);
        let blocks = side.div_ceil(8) * side.div_ceil(8);
        // The average with a code of one bit, and the ends of 2^14 blocks and more.
        let codes = |class: u8, symbol: u8| {
            let mut data = vec![class, 1];
            data.extend([0; 15]);
            data.push(symbol);
            segment(0xC4, &data)
        };
        let mut out = [
            &[0xFF, 0xD8],
            &file.header()[..],
            &codes(0, 0),
            &codes(16, 0xE0),
        ]
        .concat();
        out.extend(segment(0xDA, &[1, 1, 0, 0, 0, 0]));
        out.extend(vec![0; blocks.div_ceil(8)]);
        let mut runs = Bits::default();
        for _ in 0..blocks.div_ceil(32767) {
            runs.put(0x3FFF, 15);
        }
        runs.end();
        for index in 1..64 {
            for low in (0..14).rev() {
                let high = if low == 13 { 0 } else { low + 1 };
                out.extend(segment(0xDA, &[1, 1, 0, index, index, high << 4 | low]));
                out.extend(&runs.out);
            }
        }
        [out, vec![0xFF, 0xD9]].concat()
    };
    // Legal, and quick on a small image.
    let small = samples(&file(64)).unwrap();
    assert!(small.data.iter().all(|&sample| sample == 128));
    let start = Instant::now();
    let large = file(8000);
    assert!(large.len() < 300_000);
    assert_eq!(decode_samples(&large), Err(Error::Limits));
    // 0.5 s when this was written.
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[test]
fn orientation_is_not_applied() {
    let exif = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    let file = File::new(16, 8, &[(1, 1)], 5);
    let turned = file.write_after(&segment(0xE1, exif));
    let info = read_info(&turned).unwrap();
    assert_eq!(
        (info.width, info.height, info.orientation),
        (16, 8, Some(6))
    );
    assert_eq!(read_metadata(&turned).unwrap().orientation, Some(6));
    assert_eq!(samples(&turned), samples(&file.write()));
    assert_eq!(read_info(&file.write()).unwrap().orientation, None);
}
