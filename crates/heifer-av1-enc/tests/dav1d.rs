//! Decodes encoded pictures with dav1d, an independent decoder, and with `heifer-av1-dec`, and
//! checks that both give the same samples.
//!
//! Opt-in: set `HEIFER_DAV1D` to a dav1d binary.

use std::path::Path;
use std::process::Command;

use heifer_av1_enc::encoder::{
    ChromaFormat, EncodedImage, EncoderConfig, Planes, SpeedPreset, encode_image,
    encode_sequence_frame,
};

fn test_image(w: usize, h: usize, seed: u32) -> Vec<u16> {
    let mut state = seed;
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let noise = (state >> 16) % 24;
            let v = 128.0
                + 80.0 * ((x as f64) / 9.0).sin() * ((y as f64) / 13.0).cos()
                + if (x / 16 + y / 16) % 2 == 0 {
                    20.0
                } else {
                    -20.0
                };
            (v as u32 + noise).min(255) as u16
        })
        .collect()
}

fn dav1d(bin: &Path, image: &EncodedImage, dir: &Path) -> Vec<u8> {
    let (input, output) = (dir.join("picture.obu"), dir.join("picture.yuv"));
    // A temporal delimiter, then the picture.
    let mut obus = vec![0x12, 0x00];
    obus.extend_from_slice(&image.data);
    std::fs::write(&input, obus).unwrap();
    let status = Command::new(bin)
        .args(["--demuxer", "section5", "--quiet", "-i"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success(), "dav1d failed");
    std::fs::read(&output).unwrap()
}

#[test]
fn dav1d_decodes_like_heifer() {
    let Some(bin) = std::env::var_os("HEIFER_DAV1D") else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-av1-enc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // 4160 pixels wide: two tile columns.
    let cases = [
        (64usize, 64usize),
        (40, 24),
        (65, 33),
        (200, 130),
        (1, 1),
        (17, 300),
        (4160, 16),
    ];
    for (i, (w, h)) in cases.into_iter().enumerate() {
        for q in [0u8, 1, 60, 200] {
            use ChromaFormat::{Monochrome, Yuv420, Yuv422, Yuv444};
            // Cover 8/10/12-bit across 4:2:0, 4:2:2, Monochrome, and 4:4:4.
            let (bit_depth, format) = [
                (8u8, Yuv420),
                (10, Yuv420),
                (8, Yuv422),
                (10, Yuv422),
                (12, Yuv422),
                (8, Monochrome),
                (8, Yuv444),
                (12, Yuv444),
            ][i % 8];
            if q == 0 && format == Yuv422 {
                continue;
            }
            let speed = [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow][i % 3];
            let monochrome = format == Monochrome;
            let (cw, ch) = match format {
                Yuv444 => (w, h),
                Yuv422 => (w.div_ceil(2), h),
                _ => (w.div_ceil(2), h.div_ceil(2)),
            };
            let scale =
                |p: Vec<u16>| -> Vec<u16> { p.into_iter().map(|v| v << (bit_depth - 8)).collect() };
            let y = scale(test_image(w, h, 1));
            let (u, v) = (scale(test_image(cw, ch, 2)), scale(test_image(cw, ch, 3)));
            let planes = Planes {
                y: &y,
                chroma: (!monochrome).then_some((&u[..], &v[..])),
                bit_depth,
            };
            let config = EncoderConfig::default()
                .with_base_q_idx(q)
                .with_chroma_format(format)
                .with_speed(speed);
            let image = encode_image(w as u32, h as u32, planes, &config).unwrap();
            let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).unwrap();
            let picture = heifer_av1_dec::decode_frame(&frames[0]).unwrap();
            if q == 0 {
                assert_eq!(
                    picture.planes[0], y,
                    "{w}x{h} lossless {bit_depth}b {format:?}"
                );
                if !monochrome {
                    assert_eq!(picture.planes[1], u, "{w}x{h} lossless U");
                    assert_eq!(picture.planes[2], v, "{w}x{h} lossless V");
                }
            }
            // dav1d writes 8-bit samples as bytes, others as 16-bit little-endian words, and
            // gray planes for monochrome pictures.
            let mut ours: Vec<u8> = Vec::new();
            for &s in picture.planes.iter().flatten() {
                if bit_depth == 8 {
                    ours.push(s as u8);
                } else {
                    ours.extend_from_slice(&s.to_le_bytes());
                }
            }
            let theirs = dav1d(Path::new(&bin), &image, &dir);
            assert_eq!(
                &theirs[..ours.len()],
                ours,
                "{w}x{h} q {q} {bit_depth}-bit {format:?} {speed:?}"
            );
            let max = f64::from((1u32 << bit_depth) - 1);
            let mse = y
                .iter()
                .zip(&picture.planes[0])
                .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                .sum::<f64>()
                / y.len() as f64;
            let psnr = 10.0 * (max * max / mse.max(1e-9)).log10();
            assert!(q > 60 || psnr > 38.0, "{w}x{h} q {q}: luma PSNR {psnr:.2}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn dav1d_decodes_sequence_frames() {
    let Some(bin) = std::env::var_os("HEIFER_DAV1D") else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-av1-enc-seq-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (w, h) = (48usize, 32usize);
    let config = EncoderConfig::default()
        .with_base_q_idx(48)
        .with_chroma_format(ChromaFormat::Yuv420)
        .with_speed(SpeedPreset::Fast);
    let y0 = test_image(w, h, 10);
    let (u0, v0) = (test_image(w / 2, h / 2, 11), test_image(w / 2, h / 2, 12));
    let y1 = test_image(w, h, 20);
    let (u1, v1) = (test_image(w / 2, h / 2, 21), test_image(w / 2, h / 2, 22));
    let f0 = encode_sequence_frame(
        w as u32,
        h as u32,
        Planes {
            y: &y0,
            chroma: Some((&u0, &v0)),
            bit_depth: 8,
        },
        &config,
    )
    .unwrap();
    let f1 = encode_sequence_frame(
        w as u32,
        h as u32,
        Planes {
            y: &y1,
            chroma: Some((&u1, &v1)),
            bit_depth: 8,
        },
        &config,
    )
    .unwrap();

    // Concatenate two temporal units using section5 delimiters and omit the repeated sequence
    // header on frame 1 so dav1d verifies both non-still OBUs and shared sequence_header.
    let (input, output) = (dir.join("seq.obu"), dir.join("seq.yuv"));
    let mut obus = vec![0x12, 0x00];
    obus.extend_from_slice(&f0.data);
    obus.extend_from_slice(&[0x12, 0x00]);
    obus.extend_from_slice(&f1.frame_data);
    std::fs::write(&input, obus).unwrap();
    let status = Command::new(&bin)
        .args(["--demuxer", "section5", "--quiet", "-i"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success(), "dav1d failed on sequence frames");
    let theirs = std::fs::read(&output).unwrap();

    let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
    let mut ours: Vec<u8> = Vec::new();
    for sample in [&f0.data[..], &f1.frame_data[..]] {
        let frames = heifer_av1_dec::frames(sample, &f0.sequence_header).unwrap();
        let pic = dec.decode(&frames[0]).unwrap().unwrap();
        ours.extend(pic.planes.into_iter().flatten().map(|s| s as u8));
    }
    assert_eq!(theirs, ours);
    std::fs::remove_dir_all(&dir).unwrap();
}
