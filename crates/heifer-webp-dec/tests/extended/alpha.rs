//! Lossy and lossless images with alpha, against `dwebp`.

use std::process::Command;

use heifer_webp_dec::container::WebpFile;
use heifer_webp_dec::{Error, WebpImage, decode, decode_with_threads, vp8l};

use crate::lossy_support::Rng;
use crate::{
    MAX_PIXELS, chunk, damage, damaged_files, dwebp, extended, fnv, installed, lossless,
    lossless_stream, lossy, random_alpha, temp_dir, write_pam,
};

const HAS_ALPHA: u8 = 0x10;

/// Decodes on one thread and on several, and checks that both give the same.
fn decode_all_ways(file: &[u8]) -> Result<WebpImage, Error> {
    let image = decode_with_threads(file, MAX_PIXELS, 1);
    for threads in [2, 5] {
        let other = decode_with_threads(file, MAX_PIXELS, threads);
        assert!(image == other, "{threads} threads change the result");
    }
    image
}

fn random_file(seed: u64) -> Vec<u8> {
    let rng = &mut Rng::new(seed);
    // Some are large enough for several threads.
    let limit = if seed % 20 == 0 { 500 } else { 70 };
    let (width, height) = (1 + rng.below(limit), 1 + rng.below(limit));
    let chunks = [random_alpha(rng, width, height), lossy(rng, width, height)];
    extended(HAS_ALPHA, width, height, &chunks)
}

fn random_files() -> impl Iterator<Item = Vec<u8>> {
    (0..60).map(random_file)
}

#[test]
fn random_files_match_dwebp() {
    if !installed(&["dwebp"]) {
        return;
    }
    let dir = temp_dir("alpha_random");
    for (i, file) in random_files().enumerate() {
        let image = decode_all_ways(&file).unwrap();
        assert!(image.has_alpha);
        assert!(Some(image.rgba) == dwebp(&dir, &file), "file {i}");
    }
}

/// The same check without `dwebp`: a hash of the pixels that the test above found right.
#[test]
fn random_files_keep_their_pixels() {
    let hash = random_files().fold(0xCBF2_9CE4_8422_2325, |hash, file| {
        fnv(hash, &decode(&file, MAX_PIXELS).unwrap().rgba)
    });
    assert_eq!(hash, 0xc902_7134_db2c_25c4, "{hash:#x}");
}

/// Every value of the flags, and planes too short or too long.
#[test]
fn flags_and_sizes_match_dwebp() {
    let dir = temp_dir("alpha_flags");
    let compare = installed(&["dwebp"]);
    let rng = &mut Rng::new(5);
    let picture = lossy(rng, 9, 7);
    let plane: Vec<u8> = (0..63).map(|_| rng.next() as u8).collect();
    let pixels: Vec<_> = plane.iter().map(|&alpha| [0, alpha, 0, 0]).collect();
    let stream = lossless_stream(&pixels);
    let file = |flags: u8, data: &[u8]| {
        let alpha = chunk(b"ALPH", &[&[flags], data].concat());
        extended(HAS_ALPHA, 9, 7, &[alpha, picture.clone()])
    };
    let mut accepted = 0;
    for flags in 0..=255u8 {
        for data in [&plane, &stream] {
            let file = file(flags, data);
            let ours = decode_all_ways(&file).ok().map(|image| image.rgba);
            accepted += u32::from(ours.is_some());
            if compare {
                assert!(ours == dwebp(&dir, &file), "flags {flags:#x}");
            }
        }
    }
    // The 8 valid values, for a raw plane, then for the stream, which is also long enough to be one.
    assert_eq!(accepted, 24);
    for flags in [0, 1] {
        for len in [0, 1, 62, 63, 64, stream.len() - 1, stream.len()] {
            // Even payloads: dwebp may read the padding byte.
            let file = file(
                flags,
                &[plane.clone(), stream.clone()][usize::from(flags)]
                    .iter()
                    .copied()
                    .chain([0; 400])
                    .take(len)
                    .collect::<Vec<_>>(),
            );
            let ours = decode_all_ways(&file).ok().map(|image| image.rgba);
            if compare {
                assert!(ours == dwebp(&dir, &file), "flags {flags}, {len} bytes");
            }
        }
    }
    let empty = extended(HAS_ALPHA, 9, 7, &[chunk(b"ALPH", &[]), picture.clone()]);
    assert_eq!(decode(&empty, MAX_PIXELS), Err(Error::UnexpectedEof));
}

/// Shapes with smooth edges, noise, few levels, opaque or fully transparent areas.
fn picture(kind: &str, width: u32, height: u32) -> Vec<[u8; 4]> {
    let mut rng = Rng::new(u64::from(width * height));
    let mut pixels = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let noise = rng.next().to_le_bytes();
            let (dx, dy) = (
                x as f32 / width as f32 - 0.5,
                y as f32 / height as f32 - 0.5,
            );
            let edge = 1.0 - (dx * dx + dy * dy).sqrt() * 2.0;
            let alpha = match kind {
                "shape" => (edge * width as f32 * 20.0).clamp(0.0, 255.0) as u8,
                "smooth" => (edge * 255.0) as u8,
                "noise" => noise[3],
                "levels" => [0, 90, 255][(x / 7 + y / 5) as usize % 3],
                _ => 255,
            };
            let color = |phase: f32| ((dx * 9.0 + phase).sin() * (dy * 7.0).cos() * 120.0) + 128.0;
            let [r, g, b] = [0.0, 0.4, 0.9].map(|phase| color(phase) as u8);
            pixels.push([r, g, b ^ (noise[0] & 3), alpha]);
        }
    }
    pixels
}

#[test]
fn cwebp_files_match_dwebp() {
    if !installed(&["cwebp", "dwebp"]) {
        return;
    }
    let dir = temp_dir("alpha_cwebp");
    let mut options = vec![
        "-lossless",
        "-lossless -exact -m 1",
        "-q 90 -exact",
        "-mt -m 6",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    for method in [0, 1] {
        for filter in ["none", "fast", "best"] {
            for quality in [100, 30] {
                options.push(format!(
                    "-q 20 -alpha_method {method} -alpha_filter {filter} -alpha_q {quality}"
                ));
            }
        }
    }
    let mut flags_seen = [false; 256];
    let sizes = [(1, 1), (1, 9), (17, 1), (15, 33), (64, 64), (301, 233)];
    for (width, height) in sizes {
        for kind in ["shape", "smooth", "noise", "levels", "opaque"] {
            let pixels = picture(kind, width, height);
            write_pam(&dir.join("in.pam"), width, height, &pixels);
            for options in &options {
                let out = dir.join("out.webp");
                let status = (Command::new("cwebp").arg("-quiet").args(options.split(' ')))
                    .arg(dir.join("in.pam"))
                    .arg("-o")
                    .arg(&out)
                    .status()
                    .unwrap();
                assert!(status.success());
                let file = std::fs::read(&out).unwrap();
                let what = format!("{kind} {width}x{height} {options}");
                let image = decode_all_ways(&file).unwrap();
                assert_eq!((image.width, image.height), (width, height), "{what}");
                let visible = image.rgba.chunks(4).any(|pixel| pixel[3] != 255);
                assert!(image.has_alpha || !visible, "{what}");
                if let Some([flags, ..]) = WebpFile::parse(&file).unwrap().frames[0].alpha {
                    flags_seen[usize::from(*flags & 15)] = true;
                }
                if options.contains("-lossless -exact") {
                    assert!(image.rgba == pixels.as_flattened(), "{what}");
                }
                assert!(Some(image.rgba) == dwebp(&dir, &file), "{what}");
            }
        }
    }
    let seen: Vec<_> = (0..16).filter(|&flags| flags_seen[flags]).collect();
    // Compression in bits 0-1, filter in bits 2-3. A filter does not help raw planes.
    assert_eq!(seen, [0, 1, 5, 9, 13]);
}

#[test]
fn damaged_files_do_not_panic() {
    let files: Vec<_> = random_files().filter(|file| file.len() < 60_000).collect();
    let rng = &mut Rng::new(77);
    let mut decoded = 0;
    let count = damaged_files();
    for i in 0..count {
        let file = &files[i as usize % files.len()];
        decoded += u64::from(decode_with_threads(&damage(rng, file), 5000, 1).is_ok());
    }
    assert!(decoded > count / 10 && decoded < count, "{decoded}");
}

/// The alpha plane has its own thread in images this large, and the picture several.
#[test]
fn threads_do_not_change_errors() {
    let files: Vec<_> = (0..400)
        .step_by(20)
        .map(random_file)
        .filter(|file| {
            let file = WebpFile::parse(file).unwrap();
            file.width * file.height > 1 << 16
        })
        .collect();
    assert!(files.len() > 5, "{}", files.len());
    let rng = &mut Rng::new(79);
    let mut refused = 0;
    for i in 0..400 {
        let bad = damage(rng, &files[i % files.len()]);
        refused += u32::from(decode_all_ways(&bad).is_err());
    }
    assert!((50..350).contains(&refused), "{refused}");
}

#[test]
fn sizes_are_checked_first() {
    let pixel = lossless(1, 1, true, &[[1, 2, 3, 4]]);
    let still = extended(HAS_ALPHA, 1, 1, std::slice::from_ref(&pixel));
    assert_eq!(decode(&still, 1).unwrap().rgba, [1, 2, 3, 4]);
    assert_eq!(decode(&still, 0), Err(Error::TooLarge));
    // The bytes of a header for the largest image, and nothing after it.
    let mut large = vec![0x2F, 0xFF, 0xFF, 0xFF, 0x0F];
    let file = extended(0, 1 << 14, 1 << 14, &[chunk(b"VP8L", &large)]);
    assert_eq!(decode(&file, 1 << 27), Err(Error::TooLarge));
    large.truncate(4);
    assert_eq!(vp8l::decode(&large, 1), Err(Error::UnexpectedEof));
}
