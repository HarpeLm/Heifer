//! The VP8 encoder against libwebp's tools: `dwebp` must give the encoder's own reconstruction, and
//! `webpinfo` accept the files. Those checks are skipped when the tools are missing.

use std::path::PathBuf;
use std::process::Command;

use heifer_webp_enc::vp8::{Config, encode, encode_with_reconstruction};
use heifer_webp_enc::{Error, SpeedPreset, riff};

const SPEEDS: [SpeedPreset; 4] = [
    SpeedPreset::Fast,
    SpeedPreset::Medium,
    SpeedPreset::Thorough,
    SpeedPreset::Slow,
];

#[derive(Debug, Clone, Copy)]
enum Content {
    Flat,
    Noise,
    /// Smooth shades, texture and hard edges.
    Photo,
    /// Black and white pixels, the largest coefficients.
    Extreme,
}

fn picture(width: u32, height: u32, content: Content) -> Vec<u8> {
    let mut seed = 0x1234_5678u32;
    let mut out = Vec::new();
    for y in 0..height {
        for x in 0..width {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = seed >> 24;
            let px = match content {
                Content::Flat => [200, 30, 90],
                Content::Noise => [noise, seed >> 16 & 255, seed >> 8 & 255],
                Content::Extreme => [(noise >> 7) * 255; 3],
                Content::Photo => {
                    let wave = ((x as f32 / 9.0).sin() * (y as f32 / 13.0).cos() * 50.0) as i32;
                    let edge = if (x / 23 + y / 17) % 3 == 0 { 60 } else { 0 };
                    let grain = (noise as i32 >> 4) * i32::from(x % 64 > 40);
                    let v = 90 + wave + edge + grain + (y as i32 / 4) % 40;
                    [v, v * 3 / 4 + 20, 220 - v].map(|v| v.clamp(0, 255) as u32)
                }
            };
            out.extend(px.map(|v| v as u8));
            out.push(255);
        }
    }
    out
}

fn has(tool: &str) -> bool {
    let found = Command::new(tool).arg("-version").output().is_ok();
    if !found {
        eprintln!("skipped: {tool} is missing");
    }
    found
}

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("heifer-lossy-{}-{name}", std::process::id()))
}

/// Planes of whole macroblocks cut to the picture, one after the other as `dwebp -yuv` writes them.
fn cropped(planes: &[Vec<u8>; 3], width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut out = Vec::new();
    for (i, plane) in planes.iter().enumerate() {
        let (stride, w, h) = if i == 0 {
            (w.next_multiple_of(16), w, h)
        } else {
            (w.next_multiple_of(16) / 2, w.div_ceil(2), h.div_ceil(2))
        };
        for row in plane.chunks_exact(stride).take(h) {
            out.extend_from_slice(&row[..w]);
        }
    }
    out
}

/// Encodes, then compares dwebp's planes, without the loop filter and with it, with the
/// reconstructions. Gives the size.
fn check(
    width: u32,
    height: u32,
    rgba: &[u8],
    config: &Config,
    max_first: usize,
    name: &str,
) -> usize {
    let (data, planes, filtered) =
        encode_with_reconstruction(width, height, rgba, config, max_first).unwrap();
    if !has("dwebp") || !has("webpinfo") {
        return data.len();
    }
    let (webp, yuv) = (temp(&format!("{name}.webp")), temp(&format!("{name}.yuv")));
    std::fs::write(&webp, riff::file(&[(*b"VP8 ", &data)]).unwrap()).unwrap();
    for (planes, options) in [(&planes, &["-nofilter"][..]), (&filtered, &[])] {
        let status = Command::new("dwebp")
            .args(["-quiet", "-nodither", "-yuv"])
            .args(options)
            .arg(&webp)
            .arg("-o")
            .arg(&yuv)
            .status()
            .unwrap();
        assert!(status.success(), "dwebp rejects {name}");
        let decoded = std::fs::read(&yuv).unwrap();
        assert!(
            decoded == cropped(planes, width, height),
            "{name} {options:?}: dwebp's pixels differ"
        );
    }
    let info = Command::new("webpinfo").arg(&webp).output().unwrap();
    let text = String::from_utf8_lossy(&info.stdout);
    assert!(
        info.status.success() && text.contains("No error detected"),
        "{name}: {text}"
    );
    std::fs::remove_file(webp).unwrap();
    std::fs::remove_file(yuv).unwrap();
    data.len()
}

#[test]
fn decoders_get_the_reconstruction() {
    for (width, height) in [(1, 1), (15, 17), (16, 16), (17, 33), (200, 131)] {
        for content in [
            Content::Flat,
            Content::Noise,
            Content::Photo,
            Content::Extreme,
        ] {
            let rgba = picture(width, height, content);
            for speed in SPEEDS {
                for quality in [0.0, 30.0, 75.0, 100.0] {
                    let config = Config::default().with_quality(quality).with_speed(speed);
                    let name = format!("{width}x{height}-{content:?}-{speed:?}-{quality}");
                    check(width, height, &rgba, &config, usize::MAX, &name);
                }
            }
        }
    }
}

/// Modes that do not fit in the first partition give way to shorter ones, until there is one left.
#[test]
fn modes_fit_in_the_first_partition() {
    let (width, height) = (320, 240);
    let rgba = picture(width, height, Content::Photo);
    for speed in SPEEDS {
        let config = Config::default().with_speed(speed);
        let mut sizes = Vec::new();
        for max_first in (0..3000).rev().step_by(100) {
            let result = encode_with_reconstruction(width, height, &rgba, &config, max_first);
            if matches!(result, Err(Error::Unsupported(_))) {
                break;
            }
            let name = format!("first-{max_first}-{speed:?}");
            sizes.push(check(width, height, &rgba, &config, max_first, &name));
        }
        // It goes down to the header and 3.5 bits for each of the 300 macroblocks.
        assert!(sizes.len() > 24, "{sizes:?}");
        sizes.dedup();
        assert!(sizes.len() >= 3, "{sizes:?}");
    }
}

/// Over 1024 macroblocks there are several token partitions. The loop filter must also have changed
/// something, or its comparison says nothing.
#[test]
fn decoders_get_large_filtered_pictures() {
    let (width, height) = (528, 512);
    let rgba = picture(width, height, Content::Photo);
    for speed in SPEEDS {
        let config = Config::default().with_quality(40.0).with_speed(speed);
        let (_, planes, filtered) =
            encode_with_reconstruction(width, height, &rgba, &config, usize::MAX).unwrap();
        assert!(planes != filtered, "{speed:?}: no loop filter");
        let name = format!("large-{speed:?}");
        check(width, height, &rgba, &config, usize::MAX, &name);
    }
}

#[test]
fn threads_do_not_change_the_output() {
    let (width, height) = (528, 512);
    let rgba = picture(width, height, Content::Photo);
    for speed in SPEEDS {
        let config = Config::default().with_speed(speed);
        let one = encode(width, height, &rgba, &config.with_threads(1)).unwrap();
        for threads in [2, 3, 8, 0] {
            let many = encode(width, height, &rgba, &config.with_threads(threads)).unwrap();
            assert!(one == many, "{threads} threads, {speed:?}");
        }
    }
}

#[test]
fn quality_orders_the_sizes() {
    let rgba = picture(256, 256, Content::Photo);
    let sizes = [0.0, 20.0, 40.0, 60.0, 80.0, 100.0].map(|quality| {
        let config = Config::default().with_quality(quality);
        encode(256, 256, &rgba, &config).unwrap().len()
    });
    assert!(sizes.is_sorted(), "{sizes:?}");
}

#[test]
fn bad_input_is_an_error() {
    let config = Config::default();
    let invalid = |r: Result<Vec<u8>, Error>| matches!(r, Err(Error::InvalidInput(_)));
    assert!(invalid(encode(0, 5, &[], &config)));
    assert!(invalid(encode(5, 0, &[], &config)));
    assert!(invalid(encode(2, 2, &[0; 15], &config)));
    assert!(invalid(encode(2, 2, &[0; 17], &config)));
    for quality in [-1.0, 100.5, f32::NAN] {
        assert!(invalid(encode(
            1,
            1,
            &[0; 4],
            &config.with_quality(quality)
        )));
    }
    assert!(matches!(
        encode(16384, 1, &[0; 16384 * 4], &config),
        Err(Error::Unsupported(_))
    ));
}
