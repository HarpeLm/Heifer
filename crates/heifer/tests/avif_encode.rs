//! AVIF encoding: files that heifer reads back, and that libavif's `avifdec` accepts.
//!
//! The `avifdec` check is opt-in: set `HEIFER_AVIFDEC` to an avifdec binary.

use std::process::Command;

use heifer::{EncodeCodec, EncodeFormat, EncodeOptions, Error, Image};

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
        // 4:4:4 keeps it.
        let options = avif().with_quality(90).with_format(EncodeFormat::Ycbcr444);
        let decoded = heifer::decode(&heifer::encode(&image, &options).unwrap()).unwrap();
        let diff = difference(&image, &decoded);
        assert!(diff.iter().all(|&d| d < 2.0), "{w}x{h} 4:4:4: {diff:?}");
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

#[test]
fn unsupported_avif_features_are_errors() {
    let image = photo(16, 16, false);
    let options = avif().with_format(EncodeFormat::Lossless);
    assert!(matches!(
        heifer::encode(&image, &options),
        Err(Error::Unsupported(_))
    ));
    let frames = [image.clone(), image];
    assert!(matches!(
        heifer::encode_sequence(&frames, &[0.1, 0.1], &avif()),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn avifdec_reads_the_files() {
    let Some(bin) = std::env::var_os("HEIFER_AVIFDEC") else {
        eprintln!("HEIFER_AVIFDEC not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-avif-encode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (w, h, alpha, format) in [
        (64, 48, false, EncodeFormat::Ycbcr420),
        (33, 17, true, EncodeFormat::Ycbcr420),
        (700, 600, true, EncodeFormat::Ycbcr420),
        (33, 17, true, EncodeFormat::Ycbcr444),
        (700, 600, false, EncodeFormat::Ycbcr444),
    ] {
        let options = avif().with_format(format);
        let bytes = heifer::encode(&photo(w, h, alpha), &options).unwrap();
        let (input, output) = (dir.join("in.avif"), dir.join("out.png"));
        std::fs::write(&input, &bytes).unwrap();
        let status = Command::new(&bin)
            .arg(&input)
            .arg(&output)
            .status()
            .unwrap();
        assert!(status.success(), "avifdec failed on {w}x{h} {format:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
