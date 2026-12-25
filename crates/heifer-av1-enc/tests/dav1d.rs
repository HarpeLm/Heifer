//! Decodes encoded pictures with dav1d, an independent decoder, and with `heifer-av1-dec`, and
//! checks that both give the same samples.
//!
//! Opt-in: set `HEIFER_DAV1D` to a dav1d binary.

use std::path::Path;
use std::process::Command;

use heifer_av1_enc::encoder::{
    ChromaFormat, EncodedImage, EncoderConfig, Planes, SequenceEncoder, SpeedPreset, encode_image,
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

/// A drawing: every 16 by 16 block has 1 to 9 colors of its own, for palettes.
fn drawing(w: usize, h: usize, seed: u32) -> Vec<u16> {
    let random = |v: usize| {
        let v = (v as u32 ^ seed << 24).wrapping_mul(0x9E37_79B1);
        (v ^ v >> 15).wrapping_mul(0x85EB_CA77) >> 16
    };
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let block = y / 16 * 1000 + x / 16;
            let stroke = random(y * w + x / (1 + x / 64)) % (1 + block as u32 % 9);
            let color = random(block * 16 + stroke as usize) % 256;
            (if block % 2 == 0 { color } else { color & 0xC0 }) as u16
        })
        .collect()
}

/// A drawing where the same 41 rows come back (so 4:2:0 chroma is copied from between two rows), each time 3 samples further to the right.
fn repeated(w: usize, h: usize, seed: u32) -> Vec<u16> {
    let rows = drawing(w, 41, seed);
    let from = |x: usize, y: usize| y % 41 * w + (x + w - y / 41 * 3 % w) % w;
    (0..w * h).map(|i| rows[from(i % w, i / w)]).collect()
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
    check_pictures("photo", test_image);
}

#[test]
fn dav1d_decodes_drawings() {
    check_pictures("drawing", drawing);
}

#[test]
fn dav1d_decodes_block_copies() {
    check_pictures("repeated", repeated);
}

fn check_pictures(name: &str, picture_of: fn(usize, usize, u32) -> Vec<u16>) {
    let Some(bin) = std::env::var_os("HEIFER_DAV1D") else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-av1-enc-{name}-{}", std::process::id()));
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
        (100, 200),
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
            let y = scale(picture_of(w, h, 1));
            let (u, v) = (scale(picture_of(cw, ch, 2)), scale(picture_of(cw, ch, 3)));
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

#[test]
fn dav1d_decodes_inter_sequence() {
    let Some(bin) = std::env::var_os("HEIFER_DAV1D") else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-av1-enc-inter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    for &(w, h, bit_depth, speed, threads, copies) in &[
        (128usize, 96usize, 8u8, SpeedPreset::Medium, 1usize, false),
        (128usize, 96usize, 10u8, SpeedPreset::Slow, 1usize, false),
        (544usize, 300usize, 8u8, SpeedPreset::Fast, 2usize, false),
        (128usize, 200usize, 8u8, SpeedPreset::Medium, 1usize, true),
    ] {
        let cfg = EncoderConfig::default()
            .with_base_q_idx(55)
            .with_chroma_format(ChromaFormat::Yuv420)
            .with_speed(speed)
            .with_threads(threads);
        let mut seq_enc = SequenceEncoder::new(w as u32, h as u32, cfg).with_keyframe_interval(10);
        let shift = bit_depth - 8;
        let mut obus = Vec::new();
        let mut seq_hdr = Vec::new();
        let mut samples_raw = Vec::new();
        let background = copies.then(|| repeated(w, h, 1));

        for t in 0..6usize {
            let mut y = vec![0u16; w * h];
            let (cw, ch) = (w / 2, h / 2);
            let mut u = vec![0u16; cw * ch];
            let mut v = vec![0u16; cw * ch];
            for row in 0..h {
                for col in 0..w {
                    let square = col.abs_diff(24 + t * 5) < 12 && row.abs_diff(20 + t * 3) < 12;
                    let base = if square {
                        215u16
                    } else if let Some(background) = &background {
                        background[row * w + col]
                    } else {
                        (35 + ((col + t * 2) * 3 + (row + t) * 2) % 150) as u16
                    };
                    y[row * w + col] = base << shift;
                }
            }
            for row in 0..ch {
                for col in 0..cw {
                    u[row * cw + col] = ((110 + (col + row + t) % 24) as u16) << shift;
                    v[row * cw + col] = ((146 - (col + row + t) % 24) as u16) << shift;
                }
            }
            let planes = Planes {
                y: &y,
                chroma: Some((&u, &v)),
                bit_depth,
            };
            let enc = seq_enc.encode_frame(planes).unwrap();
            assert_eq!(enc.is_keyframe, t == 0);
            obus.extend_from_slice(&[0x12, 0x00]); // temporal delimiter
            if t == 0 {
                seq_hdr = enc.sequence_header.clone();
                obus.extend_from_slice(&enc.data);
            } else {
                obus.extend_from_slice(&enc.frame_data);
            }
            samples_raw.push(enc.frame_data);
        }

        let input = dir.join(format!("inter_{w}x{h}_{bit_depth}b.obu"));
        let output = dir.join(format!("inter_{w}x{h}_{bit_depth}b.yuv"));
        std::fs::write(&input, &obus).unwrap();
        let status = Command::new(&bin)
            .args(["--demuxer", "section5", "--quiet", "-i"])
            .arg(&input)
            .arg("-o")
            .arg(&output)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "dav1d failed on {w}x{h} {bit_depth}b inter sequence"
        );
        let theirs = std::fs::read(&output).unwrap();

        let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
        let mut parser = heifer_av1_dec::FrameParser::from_config(&seq_hdr).unwrap();
        let mut ours: Vec<u8> = Vec::new();
        for sample in &samples_raw {
            let frames = parser.parse(sample).unwrap();
            let pic = dec.decode(&frames[0]).unwrap().unwrap();
            for s in pic.planes.into_iter().flatten() {
                if bit_depth == 8 {
                    ours.push(s as u8);
                } else {
                    ours.extend_from_slice(&s.to_le_bytes());
                }
            }
        }
        assert_eq!(
            theirs, ours,
            "dav1d bit-exact mismatch on {w}x{h} {bit_depth}b {speed:?} inter sequence"
        );
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn dav1d_decodes_gop_pyramid() {
    let Some(bin) = std::env::var_os("HEIFER_DAV1D") else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-av1-gop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    for &(w, h, bit_depth, speed, threads) in &[
        (96usize, 64usize, 8u8, SpeedPreset::Medium, 2usize),
        (128usize, 96usize, 10u8, SpeedPreset::Fast, 4usize),
        (400usize, 260usize, 8u8, SpeedPreset::Medium, 4usize),
    ] {
        let shift = bit_depth - 8;
        let (cw, ch) = (w / 2, h / 2);
        let raw: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = (0..10usize)
            .map(|t| {
                let mut y = vec![0u16; w * h];
                let mut u = vec![0u16; cw * ch];
                let mut v = vec![0u16; cw * ch];
                for row in 0..h {
                    for col in 0..w {
                        let sq = col.abs_diff(24 + t * 4) < 14 && row.abs_diff(20 + t * 2) < 12;
                        let base = if sq {
                            215u16
                        } else {
                            (35 + ((col + t * 2) * 3 + (row + t) * 2) % 150) as u16
                        };
                        y[row * w + col] = base << shift;
                    }
                }
                for row in 0..ch {
                    for col in 0..cw {
                        let cval = 110 + ((col + row + t) % 24) as u16;
                        u[row * cw + col] = cval << shift;
                        v[row * cw + col] = (256 - cval) << shift;
                    }
                }
                (y, u, v)
            })
            .collect();
        let planes: Vec<Planes<'_>> = raw
            .iter()
            .map(|(y, u, v)| Planes {
                y,
                chroma: Some((u, v)),
                bit_depth,
            })
            .collect();
        let cfg = EncoderConfig::default()
            .with_base_q_idx(60)
            .with_chroma_format(ChromaFormat::Yuv420)
            .with_speed(speed)
            .with_threads(threads);
        let coded = SequenceEncoder::new(w as u32, h as u32, cfg)
            .with_keyframe_interval(30)
            .encode_gop(&planes)
            .unwrap();
        assert_eq!(coded.len(), 10);

        let mut obus = Vec::new();
        for (i, enc) in coded.iter().enumerate() {
            obus.extend_from_slice(&[0x12, 0x00]); // temporal delimiter
            if i == 0 {
                obus.extend_from_slice(&enc.sequence_header);
            }
            obus.extend_from_slice(&enc.frame_data);
        }
        let input = dir.join(format!("gop_{w}x{h}_{bit_depth}b.obu"));
        let output = dir.join(format!("gop_{w}x{h}_{bit_depth}b.yuv"));
        std::fs::write(&input, &obus).unwrap();
        let status = Command::new(&bin)
            .args(["--demuxer", "section5", "--quiet", "-i"])
            .arg(&input)
            .arg("-o")
            .arg(&output)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "dav1d failed on {w}x{h} {bit_depth}b GOP pyramid"
        );
        let theirs = std::fs::read(&output).unwrap();

        let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
        let mut parser =
            heifer_av1_dec::FrameParser::from_config(&coded[0].sequence_header).unwrap();
        let mut ours: Vec<u8> = Vec::new();
        for enc in &coded {
            let frames = parser.parse(&enc.frame_data).unwrap();
            let mut shown = None;
            for f in frames {
                if let Some(pic) = dec.decode(&f).unwrap() {
                    shown = Some(pic);
                }
            }
            let pic = shown.unwrap();
            for s in pic.planes.into_iter().flatten() {
                if bit_depth == 8 {
                    ours.push(s as u8);
                } else {
                    ours.extend_from_slice(&s.to_le_bytes());
                }
            }
        }
        assert_eq!(
            theirs, ours,
            "dav1d bit-exact mismatch on {w}x{h} {bit_depth}b {speed:?} GOP pyramid"
        );
    }

    std::fs::remove_dir_all(&dir).unwrap();
}
