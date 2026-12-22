//! The lossy decoder against `dwebp`, and on malformed streams. The tests that need `cwebp` or
//! `dwebp` skip when they are not installed.

mod lossy_support;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use heifer_webp_dec::Error;
use heifer_webp_dec::vp8::{self, YuvImage};
use lossy_support::{Features, Rng, frame_tag, random_stream, riff, vp8_chunk};

const MAX_PIXELS: u64 = 1 << 24;

fn installed(tool: &str) -> bool {
    let found = Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_ok();
    if !found {
        eprintln!("skipped: {tool} is not installed");
    }
    found
}

fn scratch(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(name)
}

fn run(tool: &str, args: &[&str], input: &Path, output: &Path) {
    let status = Command::new(tool)
        .args(["-quiet"])
        .args(args)
        .arg(input)
        .arg("-o")
        .arg(output)
        .status()
        .unwrap();
    assert!(status.success(), "{tool} {args:?} {input:?}");
}

/// Decodes on one thread and on several, and checks that both give the same picture.
fn decode(payload: &[u8]) -> YuvImage {
    let image = vp8::decode_with_threads(payload, MAX_PIXELS, 1).unwrap();
    for threads in [2, 5] {
        let other = vp8::decode_with_threads(payload, MAX_PIXELS, threads).unwrap();
        assert!(image == other, "{threads} threads change the picture");
    }
    let rgba = image.to_rgba_with_threads(1);
    assert!(rgba == image.to_rgba_with_threads(5));
    for threads in [1, 2, 5] {
        let direct = vp8::decode_rgba_with_threads(payload, MAX_PIXELS, threads).unwrap();
        assert_eq!((direct.width, direct.height), (image.width, image.height));
        assert!(direct.rgba == rgba, "RGBA on {threads} threads");
        let mut rgb = vec![0; rgba.len() / 4 * 3];
        vp8::decode_rgb_with_threads(payload, threads, &mut rgb).unwrap();
        let mut pixels = rgb.chunks_exact(3).zip(rgba.chunks_exact(4));
        assert!(
            pixels.all(|(rgb, rgba)| rgb == &rgba[..3]),
            "RGB on {threads} threads"
        );
        rgb.push(0);
        assert!(vp8::decode_rgb_with_threads(payload, threads, &mut rgb).is_err());
    }
    image
}

/// Compares the planes and the RGBA pixels with those of `dwebp`.
fn compare_with_dwebp(file: &Path, what: &str) {
    let bytes = std::fs::read(file).unwrap();
    let image = decode(vp8_chunk(&bytes));
    let output = file.with_extension("out");
    run("dwebp", &["-yuv"], file, &output);
    let planes = [&image.y[..], &image.u, &image.v].concat();
    assert!(planes == std::fs::read(&output).unwrap(), "YUV of {what}");
    run("dwebp", &["-pam"], file, &output);
    let pam = std::fs::read(&output).unwrap();
    let rgba = image.to_rgba();
    assert!(pam.ends_with(&rgba), "RGBA of {what}");
    std::fs::remove_file(output).unwrap();
}

/// Streams with the features `cwebp` never uses: several partitions, absolute segment values, loop
/// filter deltas, every sharpness, quantizer deltas, scaling bits…
fn random_streams() -> impl Iterator<Item = (Features, Vec<u8>)> {
    (0..120).map(|seed| {
        let mut rng = Rng::new(seed);
        let mut features = Features::random(&mut rng);
        if seed % 20 == 0 {
            // Large enough for several threads.
            (features.width, features.height) = (600, 500);
        }
        let stream = random_stream(&mut rng, &features);
        (features, stream)
    })
}

#[test]
fn random_streams_decode_as_they_did_when_checked_with_dwebp() {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for (_, stream) in random_streams() {
        let image = decode(&stream);
        for byte in [&image.y, &image.u, &image.v, &image.to_rgba()]
            .into_iter()
            .flatten()
        {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    assert_eq!(hash, 0x46da_2790_6c13_b758, "{hash:#x}");
}

#[test]
fn random_streams_match_dwebp() {
    if !installed("dwebp") {
        return;
    }
    let file = scratch("lossy_random.webp");
    for (features, stream) in random_streams() {
        std::fs::write(&file, riff(&stream)).unwrap();
        compare_with_dwebp(&file, &format!("{features:?}"));
    }
}

/// A picture with noise, gradients and flat areas.
fn write_ppm(path: &Path, width: u32, height: u32) {
    let mut rng = Rng::new(7);
    let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
    for y in 0..height {
        for x in 0..width {
            out.extend(match (x / 24 + y / 24) % 3 {
                0 => [0; 3].map(|_| rng.next() as u8),
                1 => [(x * 5) as u8, (y * 3) as u8, (x + y) as u8],
                _ => [200, 30, 40],
            });
        }
    }
    std::fs::write(path, out).unwrap();
}

#[test]
fn cwebp_streams_match_dwebp() {
    if !installed("cwebp") || !installed("dwebp") {
        return;
    }
    let options: [&[&str]; 9] = [
        &["-q", "0"],
        &["-q", "30", "-m", "0"],
        &["-q", "50", "-m", "6", "-segments", "1"],
        &["-q", "75", "-sns", "100", "-segments", "4"],
        &["-q", "40", "-f", "100", "-nostrong"],
        &["-q", "40", "-f", "80", "-strong", "-sharpness", "3"],
        &["-q", "20", "-f", "50", "-sharpness", "7"],
        &["-q", "90", "-partition_limit", "100"],
        &["-q", "100", "-m", "2"],
    ];
    let sizes = [
        (1, 1),
        (15, 17),
        (16, 16),
        (17, 33),
        (300, 9),
        (9, 300),
        (640, 480),
    ];
    let (ppm, webp) = (scratch("lossy_cwebp.ppm"), scratch("lossy_cwebp.webp"));
    for (width, height) in sizes {
        write_ppm(&ppm, width, height);
        for options in options {
            run("cwebp", options, &ppm, &webp);
            compare_with_dwebp(&webp, &format!("{width}x{height} {options:?}"));
        }
    }
}

#[test]
fn malformed_streams_do_not_panic() {
    let mut rng = Rng::new(99);
    for (i, (_, stream)) in random_streams().take(21).enumerate() {
        // Threads that wait for a row must stop when it fails: only large pictures use several.
        let threads = if i % 20 == 0 { 4 } else { 1 };
        for round in 0..60 {
            let mut bad = stream.clone();
            if round % 2 == 0 {
                bad.truncate(rng.below(stream.len() as u32) as usize >> (round % 7));
            }
            for _ in 0..rng.below(8) {
                if let Some(last) = bad.len().checked_sub(1) {
                    // Mostly the headers, where a byte changes the most.
                    let at = rng.next() as usize % if rng.chance(70) { 200 } else { last + 1 };
                    // The sizes stay, to keep the pictures small.
                    if !(6..10).contains(&at) {
                        bad[at.min(last)] = rng.next() as u8;
                    }
                }
            }
            let planes = vp8::decode_with_threads(&bad, MAX_PIXELS, threads);
            let direct = vp8::decode_rgba_with_threads(&bad, MAX_PIXELS, threads);
            assert_eq!(
                planes.map(|image| image.to_rgba()),
                direct.map(|image| image.rgba)
            );
        }
    }
}

#[test]
fn a_truncated_stream_is_an_error() {
    let (_, stream) = random_streams().next().unwrap();
    for len in (0..400).chain([1000, 5000, 20_000]) {
        let result = vp8::decode(&stream[..len], MAX_PIXELS);
        assert_eq!(result, Err(Error::UnexpectedEof), "{len} bytes");
    }
}

#[test]
fn the_last_partition_must_be_there_even_when_unused() {
    let mut rng = Rng::new(0);
    let mut features = Features::random(&mut rng);
    // A single row of macroblocks only reads the first of the 8 partitions.
    (features.width, features.height, features.log2_partitions) = (16, 16, 3);
    let stream = random_stream(&mut rng, &features);
    let first_partition = u32::from_le_bytes([stream[0], stream[1], stream[2], 0]) as usize >> 5;
    let sizes = &stream[10 + first_partition..][..3 * 7];
    let others: usize = sizes
        .chunks(3)
        .map(|size| u32::from_le_bytes([size[0], size[1], size[2], 0]) as usize)
        .sum();
    let last = 10 + first_partition + sizes.len() + others;
    assert!(vp8::decode(&stream[..=last], MAX_PIXELS).is_ok());
    let result = vp8::decode(&stream[..last], MAX_PIXELS);
    assert_eq!(result, Err(Error::UnexpectedEof));
}

#[test]
fn headers_that_cannot_be_decoded_are_refused() {
    let valid = frame_tag(0, 16, 16);
    let with = |at: usize, value: u8| {
        let mut stream = valid.clone();
        stream[at] = value;
        vp8::decode(&stream, MAX_PIXELS)
    };
    let invalid = |result| matches!(result, Err(Error::Invalid(_)));
    assert!(invalid(with(0, valid[0] | 1)), "inter frame");
    assert!(invalid(with(0, valid[0] | 8)), "profile 4");
    assert!(invalid(with(0, valid[0] & !16)), "hidden frame");
    assert!(invalid(with(3, 0)), "start code");
    assert!(invalid(with(6, 0)), "no width");
    assert!(invalid(with(8, 0)), "no height");
    assert_eq!(vp8::decode(&valid, 255), Err(Error::TooLarge));
    assert_eq!(vp8::decode(&valid, 256), Err(Error::UnexpectedEof));
}
