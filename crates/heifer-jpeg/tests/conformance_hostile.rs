//! Damaged and hostile files: an error, in bounded time, and never a panic.

mod libjpeg_support;

use std::time::{Duration, Instant};

use heifer_jpeg::{
    Error, Options, Samples, decode_samples_with_options, decode_with_options, read_info,
    read_metadata,
};
use libjpeg_support::builder::{
    Bits, EOI, Picture, SOI, dht, dqt, jfif, segment, sof, sos, symbols, tables,
};
use libjpeg_support::{Content, cjpeg, has, picture};

/// Much more than any of these files needs, even with other tests beside.
const TIME: Duration = Duration::from_secs(10);

/// Reads a file in every way. The result must be the same for all.
fn open(name: &str, file: &[u8]) -> Result<Samples, Error> {
    let start = Instant::now();
    let _ = read_metadata(file);
    let info = read_info(file);
    let mut options = Options::new();
    options.max_threads = 1;
    let samples = decode_samples_with_options(file, &options);
    options.max_threads = 3;
    let threaded = decode_samples_with_options(file, &options);
    assert!(threaded == samples, "{name}: the threads change the result");
    let image = decode_with_options::<u8>(file, &options);
    match (&samples, &image) {
        (Ok(samples), Ok(image)) => {
            let info = info.expect(name);
            let size = (info.width, info.height);
            assert_eq!(size, (samples.width, samples.height), "{name}");
            assert_eq!(size, (image.width, image.height), "{name}");
        }
        (Err(samples), Err(image)) => assert_eq!(samples, image, "{name}"),
        _ => panic!("{name}: samples and RGBA do not agree"),
    }
    let time = start.elapsed();
    assert!(time < TIME, "{name}: {time:?} for {} bytes", file.len());
    samples
}

/// The names of the files that open, for one message with all of them.
fn accepted<'a>(files: impl IntoIterator<Item = (&'a str, Vec<u8>)>) -> Vec<String> {
    (files.into_iter())
        .filter(|(name, file)| open(name, file).is_ok())
        .map(|(name, _)| name.to_owned())
        .collect()
}

fn block(x: usize, y: usize) -> [i32; 64] {
    let mut block = [0; 64];
    block[0] = (x * 31 + y * 57) as i32 % 300 - 150;
    (block[1], block[9]) = (x as i32 + 3, -(y as i32) - 2);
    block
}

const YCC: [(u8, u8, u8); 3] = [(1, 2, 1), (2, 1, 1), (3, 1, 1)];

/// A valid file of 40x20 pixels.
fn valid(restart: u16) -> Vec<u8> {
    let mut picture = Picture::new((40, 20), &YCC, |_, x, y| block(x, y));
    picture.head = jfif();
    picture.restart = restart;
    picture.file(&[&[0, 1, 2]])
}

/// What follows the frame for a gray picture of `blocks` blocks: one scan and the end.
fn gray_scan(blocks: usize) -> Vec<u8> {
    let mut bits = Bits::default();
    for _ in 0..blocks {
        bits.block(0, &[0; 64]);
    }
    [sos(&[1], 0, 63, 0), bits.finish(), EOI.to_vec()].concat()
}

#[test]
fn the_plain_files_are_valid() {
    assert!(open("4:2:2", &valid(0)).is_ok());
    assert!(open("restart", &valid(1)).is_ok());
    let gray = sof(0xC0, 24, 16, &[(1, 1, 1)]);
    let file = [&SOI[..], &tables(1), &gray, &gray_scan(6)].concat();
    assert!(open("gray", &file).is_ok());
}

#[test]
fn not_jpeg() {
    for file in [
        &b""[..],
        b"\xFF",
        b"\xD8\xFF",
        b"\x89PNG\r\n\x1a\n",
        b"II*\0",
        &[0; 64],
    ] {
        let result = open("not a JPEG file", file);
        let expected = matches!(result, Err(Error::NotJpeg | Error::UnexpectedEof));
        assert!(expected, "{file:?}: {result:?}");
    }
}

/// Every length of a file. What lacks coefficients is refused, what lacks only EOI is not.
fn truncate(name: &str, file: &[u8]) {
    let whole = open(name, file).expect(name);
    let end = file.len() - 2;
    assert_eq!(file[end..], EOI);
    let mut problems = Vec::new();
    for length in 2..file.len() {
        let result = open(name, &file[..length]);
        let expected = if length < end {
            result == Err(Error::UnexpectedEof)
        } else {
            result.as_ref() == Ok(&whole)
        };
        if !expected {
            let result = result.map(|_| "samples");
            problems.push(format!("{name}, {length} of {end} bytes: {result:?}"));
        }
    }
    problems.truncate(20);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn truncated_files() {
    truncate("one scan", &valid(0));
    truncate("restart", &valid(1));
    let mut picture = Picture::new((40, 20), &YCC, |_, x, y| block(x, y));
    picture.restart = 4;
    truncate("three scans", &picture.file(&[&[0], &[1], &[2]]));
}

#[test]
fn truncated_progressive_files() {
    if !has("cjpeg") {
        return;
    }
    for args in [
        &["-progressive"][..],
        &["-progressive", "-restart", "2B"],
        &["-progressive", "-grayscale"],
    ] {
        let file = cjpeg(args, &picture(35, 27, 3, Content::Photo)).unwrap();
        truncate(&args.join(" "), &file);
    }
}

/// Every byte of small files changed in several ways: anything but a panic, a long time, or a
/// result that depends on the threads.
#[test]
fn damaged_bytes() {
    let mut files = vec![valid(0), valid(1)];
    if has("cjpeg") {
        let source = picture(35, 27, 3, Content::Photo);
        files.push(cjpeg(&["-progressive"], &source).unwrap());
        files.push(cjpeg(&["-progressive", "-restart", "1"], &source).unwrap());
        files.push(cjpeg(&["-optimize", "-sample", "2x2,2x1,1x2"], &source).unwrap());
    }
    for file in files {
        for at in 2..file.len() {
            for change in [0x01, 0x10, 0x80, 0xFF] {
                let mut damaged = file.clone();
                damaged[at] ^= change;
                let _ = open("a changed byte", &damaged);
            }
            let without = [&file[..at], &file[at + 1..]].concat();
            let _ = open("a missing byte", &without);
            let twice = [&file[..at], &file[at - 1..]].concat();
            let _ = open("a repeated byte", &twice);
        }
    }
}

/// Every segment with other lengths than its own. Those of 0 and 1 are never right.
#[test]
fn wrong_lengths() {
    let file = valid(1);
    let mut at = 2;
    loop {
        let length = u16::from_be_bytes([file[at + 2], file[at + 3]]);
        for wrong in [0, 1, 2, 3, length - 1, length + 1, 1000, 65535] {
            let mut file = file.clone();
            file[at + 2..at + 4].copy_from_slice(&wrong.to_be_bytes());
            let result = open("a wrong length", &file);
            let refused = wrong > 1 && wrong <= length + 1 || result.is_err();
            assert!(refused, "{wrong} instead of {length} at {at}");
        }
        if file[at + 1] == 0xDA {
            break;
        }
        at += 2 + usize::from(length);
    }
}

#[test]
fn wrong_frames() {
    let file = |frame: Vec<u8>| [&SOI[..], &tables(1), &frame, &gray_scan(1)].concat();
    let gray = |h, v| file(sof(0xC0, 8, 8, &[(1, h, v)]));
    let raw = |data: &[u8]| file(segment(0xC0, data));
    let one = sof(0xC0, 8, 8, &[(1, 1, 1)]);
    let accepted = accepted([
        ("0 components", raw(&[8, 0, 8, 0, 8, 0])),
        (
            "2 components",
            file(sof(0xC0, 8, 8, &[(1, 1, 1), (2, 1, 1)])),
        ),
        ("5 components", file(sof(0xC0, 8, 8, &[(1, 1, 1); 5]))),
        ("255 components", file(sof(0xC0, 8, 8, &[(1, 1, 1); 255]))),
        ("fewer than it says", raw(&[8, 0, 8, 0, 8, 3, 1, 0x11, 0])),
        (
            "more than it says",
            raw(&[8, 0, 8, 0, 8, 1, 1, 0x11, 0, 2, 0x11, 0]),
        ),
        ("a short frame", raw(&[8, 0, 8])),
        ("sampling 0x1", gray(0, 1)),
        ("sampling 1x0", gray(1, 0)),
        ("sampling 5x1", gray(5, 1)),
        ("sampling 1x5", gray(1, 5)),
        ("sampling 15x15", gray(15, 15)),
        ("quantization table 4", raw(&[8, 0, 8, 0, 8, 1, 1, 0x11, 4])),
        ("no width", file(sof(0xC0, 0, 8, &[(1, 1, 1)]))),
        ("no height", file(sof(0xC0, 8, 0, &[(1, 1, 1)]))),
        ("two frames", file([one.clone(), one].concat())),
        ("no frame", file(Vec::new())),
        ("nothing", [SOI, EOI].concat()),
        ("only tables", [&SOI[..], &tables(1), &EOI].concat()),
        (
            "no scan",
            [&SOI[..], &tables(1), &sof(0xC0, 8, 8, &[(1, 1, 1)]), &EOI].concat(),
        ),
    ]);
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
}

/// 12 blocks in an MCU, or 11, where B.2.3 allows 10.
#[test]
fn too_many_blocks_in_an_mcu() {
    let accepted = accepted([
        ("4x4", {
            let factors = [(1, 4, 4), (2, 1, 1), (3, 1, 1)];
            Picture::new((40, 40), &factors, |_, x, y| block(x, y)).file(&[&[0, 1, 2]])
        }),
        ("3 times 2x2", {
            let factors = [(1, 2, 2), (2, 2, 2), (3, 2, 2)];
            Picture::new((40, 40), &factors, |_, x, y| block(x, y)).file(&[&[0, 1, 2]])
        }),
        ("3x3", {
            let factors = [(1, 3, 3), (2, 1, 1), (3, 1, 1)];
            Picture::new((40, 40), &factors, |_, x, y| block(x, y)).file(&[&[0, 1, 2]])
        }),
    ]);
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
}

#[test]
fn processes_that_are_not_implemented() {
    let file = |marker, precision| {
        let mut frame = sof(marker, 8, 8, &[(1, 1, 1)]);
        frame[4] = precision;
        [&SOI[..], &tables(1), &frame, &gray_scan(1)].concat()
    };
    for (marker, name) in [
        (0xC3, "lossless"),
        (0xC5, "differential sequential"),
        (0xC6, "differential progressive"),
        (0xC7, "differential lossless"),
        (0xC9, "arithmetic"),
        (0xCA, "arithmetic progressive"),
        (0xCB, "arithmetic lossless"),
        (0xCD, "arithmetic differential"),
        (0xCE, "arithmetic differential progressive"),
        (0xCF, "arithmetic differential lossless"),
    ] {
        let result = open(name, &file(marker, 8));
        assert!(
            matches!(result, Err(Error::Unsupported(_))),
            "{name}: {result:?}"
        );
    }
    for marker in [0xC1, 0xC2] {
        for precision in [12, 16] {
            let expected = Err(Error::UnsupportedPrecision(precision));
            assert_eq!(open("precision", &file(marker, precision)), expected);
            let info = read_info(&file(marker, precision)).map(|_| ());
            assert_eq!(info, Err(Error::UnsupportedPrecision(precision)));
        }
    }
}

#[test]
fn wrong_tables() {
    let frame = sof(0xC0, 8, 8, &[(1, 1, 1)]);
    let with = |tables: &[Vec<u8>]| [&SOI[..], &tables.concat(), &frame, &gray_scan(1)].concat();
    // A table with these numbers of codes of each length, after the good ones.
    let codes = |class_and_table: u8, counts: &[(usize, u8)]| {
        let mut data = vec![0; 17];
        data[0] = class_and_table;
        for &(length, count) in counts {
            data[length] = count;
            // Symbols that exist in both classes.
            data.extend((0..count).map(|symbol| symbol % 11));
        }
        with(&[tables(1), segment(0xC4, &data)])
    };
    let accepted = accepted([
        ("no quantization table", with(&[dht(0, 0), dht(1, 0)])),
        (
            "tables of other numbers",
            with(&[dqt(1, 1), dht(0, 1), dht(1, 1)]),
        ),
        (
            "quantization table 4",
            with(&[tables(1), segment(0xDB, &[&[4][..], &[1; 64]].concat())]),
        ),
        (
            "precision 2",
            with(&[tables(1), segment(0xDB, &[&[0x20][..], &[1; 192]].concat())]),
        ),
        (
            "63 steps",
            with(&[tables(1), segment(0xDB, &[&[0][..], &[1; 63]].concat())]),
        ),
        ("3 codes of 1 bit", codes(0, &[(1, 3)])),
        ("5 codes of 2 bits", codes(0, &[(2, 5)])),
        ("codes after a full code", codes(0, &[(1, 2), (16, 1)])),
        (
            "too many codes at the end",
            codes(0x10, &[(1, 1), (8, 200)]),
        ),
        ("300 codes", codes(0x10, &[(9, 150), (10, 150)])),
        ("class 2", codes(0x20, &[(4, 4)])),
        ("Huffman table 4", codes(0x04, &[(4, 4)])),
        ("no symbols", {
            let mut data = vec![0; 17];
            data[8] = 12;
            with(&[tables(1), segment(0xC4, &data)])
        }),
        ("16 bytes", with(&[tables(1), segment(0xC4, &[0; 16])])),
    ]);
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
}

/// A file without Huffman tables, like the frames of Motion JPEG. libjpeg-turbo takes those of annex
/// K.3 for them, which these files were made with: the same, or an error.
#[test]
fn no_huffman_tables() {
    let file = include_bytes!("data/baseline_420.jpg");
    let whole = open("with tables", file).unwrap();
    let mut without = file[..2].to_vec();
    let mut at = 2;
    while file[at + 1] != 0xDA {
        let end = at + 2 + usize::from(u16::from_be_bytes([file[at + 2], file[at + 3]]));
        if file[at + 1] != 0xC4 {
            without.extend(&file[at..end]);
        }
        at = end;
    }
    without.extend(&file[at..]);
    assert!(without.len() < file.len() - 400);
    match open("without tables", &without) {
        Ok(samples) => assert!(samples == whole),
        Err(error) => assert!(matches!(error, Error::Corrupt(_)), "{error}"),
    }
}

/// The headers of scans, for a gray picture and one of three components.
#[test]
fn wrong_scans() {
    let rest = |blocks| {
        let mut bits = Bits::default();
        for _ in 0..blocks {
            bits.block(0, &[0; 64]);
        }
        [bits.finish(), EOI.to_vec()].concat()
    };
    let file = |marker, header: Vec<u8>| {
        let components = [(1, 1, 1), (2, 1, 1), (3, 1, 1)];
        let frame = sof(marker, 8, 8, &components);
        [&SOI[..], &tables(1), &frame, &header, &rest(3)].concat()
    };
    let raw = |data: &[u8]| file(0xC0, segment(0xDA, data));
    let accepted = accepted([
        ("0 components", raw(&[0, 0, 63, 0])),
        ("5 components", file(0xC0, sos(&[1, 2, 3, 1, 2], 0, 63, 0))),
        ("unknown component", file(0xC0, sos(&[1, 2, 9], 0, 63, 0))),
        ("a component twice", file(0xC0, sos(&[1, 2, 2], 0, 63, 0))),
        ("a short header", raw(&[3, 1, 0, 2, 0])),
        ("a long header", raw(&[1, 1, 0, 2, 0, 3, 0, 0, 63, 0])),
        (
            "Huffman table 4",
            raw(&[3, 1, 0x40, 2, 0, 3, 0x04, 0, 63, 0]),
        ),
        ("Huffman table 15", raw(&[3, 1, 0xFF, 2, 0, 3, 0, 0, 63, 0])),
        ("progressive to 64", file(0xC2, sos(&[1], 1, 64, 0))),
        ("progressive from 64", file(0xC2, sos(&[1], 64, 64, 0))),
        ("progressive backwards", file(0xC2, sos(&[1], 9, 5, 0))),
        ("progressive DC and AC", file(0xC2, sos(&[1], 0, 5, 0))),
        (
            "progressive AC of 3 components",
            file(0xC2, sos(&[1, 2, 3], 1, 5, 0)),
        ),
        ("progressive bit 14", file(0xC2, sos(&[1, 2, 3], 0, 0, 14))),
        (
            "progressive by 2 bits",
            file(0xC2, sos(&[1, 2, 3], 0, 0, 0x20)),
        ),
        (
            "progressive backwards in bits",
            file(0xC2, sos(&[1, 2, 3], 0, 0, 0x12)),
        ),
    ]);
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
}

#[test]
fn wrong_restart_markers() {
    let file = valid(1);
    let markers: Vec<usize> = (file.windows(2).enumerate())
        .filter(|(_, pair)| pair[0] == 0xFF && (0xD0..=0xD7).contains(&pair[1]))
        .map(|(at, _)| at)
        .collect();
    // 3 by 3 MCUs.
    assert_eq!(markers.len(), 8);
    let edit = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut file = file.clone();
        change(&mut file);
        file
    };
    let interval = file.windows(2).position(|pair| pair == [0xFF, 0xDD]);
    let interval = interval.unwrap();
    let accepted = accepted([
        ("another number", edit(&|file| file[markers[0] + 1] = 0xD1)),
        (
            "a missing one",
            edit(&|file| drop(file.drain(markers[2]..markers[2] + 2))),
        ),
        (
            "an interval missing",
            edit(&|file| drop(file.drain(markers[2]..markers[3]))),
        ),
        (
            "one twice",
            edit(&|file| drop(file.splice(markers[2]..markers[2], [0xFF, 0xD2]))),
        ),
        (
            "without an interval",
            edit(&|file| drop(file.drain(interval..interval + 6))),
        ),
        ("another interval", edit(&|file| file[interval + 5] = 2)),
        (
            "an interval of 1 byte",
            edit(&|file| drop(file.splice(interval..interval + 6, [0xFF, 0xDD, 0, 3, 1]))),
        ),
    ]);
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
}

/// Codes that lead out of a block, or to values that no picture has.
#[test]
fn wrong_coefficients() {
    let file = |marker, header: Vec<u8>, bits: Bits, blocks: u16| {
        let frame = sof(marker, 8 * blocks, 8, &[(1, 1, 1)]);
        let data = bits.finish();
        [&SOI[..], &tables(255), &frame, &header, &data, &EOI].concat()
    };
    let with = |put: &dyn Fn(&mut Bits)| {
        let mut bits = Bits::default();
        put(&mut bits);
        file(0xC0, sos(&[1], 0, 63, 0), bits, 1)
    };
    let accepted = accepted([
        (
            "a coefficient after the block",
            with(&|bits| {
                bits.symbol(0, 0);
                for _ in 0..5 {
                    bits.symbol(1, 0xF1);
                    bits.put(1, 1);
                }
            }),
        ),
        (
            "a code that is none",
            with(&|bits| {
                bits.symbol(0, 0);
                bits.put(0xFE, 8);
                bits.symbol(1, 0);
            }),
        ),
        ("an empty scan", with(&|_| {})),
    ]);
    assert!(accepted.is_empty(), "accepted: {accepted:?}");

    // The sum of the differences grows without limit: any result but a panic.
    let mut bits = Bits::default();
    for _ in 0..8000 {
        bits.symbol(0, 11);
        bits.put(2047, 11);
        bits.symbol(1, 0x0A);
        bits.put(1023, 10);
        bits.symbol(1, 0);
    }
    let _ = open("growing DC", &file(0xC0, sos(&[1], 0, 63, 0), bits, 8000));

    // A run of empty blocks longer than the picture, and refinements of nothing.
    for (name, header) in [
        ("a long run", sos(&[1], 1, 63, 0)),
        ("a refinement first", sos(&[1], 1, 63, 0x10)),
    ] {
        let mut bits = Bits::default();
        bits.symbol(1, 0xE0);
        bits.put(0x3FFF, 14);
        let _ = open(name, &file(0xC2, header, bits, 3));
    }
}

/// Sizes of gigabytes in files of a few hundred bytes: refused by the limits, or at once by the
/// lack of data.
#[test]
fn huge_sizes() {
    for marker in [0xC0, 0xC2] {
        for components in [&[(1, 1, 1)][..], &YCC, &[(1, 1, 1), (2, 4, 1), (3, 1, 4)]] {
            for (width, height, limits) in [
                (65535, 65535, true),
                (65535, 4100, true),
                (16384, 16384, false),
                (65535, 1000, false),
            ] {
                let ids: Vec<_> = components.iter().map(|c| c.0).collect();
                let header = if marker == 0xC0 {
                    sos(&ids, 0, 63, 0)
                } else {
                    sos(&ids, 0, 0, 0)
                };
                let frame = sof(marker, width, height, components);
                let file = [&SOI[..], &tables(1), &frame, &header, &[0; 20], &EOI].concat();
                let result = open("a huge size", &file);
                let expected = matches!(result, Err(Error::Limits)) || !limits && result.is_err();
                assert!(expected, "{marker:02X} {width}x{height}: {result:?}");
            }
        }
    }
}

/// The limits of pixels, to the last one.
#[test]
fn limit_of_pixels() {
    let file = valid(0);
    let mut options = Options::new();
    options.max_pixels = 40 * 20;
    assert!(decode_samples_with_options(&file, &options).is_ok());
    options.max_pixels -= 1;
    let result = decode_samples_with_options(&file, &options);
    assert_eq!(result, Err(Error::Limits));
    let mut options = Options::new();
    // Less than the samples alone.
    options.max_alloc = 40 * 20 * 3 - 1;
    let result = decode_samples_with_options(&file, &options);
    assert_eq!(result, Err(Error::Limits));
}

/// Scans of a few bytes over a picture of 16 million pixels, again and again.
#[test]
fn very_many_scans() {
    let side = 4096;
    let blocks: u32 = (side / 8) * (side / 8);
    let empty = |bits: &mut Bits| {
        // Runs of 32767 empty blocks.
        let mut left = blocks;
        while left > 0 {
            let run = left.min(32767);
            let size = run.ilog2();
            bits.symbol(1, (size as u8) << 4);
            bits.put(run - (1 << size), size);
            left -= run;
        }
    };
    let mut start = [
        &SOI[..],
        &tables(1),
        &sof(0xC2, side as u16, side as u16, &[(1, 1, 1)]),
        &sos(&[1], 0, 0, 0),
    ]
    .concat();
    let mut dc = Bits::default();
    // Codes of the size 0.
    assert_eq!(symbols(0)[0], 0);
    (0..blocks).for_each(|_| dc.symbol(0, 0));
    start.extend(dc.finish());
    // The same band again, or each time one more bit of one.
    for (name, bits) in [("first scans", [0, 0]), ("refinements", [1, 0x10])] {
        let mut file = start.clone();
        for number in 0..20_000 {
            let bits = bits[number.min(1)];
            file.extend(sos(&[1], 1, 63, bits));
            let mut data = Bits::default();
            empty(&mut data);
            file.extend(data.finish());
        }
        file.extend(EOI);
        let _ = open(name, &file);
    }
}

/// Thousands of segments, which must not be read again and again.
#[test]
fn very_many_segments() {
    let file = valid(0);
    for (name, extra) in [
        ("comments", segment(0xFE, b"")),
        ("tables", tables(1)),
        ("EXIF", segment(0xE1, b"Exif\0\0II*\0\x08\0\0\0\0\0")),
        ("ICC", segment(0xE2, b"ICC_PROFILE\0\x01\xFFx")),
        ("ICC 0 of 0", segment(0xE2, b"ICC_PROFILE\0\0\0x")),
        (
            "IPTC",
            segment(0xED, b"Photoshop 3.0\x008BIM\x04\x04\0\0\0\0\0\x01x\0"),
        ),
        (
            "extended XMP",
            segment(
                0xE1,
                &[
                    &b"http://ns.adobe.com/xmp/extension/\0"[..],
                    b"0123456789ABCDEF0123456789ABCDEF\xFF\xFF\xFF\xFF\0\0\0\0x",
                ]
                .concat(),
            ),
        ),
    ] {
        let count = 4_000_000 / extra.len();
        let extra = extra.repeat(count);
        let many = [&file[..2], &extra, &file[2..]].concat();
        // Fill bytes and tables are allowed in any number.
        assert!(open(name, &many).is_ok(), "{name}");
    }
    let filled = [&file[..2], &vec![0xFF; 4_000_000], &file[2..]].concat();
    assert!(open("fill bytes", &filled).is_ok());
}
