//! Damaged, hostile and unusual files: errors, never panics, and never more memory than allowed.

mod common;

use std::time::{Duration, Instant};

use common::{
    Random, TYPES, chunk, file, ihdr, random_file, read_all, rows, small, sound, split, wide, zlib,
};
use heifer_png::{
    Animation, Error, Image, Options, decode, decode_with_options, read_info, read_metadata,
};

/// Small files of every kind: types, interlacing, metadata, animation.
fn samples() -> Vec<Vec<u8>> {
    let mut files = vec![
        random_file((9, 5), 1, 0, false),
        random_file((5, 6), 2, 3, true),
        random_file((3, 4), 8, 2, false),
        random_file((5, 5), 16, 6, true),
    ];
    let mut chunks = split(&random_file((4, 3), 8, 3, false));
    chunks.splice(
        1..1,
        [
            chunk(b"gAMA", &45455u32.to_be_bytes()),
            chunk(
                b"cHRM",
                &[31270u32, 32900, 64000, 33000, 30000, 60000, 15000, 6000]
                    .map(u32::to_be_bytes)
                    .concat(),
            ),
            chunk(b"sRGB", &[0]),
            chunk(b"cICP", &[1, 13, 0, 1]),
            chunk(b"iCCP", &[b"profile\0\0", &zlib(&[7; 40])[..]].concat()),
            chunk(b"mDCV", &[1; 24]),
            chunk(b"cLLI", &[1; 8]),
            chunk(b"pHYs", &[0, 0, 11, 19, 0, 0, 11, 19, 1]),
            chunk(b"eXIf", b"II*\0\x08\0\0\0\0\0\0\0\0\0"),
            chunk(b"tEXt", b"Title\0caf\xe9"),
            chunk(b"zTXt", &[b"Author\0\0", &zlib(b"somebody")[..]].concat()),
            chunk(
                b"iTXt",
                &[b"XML:com.adobe.xmp\0\x01\0\0\0", &zlib(b"<x/>")[..]].concat(),
            ),
            chunk(b"iTXt", b"Comment\0\0\0fr\0Commentaire\0\xc3\xa9t\xc3\xa9"),
        ],
    );
    files.push(file(&chunks));
    files.push(animated());
    files
}

fn control(sequence: u32, size: [u32; 4], dispose: u8, blend: u8) -> Vec<u8> {
    let mut data = sequence.to_be_bytes().to_vec();
    data.extend(size.map(u32::to_be_bytes).concat());
    data.extend([0, 1, 0, 10, dispose, blend]);
    chunk(b"fcTL", &data)
}

fn frame(sequence: u32, pixels: &[u8]) -> Vec<u8> {
    let data = [&sequence.to_be_bytes()[..], &zlib(pixels)].concat();
    chunk(b"fdAT", &data)
}

/// Three frames of 4x2 gray and alpha pixels.
fn animated() -> Vec<u8> {
    let rows = |level: u8| [[0, level, 255, level, 9, level, 0, level, 200]; 2].concat();
    file(&[
        ihdr(4, 2, 8, 4, false),
        chunk(b"acTL", &[0, 0, 0, 3, 0, 0, 0, 0]),
        control(0, [4, 2, 0, 0], 1, 0),
        chunk(b"IDAT", &zlib(&rows(10))),
        control(1, [2, 1, 1, 1], 2, 1),
        frame(2, &[0, 90, 128, 80, 255]),
        control(3, [4, 2, 0, 0], 0, 1),
        frame(4, &rows(70)),
        chunk(b"IEND", &[]),
    ])
}

fn frames(data: &[u8]) -> Vec<Image<u8>> {
    let frames = Animation::<u8>::new(data, &small(1)).unwrap().unwrap();
    frames.map(|frame| frame.unwrap().image).collect()
}

/// The checksum of a chunk, written again after its name or its data changed.
fn sign(chunk_bytes: &mut [u8]) {
    let end = chunk_bytes.len() - 4;
    let name = chunk_bytes[4..8].try_into().unwrap();
    let whole = chunk(&name, &chunk_bytes[8..end]);
    chunk_bytes[end..].copy_from_slice(&whole[end..]);
}

#[test]
fn every_truncation() {
    for data in samples() {
        let whole = read_all(&data, &small(1)).unwrap();
        let animation = read_info(&data).unwrap().animation;
        let all = animation.map(|_| frames(&data));
        for length in 0..data.len() {
            let cut = &data[..length];
            if let Ok(image) = read_all(cut, &small(1)) {
                assert_eq!(image, whole, "{length} of {} bytes", data.len());
            }
            if let (Some(all), Ok(Some(frames))) = (&all, Animation::<u8>::new(cut, &small(1))) {
                for (frame, whole) in frames.zip(all) {
                    let Ok(frame) = sound(frame) else { break };
                    assert_eq!(frame.image, *whole, "{length} of {} bytes", data.len());
                }
            }
        }
        // What follows the end is not read.
        let longer = [&data[..], b"more"].concat();
        assert_eq!(read_all(&longer, &small(1)).as_ref(), Ok(&whole));
    }
}

#[test]
fn every_byte_changed_with_a_right_checksum() {
    let mut random = Random(5);
    for data in samples() {
        let chunks = split(&data);
        for (index, chunk) in chunks.iter().enumerate() {
            for at in 0..chunk.len() {
                for change in [1, 0x80, 0xff, random.below(254) as u8 + 1] {
                    let mut chunks = chunks.clone();
                    chunks[index][at] ^= change;
                    if at < chunk.len() - 4 {
                        sign(&mut chunks[index]);
                    }
                    let _ = read_all(&file(&chunks), &small(1));
                }
            }
        }
        let mut bad = data;
        for at in 0..8 {
            bad[at] ^= 1;
            assert_eq!(decode(&bad), Err(Error::NotPng));
            bad[at] ^= 1;
        }
    }
}

#[test]
fn several_bytes_changed() {
    let mut random = Random(6);
    let samples = samples();
    for round in 0..6000 {
        let mut chunks = split(&samples[round % samples.len()]);
        for _ in 0..1 + random.below(4) {
            let chunk = random.below(chunks.len());
            let at = random.below(chunks[chunk].len());
            chunks[chunk][at] = random.next() as u8;
        }
        match random.below(6) {
            0 => {
                let (a, b) = (random.below(chunks.len()), random.below(chunks.len()));
                chunks.swap(a, b);
            }
            1 => {
                let copy = chunks[random.below(chunks.len())].clone();
                chunks.insert(random.below(chunks.len()), copy);
            }
            2 => {
                chunks.remove(random.below(chunks.len()));
            }
            _ => {}
        }
        for chunk in &mut chunks {
            sign(chunk);
        }
        let _ = read_all(&file(&chunks), &small(1 + round % 2));
    }
}

/// The compressed data of the picture, without their container: every wrong bit reaches the
/// filters and the ends of the rows.
#[test]
fn damaged_rows_of_every_type() {
    let mut random = Random(7);
    for (depth, color) in TYPES {
        for interlaced in [false, true] {
            let mut chunks = split(&random_file((21, 13), depth, color, interlaced));
            let at = chunks.len() - 2;
            let (length, starts) = rows(21, 13, common::bits(depth, color), interlaced);
            for round in 0..60 {
                let mut data = random.bytes(length);
                for &start in &starts {
                    data[start] %= 5;
                }
                match round % 4 {
                    0 => data[starts[random.below(starts.len())]] = 5 + random.below(250) as u8,
                    1 => data.truncate(random.below(length)),
                    2 => data.extend(random.bytes(round)),
                    _ => {}
                }
                chunks[at] = chunk(b"IDAT", &zlib(&data));
                let result = read_all(&file(&chunks), &small(1));
                if round % 4 < 2 {
                    result.unwrap_err();
                } else if round % 4 == 3 {
                    result.unwrap();
                }
            }
        }
    }
}

#[test]
fn wrong_checksums() {
    for data in samples() {
        let whole = decode(&data).unwrap();
        let chunks = split(&data);
        for (index, bytes) in chunks.iter().enumerate() {
            let mut chunks = chunks.clone();
            let end = bytes.len() - 1;
            chunks[index][end] ^= 1;
            let bad = file(&chunks);
            match &bytes[4..8] {
                name @ (b"IHDR" | b"PLTE" | b"IDAT") => {
                    let name = name.try_into().unwrap();
                    assert_eq!(decode(&bad), Err(Error::Checksum(name)));
                }
                b"IEND" => {
                    let _ = read_all(&bad, &small(1));
                }
                // Left out, like libpng does: the pixels become opaque.
                b"tRNS" => {
                    let image = decode(&bad).unwrap();
                    assert!(whole.has_alpha && !image.has_alpha);
                    for (pixel, whole) in image.data.chunks(4).zip(whole.data.chunks(4)) {
                        assert_eq!(pixel, [&whole[..3], &[255]].concat());
                    }
                }
                // The pixels do not need the others.
                _ => {
                    assert_eq!(decode(&bad).as_ref(), Ok(&whole));
                    let metadata = read_metadata(&bad).unwrap();
                    let animated = matches!(&bytes[4..8], b"acTL" | b"fcTL" | b"fdAT");
                    assert_eq!(metadata == read_metadata(&data).unwrap(), animated);
                }
            }
        }
    }
}

/// A picture large enough for several threads.
fn large() -> Vec<Vec<u8>> {
    split(&random_file((1100, 700), 8, 2, false))
}

#[test]
fn threads_agree_on_damaged_files() {
    let whole = large();
    let expected = decode_with_options::<u8>(&file(&whole), &Options::new()).unwrap();
    let data = whole[1][8..whole[1].len() - 4].to_vec();
    let mut random = Random(8);
    for round in 0..24 {
        let mut bad = data.clone();
        let at = random.below(bad.len());
        match round % 3 {
            0 => bad[at] ^= 1 << random.below(8),
            1 => bad.truncate(at),
            _ => bad[at..].fill(0),
        }
        let chunks = [whole[0].clone(), chunk(b"IDAT", &bad), chunk(b"IEND", &[])];
        let read = |threads| sound(decode_with_options::<u8>(&file(&chunks), &small(threads)));
        let one = read(1);
        assert!(round % 3 != 1 || one.is_err());
        for threads in [2, 4, 10] {
            let several = read(threads);
            assert_eq!(several.is_ok(), one.is_ok(), "{round}, {threads} threads");
            assert!(several.ok() == one.as_ref().ok().cloned());
        }
    }
    for threads in [1, 2, 4, 10] {
        let image = decode_with_options::<u8>(&file(&whole), &small(threads)).unwrap();
        assert!(image == expected);
    }
}

#[test]
fn a_wrong_filter_in_a_large_file() {
    let (length, starts) = rows(1100, 700, 24, false);
    let mut random = Random(9);
    for bad in [0, 1, 349, 350, 698, 699] {
        let mut data = random.bytes(length);
        for (index, &start) in starts.iter().enumerate() {
            data[start] = if index == bad { 5 } else { index as u8 % 5 };
        }
        let mut chunks = large();
        chunks[1] = chunk(b"IDAT", &zlib(&data));
        for threads in [1, 4] {
            sound(decode_with_options::<u8>(&file(&chunks), &small(threads))).unwrap_err();
        }
    }
}

#[test]
fn sizes() {
    let body = chunk(b"IDAT", &zlib(&[0; 100]));
    let sized = |width, height, depth, color| {
        let header = ihdr(width, height, depth, color, false);
        file(&[header, body.clone(), chunk(b"IEND", &[])])
    };
    for (width, height) in [(0, 1), (1, 0), (0, 0), (1 << 31, 1), (1, u32::MAX)] {
        let data = sized(width, height, 8, 0);
        assert!(matches!(read_info(&data), Err(Error::Corrupt(_))));
        assert!(matches!(decode(&data), Err(Error::Corrupt(_))));
    }
    let most = (1 << 31) - 1;
    for (width, height) in [(most, most), (most, 1), (1, most), (1 << 16, 1 << 16)] {
        for (depth, color) in TYPES {
            if color == 3 {
                continue;
            }
            let data = sized(width, height, depth, color);
            assert_eq!(read_info(&data).unwrap().width, width);
            assert_eq!(decode(&data), Err(Error::Limits));
            // Without a limit of pixels, that of the memory is left.
            let mut options = Options::new();
            options.max_pixels = u64::MAX;
            options.max_alloc = 1 << 30;
            let result = decode_with_options::<u8>(&data, &options);
            assert_eq!(result, Err(Error::Limits));
        }
    }
    // Both limits count, and each is enough to refuse.
    let data = random_file((200, 100), 8, 2, false);
    let mut options = Options::new();
    options.max_pixels = 20_000;
    decode_with_options::<u8>(&data, &options).unwrap();
    options.max_pixels = 19_999;
    let result = decode_with_options::<u8>(&data, &options);
    assert_eq!(result, Err(Error::Limits));
    options.max_pixels = 20_000;
    options.max_alloc = 79_999;
    let result = decode_with_options::<u8>(&data, &options);
    assert_eq!(result, Err(Error::Limits));
}

#[test]
fn an_animation_respects_the_limits() {
    let data = animated();
    let mut options = Options::new();
    options.max_pixels = 7;
    let result = Animation::<u8>::new(&data, &options);
    let refused = match result {
        Ok(frames) => frames.unwrap().next() == Some(Err(Error::Limits)),
        Err(error) => error == Error::Limits,
    };
    assert!(refused);
}

fn quick<T>(limit: u64, job: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = job();
    let time = start.elapsed();
    assert!(time < Duration::from_secs(limit), "{time:?}");
    result
}

#[test]
fn bombs() {
    let bomb = zlib(&vec![b' '; 64 << 20]);
    // More rows than the image has.
    for interlaced in [false, true] {
        let mut chunks = split(&random_file((8, 8), 8, 0, interlaced));
        chunks[1] = chunk(b"IDAT", &zlib(&vec![0; 64 << 20]));
        if let Ok(image) = quick(5, || decode(&file(&chunks))) {
            assert_eq!(image, Image::filled(8, 8, 8, [0, 0, 0, 255]));
        }
    }
    // Metadata: 16 of them would take 1 GiB.
    let mut profile = b"profile\0\0".to_vec();
    profile.extend(&bomb);
    let mut text = b"Comment\0\0".to_vec();
    text.extend(&bomb);
    let mut international = b"Comment\0\x01\0\0\0".to_vec();
    international.extend(&bomb);
    let mut chunks = split(&random_file((8, 8), 8, 0, false));
    for _ in 0..8 {
        chunks.insert(1, chunk(b"iCCP", &profile));
        chunks.insert(1, chunk(b"zTXt", &text));
        chunks.insert(1, chunk(b"iTXt", &international));
    }
    let data = file(&chunks);
    let metadata = quick(20, || read_metadata(&data)).unwrap();
    let texts = metadata.texts.iter().map(|text| text.text.len());
    let total = texts.sum::<usize>() + metadata.icc.map_or(0, |icc| icc.len());
    assert!(total <= 256 << 20, "{total}");
    quick(5, || decode(&data)).unwrap();
    quick(5, || read_info(&data)).unwrap();
}

#[test]
fn data_in_tiny_chunks() {
    for source in [
        random_file((400, 300), 8, 2, false),
        random_file((201, 200), 16, 6, true),
    ] {
        let whole = decode(&source).unwrap();
        let mut chunks = split(&source);
        let end = chunks.pop().unwrap();
        let data = chunks.pop().unwrap();
        for byte in &data[8..data.len() - 4] {
            chunks.push(chunk(b"IDAT", &[*byte]));
        }
        chunks.push(end);
        let data = file(&chunks);
        quick(5, || assert!(decode(&data).as_ref() == Ok(&whole)));
    }
    // Every cut in two, and empty chunks around.
    for source in samples().into_iter().take(5) {
        let whole = decode(&source).unwrap();
        let chunks = split(&source);
        let at = chunks.iter().position(|chunk| &chunk[4..8] == b"IDAT");
        let at = at.unwrap();
        let body = &chunks[at][8..chunks[at].len() - 4];
        for cut in 0..=body.len() {
            let mut chunks = chunks.clone();
            let (first, second) = body.split_at(cut);
            let empty = chunk(b"IDAT", &[]);
            let parts = [
                empty.clone(),
                chunk(b"IDAT", first),
                empty.clone(),
                chunk(b"IDAT", second),
                empty,
            ];
            chunks.splice(at..=at, parts);
            assert_eq!(decode(&file(&chunks)).as_ref(), Ok(&whole));
        }
    }
    // Many chunks that the decoder does not know.
    let mut chunks = split(&random_file((8, 8), 8, 0, false));
    let whole = decode(&file(&chunks)).unwrap();
    let others = vec![chunk(b"teSt", &[]); 200_000];
    chunks.splice(1..1, others);
    let data = file(&chunks);
    quick(5, || assert_eq!(decode(&data).as_ref(), Ok(&whole)));
    quick(5, || read_metadata(&data)).unwrap();
}

#[test]
fn missing_repeated_and_misplaced_chunks() {
    let chunks = split(&random_file((6, 5), 4, 3, false));
    let names: Vec<_> = chunks.iter().map(|chunk| &chunk[4..8]).collect();
    assert_eq!(names, [b"IHDR", b"PLTE", b"tRNS", b"IDAT", b"IEND"]);
    let whole = decode(&file(&chunks)).unwrap();
    let pick = |order: &[usize]| {
        let chunks: Vec<_> = order.iter().map(|&index| chunks[index].clone()).collect();
        read_all(&file(&chunks), &small(1))
    };
    let wrong: [&[usize]; 9] = [
        &[],
        &[0],
        &[1, 2, 3, 4],
        &[1, 0, 2, 3, 4],
        &[0, 2, 3, 4],
        &[0, 1, 2, 4],
        &[0, 3, 1, 2, 4],
        &[3, 0, 1, 2, 4],
        &[4],
    ];
    for order in wrong {
        assert!(pick(order).is_err(), "{order:?}");
    }
    // Without the end, the pixels are all there: both answers are right.
    if let Ok(image) = pick(&[0, 1, 2, 3]) {
        assert_eq!(image, whole);
    }
    // The end comes first: what follows is not a part of the file.
    assert!(pick(&[0, 1, 2, 4, 3]).is_err());
    // Repeated ones cannot give other pixels.
    for order in [[0, 0, 1, 2, 3, 4], [0, 1, 1, 2, 3, 4], [0, 1, 2, 2, 3, 4]] {
        if let Ok(image) = pick(&order) {
            assert_eq!(image, whole, "{order:?}");
        }
    }

    let with = |index: usize, extra: Vec<u8>| {
        let mut chunks = chunks.clone();
        chunks.insert(index, extra);
        read_all(&file(&chunks), &small(1))
    };
    assert_eq!(with(1, chunk(b"teSt", b"any")).as_ref(), Ok(&whole));
    assert_eq!(with(4, chunk(b"teSt", b"any")).as_ref(), Ok(&whole));
    // A decoder cannot leave out a critical chunk that it does not know.
    assert!(with(1, chunk(b"TeSt", b"any")).is_err());
}

#[test]
fn wrong_headers_and_palettes() {
    let end = chunk(b"IEND", &[]);
    let body = chunk(b"IDAT", &zlib(&[0; 6]));
    let palette = chunk(b"PLTE", &[1, 2, 3, 4, 5, 6]);
    for depth in 0..=33 {
        for color in 0..=9 {
            let header = ihdr(2, 2, depth, color, false);
            let length = rows(2, 2, common::bits(depth, color), false).0;
            let body = chunk(b"IDAT", &zlib(&vec![0; length]));
            let mut chunks = vec![header, palette.clone(), body, end.clone()];
            // A palette has no place in a gray file.
            if color != 3 {
                chunks.remove(1);
            }
            let data = file(&chunks);
            let right = TYPES.contains(&(depth, color));
            assert_eq!(read_info(&data).is_ok(), right, "{depth} {color}");
            assert_eq!(read_all(&data, &small(1)).is_ok(), right, "{depth} {color}");
        }
    }
    // Compression, filters, interlacing, then a header that is too short or too long.
    for (at, value) in [(10, 1), (11, 1), (12, 2)] {
        let mut header = ihdr(2, 2, 8, 0, false);
        header[8 + at] = value;
        sign(&mut header);
        let data = file(&[header, body.clone(), end.clone()]);
        assert!(read_info(&data).is_err());
        assert!(read_all(&data, &small(1)).is_err());
    }
    for length in [0, 4, 12, 14] {
        let mut header = ihdr(2, 2, 8, 0, false)[8..21].to_vec();
        header.resize(length, 0);
        let data = file(&[chunk(b"IHDR", &header), body.clone(), end.clone()]);
        assert!(read_info(&data).is_err());
        assert!(read_all(&data, &small(1)).is_err());
    }
    let with = |palette: &[u8]| {
        let header = ihdr(2, 2, 8, 3, false);
        let palette = chunk(b"PLTE", palette);
        let data = file(&[header, palette, body.clone(), end.clone()]);
        read_all(&data, &small(1))
    };
    for length in [0, 1, 2, 4, 767, 769, 771] {
        assert!(with(&vec![9; length]).is_err(), "{length}");
    }
    assert_eq!(
        wide(&with(&[9; 768]).unwrap())[..4],
        [2313, 2313, 2313, 65535]
    );
}
