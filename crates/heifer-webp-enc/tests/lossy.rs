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

/// Mean squared error of the luma and of the components that decoders show.
fn shown_error(width: u32, height: u32, rgba: &[u8], config: &Config) -> [f32; 2] {
    let data = encode(width, height, rgba, config).unwrap();
    let shown = heifer_webp_dec::vp8::decode(&data, 1 << 20)
        .unwrap()
        .to_rgba();
    let mut sums = [0.0; 2];
    for (a, b) in rgba.chunks_exact(4).zip(shown.chunks_exact(4)) {
        let d: [f32; 3] = std::array::from_fn(|c| f32::from(a[c]) - f32::from(b[c]));
        sums[0] += (0.299 * d[0] + 0.587 * d[1] + 0.114 * d[2]).powi(2);
        sums[1] += d.iter().map(|d| d * d).sum::<f32>() / 3.0;
    }
    sums.map(|s| s / (width * height) as f32)
}

/// Chroma at half resolution blurs the edges of vivid colours, but not their brightness; the sharp
/// conversion also keeps more of the colours. All sizes, as the planes are padded.
#[test]
fn vivid_edges_stay() {
    for (width, height) in [(64, 64), (61, 47), (17, 1), (1, 17), (2, 3)] {
        let colours = [
            [255, 0, 0],
            [0, 0, 0],
            [0, 0, 255],
            [255, 0, 255],
            [0, 255, 0],
        ];
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);
                let [r, g, b] = colours[((x + y) / 7 % 5) as usize];
                [r, g, b, 255]
            })
            .collect();
        let config = Config::default().with_quality(100.0);
        let [luma, colour] = shown_error(width, height, &rgba, &config);
        let [_, sharp] = shown_error(width, height, &rgba, &config.with_sharp_yuv(true));
        assert!(luma < 40.0, "{width}x{height}: {luma}");
        assert!(sharp <= colour, "{width}x{height}: {sharp} {colour}");
    }
}

/// A tint that is a little wrong would spread over a whole slow gradient.
#[test]
fn slow_gradients_keep_their_tint() {
    let (width, height) = (256, 384);
    let rgba: Vec<u8> = (0..width * height)
        .flat_map(|i| {
            let y = i / width;
            [40 + y / 6, 150 - y / 8, 90 + y / 4, 255].map(|v| v as u8)
        })
        .collect();
    // Fast rounds each coefficient, whatever its cost.
    for speed in SPEEDS.into_iter().filter(|s| *s != SpeedPreset::Fast) {
        let config = Config::default().with_speed(speed).with_quality(30.0);
        let [_, colour] = shown_error(width, height, &rgba, &config);
        assert!(colour < 4.5, "{speed:?}: {colour}");
    }
}

/// Pixels nobody sees take no bits, whatever their colours.
#[test]
fn hidden_macroblocks_are_free() {
    let mut rgba = picture(160, 160, Content::Noise);
    let size = |rgba: &[u8], speed| {
        let config = Config::default().with_speed(speed);
        encode(160, 160, rgba, &config).unwrap().len()
    };
    rgba.chunks_exact_mut(4).for_each(|px| px[3] = 0);
    let grey = vec![128; 160 * 160 * 4];
    for speed in SPEEDS {
        assert!(size(&rgba, speed) <= size(&grey, speed) + 2, "{speed:?}");
    }
}

/// Alpha saves bits, but a faint picture keeps its details.
#[test]
fn faint_pictures_keep_their_details() {
    let opaque = picture(128, 128, Content::Photo);
    let mut faint = opaque.clone();
    faint.chunks_exact_mut(4).for_each(|px| px[3] = 20);
    for speed in SPEEDS {
        let config = Config::default().with_speed(speed);
        let [size, faint_size] =
            [&opaque, &faint].map(|rgba| encode(128, 128, rgba, &config).unwrap().len());
        assert!(
            faint_size < size && faint_size * 4 > size,
            "{speed:?}: {faint_size} {size}"
        );
    }
}

/// The map of the segments is most of what a soft light over black would cost.
#[test]
fn segments_must_save_more_than_their_map() {
    let (width, height) = (320, 256);
    let light: Vec<u8> = (0..width * height)
        .flat_map(|i| {
            let (x, y) = ((i % width) as f32 - 150.0, (i / width) as f32 - 120.0);
            let v = 250.0 * (-(x * x + y * y) / 5000.0).exp();
            [v as u8, (v * 0.7) as u8, (v * 0.4) as u8, 255]
        })
        .collect();
    // Grain of two strengths: the error shows less in the coarse one.
    let mut grain = picture(width, height, Content::Noise);
    for (i, px) in grain.chunks_exact_mut(4).enumerate() {
        let divisor = if i % 320 < 160 { 2 } else { 12 };
        let v = px[0] / divisor + 60;
        px[..3].fill(v);
    }
    for speed in SPEEDS {
        let config = Config::default().with_speed(speed);
        // The third bit of the first partition (RFC 6386 §9.3).
        let segmented = |rgba: &[u8]| encode(width, height, rgba, &config).unwrap()[10] >= 32;
        assert!(!segmented(&light), "{speed:?}");
        assert!(segmented(&grain), "{speed:?}");
    }
}

/// Decoders cut what is over white and under black: the ringing around letters is not an error.
#[test]
fn black_and_white_edges_are_cheap() {
    let art = |black: u8, white: u8| -> Vec<u8> {
        (0..128 * 128)
            .flat_map(|i| {
                let (x, y) = (i % 128 - 64, i / 128 - 64);
                let ring = (x * x + y * y) / 300 % 2 == 0;
                let v = if ring { black } else { white };
                [v, v, v, 255]
            })
            .collect()
    };
    let config = Config::default();
    let cut = shown_error(128, 128, &art(0, 255), &config)[0];
    let inside = shown_error(128, 128, &art(5, 250), &config)[0];
    assert!(cut < inside * 0.8, "{cut} {inside}");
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
