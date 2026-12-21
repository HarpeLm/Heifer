//! Streams made by `cwebp` from synthetic images.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use heifer_webp_dec::container::{Bitstream, WebpFile};
use heifer_webp_dec::vp8l::{decode, decode_alpha};

use crate::{Random, dwebp, has_tool, temp_dir};

const SIZES: [(usize, usize); 8] = [
    (1, 1),
    (1, 23),
    (19, 1),
    (3, 5),
    (8, 8),
    (33, 31),
    (97, 61),
    (200, 130),
];

const KINDS: [&str; 11] = [
    "flat",
    "noise",
    "gradient",
    "photo",
    "glass",
    "colors2",
    "colors4",
    "colors16",
    "colors256",
    "text",
    "tiles",
];

/// RGBA pixels of a synthetic image.
fn image(kind: &str, width: usize, height: usize) -> Vec<u8> {
    let mut random = Random((width * 1000 + height) as u64);
    let palette: Vec<[u8; 4]> = (0..256)
        .map(|_| {
            let [r, g, b, a, ..] = random.next().to_le_bytes();
            [r, g, b, if a < 64 { a } else { 255 }]
        })
        .collect();
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let noise = random.next().to_le_bytes();
            let (fx, fy) = (x as f32 / 23.0, y as f32 / 17.0);
            let wave = |phase: f32, noise: u8| {
                let value = (fx + phase).sin() * 60.0 + (fy * fx * 0.3 + phase).cos() * 50.0;
                (value + 128.0 + f32::from(noise % 7)) as u8
            };
            let photo = [
                wave(0.0, noise[0]),
                wave(0.2, noise[1]),
                wave(0.5, noise[2]),
            ];
            pixels.extend(match kind {
                "flat" => [200, 100, 50, 255],
                "noise" => [noise[0], noise[1], noise[2], noise[3]],
                "gradient" => [(x * 2) as u8, (y * 2) as u8, (x + y) as u8, 255],
                "photo" => [photo[0], photo[1], photo[2], 255],
                "glass" => [photo[0], photo[1], photo[2], ((x + y) * 3).min(255) as u8],
                "colors2" => palette[x * y % 5 % 2],
                "colors4" => palette[(x / 3 + y / 2) % 4],
                "colors16" => palette[(x * x + y * 3) / 7 % 16],
                "colors256" => palette[(x * y / 9 + usize::from(noise[0] % 3)) % 256],
                "text" => match (x / 2 * 7 + y / 3 * 13) % 11 {
                    0..3 => [20, 20, 30, 255],
                    3 => [(x * 5) as u8, 90, 200, 255],
                    _ => [250, 250, 245, 255],
                },
                // Large repeats, of more colours than a palette can hold.
                _ => {
                    let (x, y) = (x % 40, y % 25);
                    [(x * 6) as u8, (y * 10) as u8, (x * y) as u8, 255]
                }
            });
        }
    }
    pixels
}

fn write_pam(path: &Path, pixels: &[u8], width: usize, height: usize) {
    let mut file = format!(
        "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
    )
    .into_bytes();
    file.extend(pixels);
    std::fs::write(path, file).unwrap();
}

/// Runs `cwebp` on `in.pam` of `dir`: the file, and the report on the tools it used.
fn cwebp(dir: &Path, options: &[&str]) -> (Vec<u8>, String) {
    let output = dir.join("out.webp");
    let result = Command::new("cwebp")
        .args(options)
        .arg(dir.join("in.pam"))
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(result.status.success(), "{options:?}: {report}");
    (std::fs::read(&output).unwrap(), report)
}

#[test]
fn cwebp_streams_match_dwebp() {
    if !has_tool("cwebp") || !has_tool("dwebp") {
        return;
    }
    let dir = temp_dir("cwebp_streams");
    let mut used = BTreeSet::new();
    let mut options: Vec<Vec<String>> = (0..10)
        .map(|z| vec!["-exact".into(), "-z".into(), z.to_string()])
        .collect();
    for list in [
        "-z 6",
        "-lossless -near_lossless 40",
        "-lossless -near_lossless 0 -m 6 -q 100",
        "-lossless -hint graph -m 2 -q 20",
    ] {
        options.push(list.split(' ').map(String::from).collect());
    }
    for (width, height) in SIZES {
        for kind in KINDS {
            let pixels = image(kind, width, height);
            write_pam(&dir.join("in.pam"), &pixels, width, height);
            for options in &options {
                // The slowest levels take seconds on each large image.
                if width > 100 && matches!(options.last().unwrap().as_str(), "8" | "9" | "100") {
                    continue;
                }
                let options: Vec<&str> = options.iter().map(String::as_str).collect();
                let (file, report) = cwebp(&dir, &options);
                let what = format!("{kind} {width}x{height} {options:?}");
                let parsed = WebpFile::parse(&file).unwrap();
                let Bitstream::Lossless(data) = parsed.frames[0].bitstream else {
                    panic!("{what}: lossy");
                };
                let ours = decode(data, 1 << 20).unwrap();
                assert_eq!((ours.width, ours.height), (width as u32, height as u32));
                assert_eq!(ours.has_alpha, parsed.has_alpha);
                assert!(Some(&ours.rgba) == dwebp(&dir, &file).as_ref(), "{what}");
                if options[0] == "-exact" {
                    assert!(ours.rgba == pixels, "{what}: not lossless");
                }
                used.extend(report.lines().filter_map(|line| {
                    let line = line.trim().trim_start_matches("* ");
                    line.starts_with("Lossless features used:")
                        .then(|| line.to_string())
                }));
                used.extend(
                    report
                        .split_whitespace()
                        .filter(|word| word.starts_with("cache="))
                        .map(String::from),
                );
            }
        }
    }
    eprintln!("{used:#?}");
    let all: String = used.into_iter().collect();
    for tool in [
        "PREDICTION",
        "CROSS-COLOR",
        "SUBTRACT-GREEN",
        "PALETTE",
        "cache=",
    ] {
        assert!(all.contains(tool), "{tool} not tested");
    }
}

#[test]
fn alpha_planes_match_dwebp() {
    if !has_tool("cwebp") || !has_tool("dwebp") {
        return;
    }
    let dir = temp_dir("alpha_planes");
    for (width, height) in SIZES {
        for kind in ["noise", "glass", "colors2", "colors16", "colors256"] {
            write_pam(
                &dir.join("in.pam"),
                &image(kind, width, height),
                width,
                height,
            );
            for quality in ["100", "30"] {
                // Without a filter, the alpha plane is the stream's green channel.
                let (file, _) = cwebp(
                    &dir,
                    &["-q", "10", "-alpha_filter", "none", "-alpha_q", quality],
                );
                let parsed = WebpFile::parse(&file).unwrap();
                // Absent from opaque images, and not compressed when that is smaller.
                let Some([1 | 17, data @ ..]) = parsed.frames[0].alpha else {
                    continue;
                };
                let ours = decode_alpha(data, parsed.width, parsed.height).unwrap();
                let theirs = dwebp(&dir, &file).unwrap();
                assert!(
                    ours.iter().eq(theirs.iter().skip(3).step_by(4)),
                    "{kind} {width}x{height}"
                );
            }
        }
    }
}
