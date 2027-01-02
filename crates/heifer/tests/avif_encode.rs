//! AVIF encoding: files that heifer reads back, and that libavif's `avifdec` accepts.
//!
//! The `avifdec` check is opt-in: set `HEIFER_AVIFDEC` to an avifdec binary.

use std::process::Command;

#[cfg(any(feature = "hdr", not(feature = "heic-encoder")))]
use heifer::HdrImage;
use heifer::{EncodeCodec, EncodeFormat, EncodeOptions, EncodeSpeed, Image, Options};

fn photo(width: u32, height: u32, alpha: bool) -> Image {
    let mut image = Image::filled(width, height, 8, [0, 0, 0, 255]);
    for (i, p) in image.data.chunks_exact_mut(4).enumerate() {
        let (x, y) = ((i % width as usize) as f64, (i / width as usize) as f64);
        p[0] = (128.0 + 100.0 * (x / 11.0).sin()) as u16;
        p[1] = (128.0 + 90.0 * (y / 7.0).cos()) as u16;
        p[2] = ((x + y) as u16 * 3) % 256;
        if alpha {
            p[3] = if x < f64::from(width) / 2.0 { 255 } else { 40 };
        }
    }
    image.has_alpha = alpha;
    image
}

fn avif() -> EncodeOptions {
    EncodeOptions::new().with_codec(EncodeCodec::Av1)
}

/// Mean absolute difference per channel.
fn difference(a: &Image, b: &Image) -> [f64; 4] {
    let mut sum = [0f64; 4];
    for (p, q) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)) {
        for c in 0..4 {
            sum[c] += (f64::from(p[c]) - f64::from(q[c])).abs();
        }
    }
    sum.map(|s| s / (a.data.len() / 4) as f64)
}

#[test]
fn avif_files_decode_close_to_the_source() {
    for (w, h, alpha) in [
        (64, 48, false),
        (33, 17, true),
        (300, 200, true),
        (1, 1, false),
    ] {
        let image = photo(w, h, alpha);
        let bytes = heifer::encode(&image, &avif().with_quality(90)).unwrap();
        assert_eq!(&bytes[8..12], b"avif");
        let decoded = heifer::decode(&bytes).unwrap();
        assert_eq!((decoded.width, decoded.height), (w, h));
        assert_eq!(decoded.has_alpha, alpha);
        let diff = difference(&image, &decoded);
        // The sawtooth of blue loses most in 4:2:0.
        assert!(diff.iter().all(|&d| d < 6.0), "{w}x{h}: {diff:?}");
        // 4:2:2 preserves horizontal resolution.
        let options = avif().with_quality(90).with_format(EncodeFormat::Ycbcr422);
        let decoded = heifer::decode(&heifer::encode(&image, &options).unwrap()).unwrap();
        let diff = difference(&image, &decoded);
        assert!(diff.iter().all(|&d| d < 5.0), "{w}x{h} 4:2:2: {diff:?}");
        // 4:4:4 keeps it.
        let options = avif().with_quality(90).with_format(EncodeFormat::Ycbcr444);
        let decoded = heifer::decode(&heifer::encode(&image, &options).unwrap()).unwrap();
        let diff = difference(&image, &decoded);
        assert!(diff.iter().all(|&d| d < 2.0), "{w}x{h} 4:4:4: {diff:?}");
    }
}

#[test]
fn thumbnails_start_at_four_megapixels() {
    for (w, h, size) in [(1920, 1080, None), (2560, 1640, Some((320, 205)))] {
        let options = avif().with_speed(EncodeSpeed::Fast);
        let bytes = heifer::encode(&photo(w, h, false), &options).unwrap();
        let thumb = heifer::decode_thumbnail(&bytes).unwrap();
        assert_eq!(thumb.map(|t| (t.width, t.height)), size, "{w}x{h}");
    }
}

#[test]
fn lossless_and_12_bit_and_speeds_round_trip() {
    for alpha in [false, true] {
        let img8 = photo(64, 48, alpha);
        let bytes = heifer::encode(&img8, &avif().with_format(EncodeFormat::Lossless)).unwrap();
        let dec = heifer::decode(&bytes).unwrap();
        assert_eq!(dec.data, img8.data, "8-bit lossless alpha={alpha}");

        let mut img12 = Image::filled(32, 24, 12, [0, 0, 0, 4095]);
        img12.has_alpha = alpha;
        for (i, p) in img12.data.chunks_exact_mut(4).enumerate() {
            let (x, y) = ((i % 32) as u16, (i / 32) as u16);
            p[0] = (x * 120 + y * 5) % 4096;
            p[1] = (y * 150 + x * 9) % 4096;
            p[2] = ((x + y) * 73) % 4096;
            if alpha {
                p[3] = if x < 16 { 4095 } else { 1024 };
            }
        }
        let bytes = heifer::encode(&img12, &avif().with_format(EncodeFormat::Lossless)).unwrap();
        let dec = heifer::decode(&bytes).unwrap();
        assert_eq!(dec.bit_depth, 12);
        assert_eq!(dec.data, img12.data, "12-bit lossless alpha={alpha}");

        let lossy12 = heifer::encode(
            &img12,
            &avif()
                .with_quality(90)
                .with_format(EncodeFormat::Ycbcr422)
                .with_speed(EncodeSpeed::Slow),
        )
        .unwrap();
        let dec12 = heifer::decode(&lossy12).unwrap();
        assert_eq!(dec12.bit_depth, 12);
        let diff = difference(&img12, &dec12);
        assert!(diff.iter().all(|&d| d < 35.0), "12-bit 4:2:2: {diff:?}");
    }

    let img = photo(64, 64, false);
    for speed in [
        EncodeSpeed::Fast,
        EncodeSpeed::Medium,
        EncodeSpeed::Thorough,
        EncodeSpeed::Slow,
    ] {
        let bytes = heifer::encode(&img, &avif().with_quality(80).with_speed(speed)).unwrap();
        let dec = heifer::decode(&bytes).unwrap();
        let diff = difference(&img, &dec);
        assert!(diff.iter().all(|&d| d < 7.0), "{speed:?}: {diff:?}");
    }
}

#[test]
fn ycbcr444_costs_more_than_420() {
    let image = photo(128, 128, false);
    let yuv420 = heifer::encode(&image, &avif()).unwrap();
    let yuv444 = heifer::encode(&image, &avif().with_format(EncodeFormat::Ycbcr444)).unwrap();
    assert!(yuv420.len() < yuv444.len());
}

#[test]
fn quality_trades_size_for_fidelity() {
    let image = photo(128, 128, false);
    let small = heifer::encode(&image, &avif().with_quality(20)).unwrap();
    let large = heifer::encode(&image, &avif().with_quality(95)).unwrap();
    assert!(small.len() < large.len());
}

#[cfg(feature = "hdr")]
#[test]
fn hdr_gain_map_avif_round_trips() {
    let base = photo(64, 48, false);
    let mut hdr_data = vec![0.0f32; 64 * 48 * 3];
    for (i, rgb) in hdr_data.chunks_exact_mut(3).enumerate() {
        let p = &base.data[i * 4..i * 4 + 3];
        let x = i % 64;
        let gain = if x >= 32 { 2.5f32 } else { 1.0f32 };
        for (c, &s) in rgb.iter_mut().zip(p) {
            let v = (f32::from(s) / 255.0).powf(2.2);
            *c = v * gain;
        }
    }
    let hdr = HdrImage::new(64, 48, 4.0, hdr_data);
    let bytes = heifer::encode_hdr(&base, &hdr, &avif().with_quality(90)).unwrap();
    assert_eq!(&bytes[8..12], b"avif");
    let decoded_base = heifer::decode(&bytes).unwrap();
    assert_eq!((decoded_base.width, decoded_base.height), (64, 48));
    let decoded_hdr = heifer::decode_hdr(&bytes).unwrap();
    assert_eq!((decoded_hdr.width, decoded_hdr.height), (64, 48));
    assert!((decoded_hdr.headroom - 4.0).abs() < 0.25);
    assert!(heifer::read_gain_map(&bytes).unwrap().is_some());
    // Highlight half must be strictly brighter than SDR half.
    let left: f32 = decoded_hdr.data[..3 * 32].iter().sum::<f32>();
    let right: f32 = decoded_hdr.data[3 * 32..3 * 64].iter().sum::<f32>();
    assert!(right > left * 1.3, "left={left} right={right}");

    if let Some(bin) = std::env::var_os("HEIFER_AVIFDEC") {
        let dir = std::env::temp_dir().join(format!("heifer-avif-hdr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (input, output) = (dir.join("hdr.avif"), dir.join("hdr.png"));
        std::fs::write(&input, &bytes).unwrap();
        let status = Command::new(&bin)
            .arg(&input)
            .arg(&output)
            .status()
            .unwrap();
        assert!(status.success(), "avifdec failed on HDR AVIF");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn avif_sequence_with_alpha_round_trips() {
    let mut frames = Vec::new();
    for shift in [0usize, 5, 11] {
        let mut img = photo(48, 32, true);
        for (i, p) in img.data.chunks_exact_mut(4).enumerate() {
            let x = i % 48;
            p[0] = p[0].saturating_add((shift * 4) as u16).min(255);
            p[3] = if x + shift < 24 { 255 } else { 40 };
        }
        frames.push(img);
    }
    let durations = [0.05, 0.1, 0.15];
    let opts = avif().with_speed(EncodeSpeed::Fast).with_quality(85);
    let bytes = heifer::encode_sequence(&frames, &durations, &opts).unwrap();

    let file = heifer_isobmff::HeifFile::parse(&bytes).unwrap();
    assert_eq!(file.file_type.major_brand, heifer_isobmff::FourCC(*b"avis"));
    let info = heifer::read_sequence(&bytes).unwrap().unwrap();
    assert_eq!((info.width, info.height), (48, 32));
    assert_eq!(info.frames.len(), 3);
    assert!(info.frames[0].keyframe);
    assert!(info.frames[1..].iter().all(|f| !f.keyframe));
    for (f, &d) in info.frames.iter().zip(&durations) {
        assert!((f.duration - d).abs() < 0.002);
    }

    let decoded_1t: Vec<Image> =
        heifer::decode_sequence_with_options(&bytes, &Options::new().with_max_threads(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    let decoded_mt: Vec<Image> =
        heifer::decode_sequence_with_options(&bytes, &Options::new().with_max_threads(4))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    assert_eq!(decoded_1t.len(), 3);
    assert_eq!(decoded_mt, decoded_1t);
    for (idx, (orig, dec)) in frames.iter().zip(&decoded_1t).enumerate() {
        let diff = difference(orig, dec);
        assert!(diff[0] < 6.0 && diff[3] < 6.0, "frame {idx} diff {diff:?}");
        let single = heifer::decode_sequence_frame(&bytes, idx).unwrap();
        assert_eq!(single, *dec);
    }

    let (sized, _) =
        heifer::encode_sequence_to_size(&frames, &durations, bytes.len() + 2048, &opts).unwrap();
    assert!(sized.len() <= bytes.len() + 2048);
    assert_eq!(
        heifer::read_sequence(&sized).unwrap().unwrap().frames.len(),
        3
    );
}

#[test]
fn avif_sequence_inter_frames_round_trip() {
    let mut frames = Vec::new();
    for t in 0..5usize {
        let mut img = photo(64, 48, false);
        // Shift a highlight slightly across frames so motion vectors & inter skips activate.
        for y in 12..28 {
            for x in (10 + t * 2)..(26 + t * 2) {
                let idx = (y * 64 + x) * 4;
                img.data[idx] = 230;
                img.data[idx + 1] = 200;
                img.data[idx + 2] = 90;
            }
        }
        frames.push(img);
    }
    let durations = [0.08; 5];
    let opts_inter = avif().with_speed(EncodeSpeed::Medium).with_quality(80);
    let opts_intra = opts_inter.with_keyframe_interval(1);

    let inter_bytes = heifer::encode_sequence(&frames, &durations, &opts_inter).unwrap();
    let intra_bytes = heifer::encode_sequence(&frames, &durations, &opts_intra).unwrap();
    assert!(
        inter_bytes.len() < intra_bytes.len(),
        "inter .avis ({}) should be smaller than intra-only .avis ({})",
        inter_bytes.len(),
        intra_bytes.len()
    );

    let info = heifer::read_sequence(&inter_bytes).unwrap().unwrap();
    assert_eq!(info.frames.len(), 5);
    assert!(info.frames[0].keyframe);
    assert!(info.frames[1..].iter().all(|f| !f.keyframe));

    let dec_1t: Vec<Image> =
        heifer::decode_sequence_with_options(&inter_bytes, &Options::new().with_max_threads(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    let dec_mt: Vec<Image> =
        heifer::decode_sequence_with_options(&inter_bytes, &Options::new().with_max_threads(4))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    assert_eq!(dec_1t.len(), 5);
    assert_eq!(dec_mt, dec_1t);
    for (idx, (orig, dec)) in frames.iter().zip(&dec_1t).enumerate() {
        let diff = difference(orig, dec);
        assert!(diff[0] < 8.0, "frame {idx} diff {diff:?}");
        assert_eq!(
            heifer::decode_sequence_frame(&inter_bytes, idx).unwrap(),
            *dec
        );
    }
}

#[test]
fn avifenc_inter_avis_decodes_cleanly() {
    let Some(avifenc) = std::env::var_os("HEIFER_AVIFENC").or_else(|| {
        let p = std::path::Path::new("/opt/homebrew/bin/avifenc");
        (std::env::var_os("HEIFER_AVIFDEC").is_some() && p.exists())
            .then(|| p.as_os_str().to_os_string())
    }) else {
        eprintln!("HEIFER_AVIFDEC/HEIFER_AVIFENC not set, skipping inter .avis check");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-inter-avis-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (w, h) = (64usize, 48usize);
    for bit_depth in [8u8, 10u8] {
        let mut y4m = if bit_depth == 8 {
            format!("YUV4MPEG2 W{w} H{h} F10:1 Ip A0:0 C420jpeg\n").into_bytes()
        } else {
            format!("YUV4MPEG2 W{w} H{h} F10:1 Ip A0:0 C420p10\n").into_bytes()
        };
        let cw = w / 2;
        let ch = h / 2;
        for t in 0..6usize {
            y4m.extend_from_slice(b"FRAME\n");
            for y in 0..h {
                for x in 0..w {
                    let dx = x.abs_diff(12 + t * 6);
                    let dy = y.abs_diff(12 + t * 3);
                    let v = if dx < 7 && dy < 7 {
                        210u16
                    } else {
                        (30 + (x * 2 + y * 3 + t * 4) % 160) as u16
                    };
                    if bit_depth == 8 {
                        y4m.push(v as u8);
                    } else {
                        y4m.extend_from_slice(&(v << 2).to_le_bytes());
                    }
                }
            }
            for _ in 0..(cw * ch) {
                if bit_depth == 8 {
                    y4m.push(110);
                } else {
                    y4m.extend_from_slice(&440u16.to_le_bytes());
                }
            }
            for _ in 0..(cw * ch) {
                if bit_depth == 8 {
                    y4m.push(148);
                } else {
                    y4m.extend_from_slice(&592u16.to_le_bytes());
                }
            }
        }
        let inp = dir.join(format!("in_{bit_depth}.y4m"));
        let avis = dir.join(format!("inter_{bit_depth}.avis"));
        std::fs::write(&inp, &y4m).unwrap();
        let status = Command::new(&avifenc)
            .args(["--fps", "10", "-s", "6", "-q", "70", "-k", "10"])
            .arg(&inp)
            .arg(&avis)
            .status()
            .unwrap();
        assert!(status.success(), "avifenc failed ({bit_depth}-bit)");
        let bytes = std::fs::read(&avis).unwrap();
        let info = heifer::read_sequence(&bytes).unwrap().unwrap();
        assert_eq!((info.width, info.height, info.frames.len()), (64, 48, 6));
        assert!(
            info.frames.iter().skip(1).any(|f| !f.keyframe),
            "expected at least one predicted inter frame in {bit_depth}-bit .avis"
        );
        let dec_1t: Vec<Image> =
            heifer::decode_sequence_with_options(&bytes, &Options::new().with_max_threads(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
        let dec_mt: Vec<Image> =
            heifer::decode_sequence_with_options(&bytes, &Options::new().with_max_threads(4))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
        assert_eq!(dec_1t.len(), 6);
        assert_eq!(dec_mt, dec_1t);
        for (idx, frame) in dec_1t.iter().enumerate() {
            let single = heifer::decode_sequence_frame(&bytes, idx).unwrap();
            assert_eq!(single, *frame);
            // Verify moving bright square appears around (12 + idx*6, 12 + idx*3).
            let cx = 12 + idx * 6;
            let cy = 12 + idx * 3;
            let rgb = frame.to_rgba8();
            let px = rgb[(cy * w + cx) * 4];
            assert!(
                px > 160,
                "frame {idx} ({bit_depth}b) bright block sample={px}"
            );
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn avifdec_reads_the_files() {
    let Some(bin) = std::env::var_os("HEIFER_AVIFDEC") else {
        eprintln!("HEIFER_AVIFDEC not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-avif-encode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (w, h, alpha, format, bit_depth, speed) in [
        (
            64,
            48,
            false,
            EncodeFormat::Ycbcr420,
            8u8,
            EncodeSpeed::Fast,
        ),
        (33, 17, true, EncodeFormat::Ycbcr420, 8, EncodeSpeed::Medium),
        (64, 48, true, EncodeFormat::Ycbcr422, 8, EncodeSpeed::Medium),
        (64, 48, false, EncodeFormat::Lossless, 8, EncodeSpeed::Fast),
        (32, 24, true, EncodeFormat::Lossless, 12, EncodeSpeed::Fast),
        (64, 48, false, EncodeFormat::Ycbcr422, 12, EncodeSpeed::Slow),
        (700, 600, true, EncodeFormat::Ycbcr420, 8, EncodeSpeed::Fast),
        (33, 17, true, EncodeFormat::Ycbcr444, 8, EncodeSpeed::Slow),
        (
            700,
            600,
            false,
            EncodeFormat::Ycbcr444,
            8,
            EncodeSpeed::Fast,
        ),
    ] {
        let mut img = photo(w, h, alpha);
        if bit_depth == 12 {
            img.bit_depth = 12;
            for p in &mut img.data {
                *p <<= 4;
            }
        }
        let options = avif().with_format(format).with_speed(speed);
        let bytes = heifer::encode(&img, &options).unwrap();
        let (input, output) = (dir.join("in.avif"), dir.join("out.png"));
        std::fs::write(&input, &bytes).unwrap();
        let status = Command::new(&bin)
            .arg(&input)
            .arg(&output)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "avifdec failed on {w}x{h} {bit_depth}b {format:?} {speed:?}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn avif_sequence_gop_pyramid_and_alpha_round_trip() {
    let (w, h) = (96usize, 64usize);
    let frames: Vec<Image> = (0..10usize)
        .map(|t| {
            let mut img = photo(w as u32, h as u32, true);
            for y in 16..36 {
                for x in (14 + t * 3)..(34 + t * 3) {
                    let idx = (y * w + x) * 4;
                    img.data[idx] = 235;
                    img.data[idx + 1] = 195;
                    img.data[idx + 2] = 75;
                    img.data[idx + 3] = 220;
                }
            }
            img
        })
        .collect();
    let durations = [0.05; 10];
    let opts_gop = avif()
        .with_speed(EncodeSpeed::Medium)
        .with_quality(75)
        .with_max_threads(4);
    let opts_intra = opts_gop.with_keyframe_interval(1);

    let gop_bytes = heifer::encode_sequence(&frames, &durations, &opts_gop).unwrap();
    let intra_bytes = heifer::encode_sequence(&frames, &durations, &opts_intra).unwrap();
    assert!(
        gop_bytes.len() * 2 < intra_bytes.len(),
        "10-frame GOP pyramid .avis ({}) should be well under half intra .avis ({})",
        gop_bytes.len(),
        intra_bytes.len()
    );

    let info = heifer::read_sequence(&gop_bytes).unwrap().unwrap();
    assert_eq!(info.frames.len(), 10);
    assert!(info.frames[0].keyframe);
    assert!(info.frames[1..].iter().all(|f| !f.keyframe));

    let dec_1t: Vec<Image> =
        heifer::decode_sequence_with_options(&gop_bytes, &Options::new().with_max_threads(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    let dec_4t: Vec<Image> =
        heifer::decode_sequence_with_options(&gop_bytes, &Options::new().with_max_threads(4))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    assert_eq!(dec_1t.len(), 10);
    assert_eq!(dec_4t, dec_1t);
    for (idx, (orig, dec)) in frames.iter().zip(&dec_1t).enumerate() {
        let diff = difference(orig, dec);
        assert!(diff[0] < 9.0, "frame {idx} diff {diff:?}");
        assert_eq!(
            heifer::decode_sequence_frame(&gop_bytes, idx).unwrap(),
            *dec
        );
    }

    if let Some(bin) = std::env::var_os("HEIFER_AVIFDEC") {
        let dir = std::env::temp_dir().join(format!("heifer-avis-gop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let avis = dir.join("gop.avis");
        let y4m = dir.join("all.y4m");
        std::fs::write(&avis, &gop_bytes).unwrap();
        let status = Command::new(&bin)
            .args(["--index", "9"])
            .arg(&avis)
            .arg(&y4m)
            .status()
            .unwrap();
        assert!(status.success(), "avifdec failed on 10-frame GOP .avis");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(not(feature = "heic-encoder"))]
#[test]
fn hevc_encoding_is_refused_without_encoder_feature() {
    let image = photo(32, 24, false);
    let rgba = image.to_rgba8();
    let hdr = HdrImage::new(32, 24, 4.0, vec![1.0; 32 * 24 * 3]);
    let default = EncodeOptions::new();
    for result in [
        heifer::encode(&image, &default),
        heifer::encode_rgba8(32, 24, &rgba, &default),
        heifer::encode_sequence(std::slice::from_ref(&image), &[0.1], &default),
    ] {
        match result {
            Err(heifer::Error::Unsupported(msg)) => {
                assert!(msg.contains("heic-encoder"), "unexpected message: {msg}");
            }
            other => panic!("expected Unsupported error, got {other:?}"),
        }
    }
    let expected_hdr = if cfg!(feature = "hdr") {
        "heic-encoder"
    } else {
        "hdr"
    };
    match heifer::encode_hdr(&image, &hdr, &default) {
        Err(heifer::Error::Unsupported(msg)) => {
            assert!(msg.contains(expected_hdr), "unexpected message: {msg}");
        }
        other => panic!("expected Unsupported error, got {other:?}"),
    }
    assert!(heifer::encode(&image, &avif()).is_ok());
}
