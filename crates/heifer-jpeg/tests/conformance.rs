//! Every file of the encoder against the rules of T.81, with the reader of
//! `libjpeg_support/strict.rs`, and files that use what the standard allows but encoders do not.

mod libjpeg_support;

use heifer_jpeg::{
    ChromaSampling, EncodeOptions, Samples, decode_samples, encode_samples, read_info,
};
use libjpeg_support::builder::{Picture, dht, dqt, jfif, segment};
use libjpeg_support::{CONTENTS, Content, check_all, cjpeg, has, picture, strict};

const SAMPLINGS: [ChromaSampling; 3] = [
    ChromaSampling::Yuv420,
    ChromaSampling::Yuv422,
    ChromaSampling::Yuv444,
];

/// The three ways to write a file, as (progressive, optimize).
const MODES: [(bool, bool); 3] = [(false, false), (false, true), (true, true)];

/// Encodes with one thread and with several, and reads the file.
fn encode(
    source: &Samples,
    quality: u8,
    sampling: ChromaSampling,
    (progressive, optimize): (bool, bool),
) -> Result<strict::File, String> {
    let mut options = EncodeOptions::default();
    options.quality = quality;
    options.sampling = sampling;
    options.progressive = progressive;
    options.optimize = optimize;
    options.max_threads = 1;
    let file = encode_samples(source, &options).map_err(|error| format!("error: {error}"))?;
    options.max_threads = 4;
    if encode_samples(source, &options).as_ref() != Ok(&file) {
        return Err("the file depends on the threads".into());
    }
    let read = strict::read(&file)?;
    // What the options ask for.
    let frame = if progressive { 0xC2 } else { 0xC0 };
    let factors: Vec<_> = read.components.iter().map(|c| (c.h, c.v)).collect();
    let expected = match (source.channels, sampling) {
        // One component has the same blocks for all factors.
        (1, _) => vec![factors[0]],
        (_, ChromaSampling::Yuv420) => vec![(2, 2), (1, 1), (1, 1)],
        (_, ChromaSampling::Yuv422) => vec![(2, 1), (1, 1), (1, 1)],
        _ => vec![(1, 1); 3],
    };
    let size = (read.width as u32, read.height as u32);
    if read.frame != frame || factors != expected || size != (source.width, source.height) {
        return Err(format!("frame {:02X}, {factors:?}, {size:?}", read.frame));
    }
    // Decoders take a file without JFIF and Adobe for YCbCr by its identifiers only.
    if !(read.segments.first()).is_some_and(|(_, data)| data.starts_with(b"JFIF\0")) {
        return Err("no JFIF segment".into());
    }
    Ok(read)
}

#[test]
fn every_quality() {
    let mut cases = Vec::new();
    for quality in 1..=100 {
        for sampling in SAMPLINGS {
            for mode in MODES {
                cases.push((quality, 3, sampling, mode));
            }
        }
        cases.extend(MODES.map(|mode| (quality, 1, SAMPLINGS[0], mode)));
    }
    check_all(&cases, |&(quality, channels, sampling, mode)| {
        for content in CONTENTS {
            let source = picture(35, 23, channels, content);
            encode(&source, quality, sampling, mode).map_err(|problem| {
                format!("{quality} {channels} {sampling:?} {mode:?} {content:?}: {problem}")
            })?;
        }
        Ok(())
    });
}

/// Quality 0 and those over 100 are no qualities, but must give a valid file or an error.
#[test]
fn qualities_out_of_range() {
    let source = picture(20, 20, 3, Content::Photo);
    for quality in [0, 101, 255] {
        for progressive in [false, true] {
            let mut options = EncodeOptions::default();
            options.quality = quality;
            options.progressive = progressive;
            if let Ok(file) = encode_samples(&source, &options) {
                assert_eq!(strict::read(&file).map(|_| ()), Ok(()), "{quality}");
            }
        }
    }
}

#[test]
fn every_size() {
    let mut cases = Vec::new();
    for width in 1..=34 {
        for height in [1, 2, 7, 8, 9, 15, 16, 17, 24, 33] {
            for size in [(width, height), (height, width)] {
                cases.push(size);
            }
        }
    }
    cases.extend([(1, 3000), (3000, 1), (517, 389)]);
    check_all(&cases, |&(width, height)| {
        for channels in [1, 3] {
            let content = CONTENTS[(width + height) as usize % 3];
            let source = picture(width, height, channels, content);
            for sampling in SAMPLINGS {
                for mode in MODES {
                    encode(&source, 85, sampling, mode).map_err(|problem| {
                        format!("{width}x{height} {channels} {sampling:?} {mode:?}: {problem}")
                    })?;
                }
            }
        }
        Ok(())
    });
}

/// Runs of more empty blocks than the 32767 of one code (G.1.2.2).
#[test]
fn long_runs_of_empty_blocks() {
    for (width, height) in [(65535, 40), (2100, 1400)] {
        let mut source = picture(width, height, 1, Content::Flat);
        for corner in [false, true] {
            if corner {
                // A coefficient at the end, after the runs.
                *source.data.last_mut().unwrap() = 0;
            }
            encode(&source, 75, ChromaSampling::Yuv420, (true, true)).unwrap();
        }
    }
}

/// The best code for these pictures has lengths over 16 bits, which B.2.4.2 does not have: the
/// numbers of each coefficient grow like those of Fibonacci.
#[test]
fn huffman_codes_are_limited_to_16_bits() {
    // The steps of the encoder at this quality.
    let gray = picture(8, 8, 1, Content::Flat);
    for mode in MODES {
        let mut read = encode(&gray, 50, ChromaSampling::Yuv420, mode).unwrap();
        let mut component = read.components.remove(0);
        let mut blocks = Vec::new();
        let (mut count, mut next) = (1, 1);
        for symbol in 0..22 {
            let mut block = [0; 64];
            // A run of zeros, then a value of 1, 2 or 3 bits.
            block[1 + symbol / 2] = [1, 2][symbol % 2];
            blocks.extend(vec![block; count]);
            (count, next) = (next, count + next);
        }
        let side = blocks.len().isqrt();
        blocks.truncate(side * side);
        (component.across, component.down) = (side, side);
        (component.width, component.height) = (side * 8, side * 8);
        component.blocks = blocks;
        let data = (strict::samples(&component).iter())
            .map(|value| value.round() as u8)
            .collect();
        let size = side as u32 * 8;
        let source = Samples::new(size, size, 1, data);
        let read = encode(&source, 50, ChromaSampling::Yuv420, mode).unwrap();
        // The coefficients came out as they were made, so the counts are those meant.
        assert!(read.components[0].blocks == component.blocks);
    }
}

/// The reader itself: it accepts the files of `cjpeg`, and finds what `cjpeg` says.
#[test]
fn the_reader_accepts_cjpeg() {
    if !has("cjpeg") {
        return;
    }
    for sampling in ["1x1", "2x2", "2x2,2x1,1x2", "4x1"] {
        for mode in ["-optimize", "-progressive", "-restart 1B", "-restart 1"] {
            for content in CONTENTS {
                let args = format!("-quality 90 -sample {sampling} {mode}");
                let args: Vec<_> = args.split(' ').collect();
                let file = cjpeg(&args, &picture(43, 35, 3, content)).unwrap();
                let read = strict::read(&file);
                assert_eq!(read.map(|_| ()), Ok(()), "{sampling} {mode} {content:?}");
            }
        }
    }
}

/// The reader itself: a change of any bit of a file of ours must be found, unless it only changes
/// a value: a pixel, a step or a size.
#[test]
fn the_reader_refuses_damaged_files() {
    let factors = [(1, 2, 1), (2, 1, 1), (3, 1, 1)];
    let mut picture = Picture::new((30, 20), &factors, |_, x, y| {
        let mut block = [0; 64];
        (block[0], block[5]) = (x as i32 * 9 - 20, y as i32 + 1);
        block
    });
    picture.head = jfif();
    picture.restart = 2;
    let file = picture.file(&[&[0, 1, 2]]);
    assert_eq!(strict::read(&file).map(|_| ()), Ok(()));
    let at = |marker: u8| {
        let position = file.windows(2).position(|pair| pair == [0xFF, marker]);
        position.unwrap()
    };
    let (frame, scan) = (at(0xC0), at(0xDA));
    let damages: [(&str, usize, u8); 13] = [
        ("SOI", 1, 0xD9),
        ("length", at(0xDB) + 3, 66),
        ("precision", frame + 4, 12),
        ("sampling 0", frame + 11, 0x20),
        ("sampling 5", frame + 11, 0x51),
        ("unknown quantization table", frame + 12, 1),
        ("two identifiers", frame + 13, 1),
        ("unknown Huffman table", scan + 6, 0x10),
        ("band", scan + 12, 62),
        ("bits", scan + 13, 1),
        ("restart marker", at(0xD0) + 1, 0xD1),
        ("padding", at(0xD0) - 1, 0),
        ("a code of ones", at(0xC4) + 5, 2),
    ];
    for (name, position, value) in damages {
        let mut damaged = file.clone();
        assert_ne!(damaged[position], value, "{name}");
        damaged[position] = value;
        assert!(strict::read(&damaged).is_err(), "{name}");
    }
    assert!(strict::read(&[&file[..], &[0]].concat()).is_err());
    assert!(strict::read(&file[..file.len() - 2]).is_err());
}

/// A picture with all three components, and its samples as our decoder gives them for the plainest
/// file.
fn plain() -> (Picture, Samples) {
    let factors = [(1, 2, 2), (2, 1, 1), (3, 1, 1)];
    let mut picture = Picture::new((61, 43), &factors, |component, x, y| {
        let mut block = [0; 64];
        block[0] = (x * 40 + y * 30 + component * 100) as i32 % 500 - 250;
        (block[1], block[2]) = (60 - y as i32 * 9, x as i32 * 5);
        block[40] = 20;
        block
    });
    picture.head = jfif();
    let samples = decode_samples(&picture.file(&[&[0, 1, 2]])).unwrap();
    (picture, samples)
}

/// Where each marker segment starts, up to the first scan.
fn segments(file: &[u8]) -> Vec<usize> {
    let mut starts = vec![2];
    while file[starts[starts.len() - 1] + 1] != 0xDA {
        let at = starts[starts.len() - 1];
        let length = usize::from(file[at + 2]) << 8 | usize::from(file[at + 3]);
        starts.push(at + 2 + length);
    }
    starts
}

#[test]
fn unusual_but_valid_files() {
    let (mut picture, expected) = plain();
    let file = picture.file(&[&[0, 1, 2]]);
    let starts = segments(&file);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();

    // B.1.1.2: any number of 0xFF before a marker, here every one of them.
    let end = file.len() - 2;
    let mut filled = file[..end].to_vec();
    filled.extend([0xFF; 5]);
    filled.extend(&file[end..]);
    for &start in starts.iter().rev() {
        filled.splice(start..start, [0xFF; 3]);
    }
    files.push(("fill bytes".into(), filled));

    // B.2.4: segments in any order and number.
    for &start in &starts[1..] {
        for (name, extra) in [
            ("comment", segment(0xFE, b"a comment")),
            ("empty comment", segment(0xFE, b"")),
            ("largest segment", segment(0xEF, &[0xFF; 65533])),
            ("restart interval of 0", segment(0xDD, &[0, 0])),
            ("another table", [dqt(3, 200), dht(0, 3)].concat()),
        ] {
            let mut file = file.clone();
            file.splice(start..start, extra);
            files.push((format!("{name} at {start}"), file));
        }
    }
    // The last one counts.
    let mut twice = file.clone();
    twice.splice(starts[1]..starts[1], dqt(0, 77));
    files.push(("a table replaced".into(), twice));

    files.push(("bytes after EOI".into(), [&file[..], b"\0junk"].concat()));
    files.push(("two images".into(), [&file[..], &file].concat()));
    files.push(("no EOI".into(), file[..end].to_vec()));
    let extended = file.clone();
    let mut extended = extended;
    let frame = file.windows(2).position(|pair| pair == [0xFF, 0xC0]);
    extended[frame.unwrap() + 1] = 0xC1;
    files.push(("extended sequential".into(), extended));

    for scans in [
        &[&[0usize][..], &[1], &[2]][..],
        &[&[2], &[0, 1]],
        &[&[1, 2], &[0]],
    ] {
        for restart in [0, 1, 3, 65535] {
            picture.restart = restart;
            files.push((format!("{scans:?}, {restart}"), picture.file(scans)));
        }
    }
    for restart in [1, 2, 7, 12, 65535] {
        picture.restart = restart;
        files.push((format!("restart {restart}"), picture.file(&[&[0, 1, 2]])));
    }

    let mut problems = Vec::new();
    for (name, file) in &files {
        match decode_samples(file) {
            Ok(samples) if samples == expected => {}
            Ok(_) => problems.push(format!("{name}: other samples")),
            Err(error) => problems.push(format!("{name}: {error}")),
        }
        if let Err(error) = read_info(file) {
            problems.push(format!("{name}: read_info: {error}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// B.2.5: a height of 0 in the frame, and the number of lines after the first scan. libjpeg does
/// not read it, so an error is fine, but no other size.
#[test]
fn number_of_lines_after_the_scan() {
    let (picture, expected) = plain();
    let mut file = picture.file(&[&[0, 1, 2]]);
    let frame = file.windows(2).position(|pair| pair == [0xFF, 0xC0]);
    let height = frame.unwrap() + 5;
    let end = file.len() - 2;
    file.splice(end..end, segment(0xDC, &[0, 43]));
    file[height + 1] = 0;
    if let Ok(samples) = decode_samples(&file) {
        assert!(samples == expected);
    }
}

/// Factors that do not divide the largest one, which libjpeg refuses. With flat chroma, the colours
/// do not depend on the interpolation.
#[test]
fn fractional_sampling() {
    let luma = |x: usize, y: usize| {
        let mut block = [0; 64];
        (block[0], block[1]) = ((x * 50 + y * 70) as i32 % 700 - 350, 90);
        block
    };
    let flat = |value| {
        let mut block = [0; 64];
        block[0] = value;
        block
    };
    let make = |factors: [(u8, u8, u8); 3]| {
        let mut picture = Picture::new((50, 45), &factors, |component, x, y| match component {
            0 => luma(x, y),
            1 => flat(160),
            _ => flat(-240),
        });
        picture.head = jfif();
        picture.file(&[&[0, 1, 2]])
    };
    let mut problems = Vec::new();
    for (h, v, h2, v2) in [
        (3, 1, 2, 1),
        (1, 3, 1, 2),
        (4, 1, 3, 1),
        (3, 2, 2, 1),
        (2, 3, 1, 2),
    ] {
        // Luma at full size, so the same as with chroma that divides it.
        let expected = decode_samples(&make([(1, h, v), (2, 1, 1), (3, 1, 1)]));
        let file = make([(1, h, v), (2, h2, v2), (3, 1, 1)]);
        match (decode_samples(&file), expected) {
            (Ok(samples), Ok(expected)) if samples == expected => {}
            (Err(error), _) | (_, Err(error)) => {
                problems.push(format!("{h}x{v} and {h2}x{v2}: {error}"));
            }
            _ => problems.push(format!("{h}x{v} and {h2}x{v2}: other samples")),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
