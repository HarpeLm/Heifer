//! PNG decoding of arbitrary bytes and encoding of arbitrary small images: must never panic, every
//! API must agree on the file, and every encoded file must decode back to its pixels.
#![no_main]
use std::time::Duration;

use heifer_png::{
    Animation, EncodeOptions, Frame, Image, Options, SampleData, Samples, Speed,
    decode_samples_with_options, decode_with_options, encode, encode_animation, encode_samples,
    read_info, read_metadata,
};
use libfuzzer_sys::fuzz_target;

/// Small budgets keep a small input from claiming gigabytes.
const OPTIONS: Options = Options {
    max_pixels: 1 << 16,
    max_alloc: 4 * 1024 * 1024,
    max_threads: 1,
};

/// The CRC-32 of the specification, bit by bit.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

/// The file with the right signature and checksums, which chance does not find.
fn repair(data: &[u8]) -> Vec<u8> {
    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut rest = data.get(8..).unwrap_or(&[]);
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let end = (u32::from_be_bytes(*length) as usize).saturating_add(4);
        let Some((chunk, after)) = after.split_at_checked(end) else {
            break;
        };
        file.extend(length);
        file.extend(chunk);
        file.extend(crc32(chunk).to_be_bytes());
        rest = after.get(4..).unwrap_or(&[]);
    }
    file.extend(rest);
    file
}

/// The colours of a frame, opaque if it has no alpha.
fn shown(frame: &Frame) -> Vec<u8> {
    let mut data = frame.image.data.clone();
    if !frame.image.has_alpha {
        data.iter_mut()
            .skip(3)
            .step_by(4)
            .for_each(|alpha| *alpha = 255);
    }
    data
}

fn decode_case(data: &[u8]) {
    let info = read_info(data);
    let image = decode_with_options::<u16>(data, &OPTIONS);
    let rgba = decode_with_options::<u8>(data, &OPTIONS);
    let samples = decode_samples_with_options(data, &OPTIONS);
    let threaded = Options {
        max_threads: 2,
        ..OPTIONS
    };
    if let Ok(image) = &image {
        let info = info.expect("a file that decodes has a description");
        assert_eq!((info.width, info.height), (image.width, image.height));
        assert_eq!(info.bit_depth.max(8), image.bit_depth);
        assert_eq!(info.has_alpha, image.has_alpha);
        let other = decode_with_options(data, &threaded).as_ref() == Ok(image);
        assert!(other, "the pixels depend on the threads");
        // They need less memory.
        let rgba = rgba.expect("8-bit samples decode too");
        assert_eq!(rgba.data, image.to_rgba8(), "8-bit conversion differs");
        let samples = samples.expect("samples decode too");
        assert_eq!(expand(&samples), image.data, "samples and RGBA disagree");
    }
    if let Ok(metadata) = read_metadata(data) {
        // Written once, the metadata no longer change.
        let mut options = EncodeOptions::default();
        options.metadata = metadata;
        let pixel = Image::new(1, 1, 8, false, vec![0u8; 4]);
        if let Ok(file) = encode(&pixel, &options) {
            options.metadata = read_metadata(&file).expect("metadata that were written");
            assert_eq!(encode(&pixel, &options), Ok(file), "the metadata changed");
        }
    }
    let frames = |options| Animation::<u8>::new(data, options);
    if let Ok(Some(animation)) = frames(&OPTIONS) {
        let other = frames(&threaded).ok().flatten().expect("the same file");
        // Small files may have many frames.
        for (frame, other) in animation.zip(other).take(20) {
            assert!(frame == other, "the frames depend on the threads");
        }
    }
}

/// The samples of an image as RGBA.
fn expand(samples: &Samples) -> Vec<u16> {
    let (data, opaque): (Vec<u16>, _) = match &samples.data {
        SampleData::U8(data) => (data.iter().map(|&value| value.into()).collect(), 255),
        SampleData::U16(data) => (data.clone(), 65535),
        _ => unreachable!("no other type of samples"),
    };
    data.chunks_exact(samples.channels.into())
        .flat_map(|pixel| match *pixel {
            [gray] => [gray, gray, gray, opaque],
            [gray, alpha] => [gray, gray, gray, alpha],
            [r, g, b] => [r, g, b, opaque],
            [r, g, b, a] => [r, g, b, a],
            _ => unreachable!("1 to 4 channels"),
        })
        .collect()
}

/// Images of 1 to 4 channels, with few or many colours, then the frames of an animation.
fn encode_case(data: &[u8]) {
    let [w, h, flags, step, pixels @ ..] = data else {
        return;
    };
    if pixels.is_empty() {
        return;
    }
    let (width, height) = (u32::from(w % 40) + 1, u32::from(h % 40) + 1);
    let channels = (flags & 3) + 1;
    let speeds = [Speed::Fastest, Speed::Fast, Speed::Medium, Speed::Slow];
    let mut options = EncodeOptions::default();
    options.speed = speeds[usize::from(flags >> 2 & 3)];
    options.max_threads = 1;
    let mut threaded = options.clone();
    threaded.max_threads = 2;

    let count = (width * height) as usize * usize::from(channels);
    // Repeats of the input, or runs of each of its bytes.
    let run = usize::from(step >> 4) + 1;
    let sample = |index: usize| pixels[index / run % pixels.len()];
    let samples = if flags & 16 == 0 {
        SampleData::U8((0..count).map(sample).collect())
    } else {
        // Often two equal bytes, as in 8-bit images stored on 16 bits.
        let low = |index: usize| {
            if step & 1 == 0 {
                sample(index)
            } else {
                sample(index + 1)
            }
        };
        let wide = |index| u16::from_be_bytes([sample(index), low(index)]);
        SampleData::U16((0..count).map(wide).collect())
    };
    let image = Samples::new(width, height, channels, samples);
    let file = encode_samples(&image, &options).expect("valid samples must encode");
    let other = encode_samples(&image, &threaded).as_ref() == Ok(&file);
    assert!(other, "the file depends on the threads");
    let decoded = decode_with_options::<u16>(&file, &OPTIONS).expect("encoded file decodes");
    let mut expected = expand(&image);
    if matches!(image.data, SampleData::U16(_)) && decoded.bit_depth == 8 {
        // Only without loss.
        assert!(expected.iter().all(|value| value % 257 == 0));
        expected = expected.iter().map(|value| value >> 8).collect();
    }
    assert!(decoded.data == expected, "round trip differs");

    // Frames that differ from the one before by a rectangle.
    let mut canvas: Vec<u8> = (0..(width * height) as usize * 4).map(sample).collect();
    let mut frames = Vec::new();
    for part in pixels.chunks(6).take(4) {
        let at = |index: usize| part.get(index).copied().map_or(0, usize::from);
        let (x, y) = (at(0) % width as usize, at(1) % height as usize);
        let rows = canvas.chunks_exact_mut(width as usize * 4).skip(y);
        for row in rows.take(at(2) % 16) {
            for pixel in row.chunks_exact_mut(4).skip(x).take(at(3) % 16) {
                pixel.copy_from_slice(&[part[0], at(4) as u8, 7, at(5) as u8]);
            }
        }
        frames.push(Frame {
            image: Image::new(width, height, 8, flags & 32 == 0, canvas.clone()),
            delay: Duration::from_millis(at(1) as u64),
        });
    }
    let file = encode_animation(&frames, &options).expect("valid frames must encode");
    let other = encode_animation(&frames, &threaded).as_ref() == Ok(&file);
    assert!(other, "the file depends on the threads");
    let Some(animation) = Animation::<u8>::new(&file, &OPTIONS).expect("encoded file opens") else {
        // One frame may be a still image.
        assert_eq!(frames.len(), 1);
        return;
    };
    let decoded: Vec<Frame> = animation
        .map(|frame| frame.expect("encoded frame decodes"))
        .collect();
    let [(decoded, lasts), (expected, lasted)] = [decoded, frames].map(|frames| {
        let mut images: Vec<_> = frames.iter().map(shown).collect();
        // Equal frames may be one that lasts longer.
        images.dedup();
        let length: Duration = frames.iter().map(|frame| frame.delay).sum();
        (images, length)
    });
    assert!(decoded == expected, "frames differ after a round trip");
    assert_eq!(lasts, lasted, "the animation lasts longer or shorter");
}

fuzz_target!(|data: &[u8]| {
    decode_case(data);
    decode_case(&repair(data));
    encode_case(data);
});
