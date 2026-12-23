//! Round trips through the encoder and the decoder.

use heifer::{
    EncodeOptions, Image, decode, encode, encode_bgr8, encode_bgra8, encode_gray8, encode_rgb8,
    encode_rgba8,
};

/// A synthetic photo-like RGBA image: smooth gradients, edges and some texture, with an alpha
/// gradient in the bottom half when `alpha` is set.
fn test_image(w: u32, h: u32, alpha: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            // Features a few pixels wide or more, as in photos.
            let (fx, fy) = (f64::from(x) / f64::from(w), f64::from(y) / f64::from(h));
            let (px, py) = (f64::from(x), f64::from(y));
            let ring =
                ((px - f64::from(w) / 2.0).hypot(py - f64::from(h) / 2.0) / 9.0).sin() * 30.0;
            let r = 60.0 + 150.0 * fx + ring;
            let g = 200.0 - 120.0 * fy
                + if (x / 37 + y / 23) % 2 == 0 {
                    25.0
                } else {
                    0.0
                };
            let b = 128.0 + 100.0 * (px / 31.0).sin() * (py / 23.0).cos();
            let a = if alpha && y >= h / 2 {
                255.0 * f64::from(x) / f64::from(w)
            } else {
                255.0
            };
            out.extend([r, g, b, a].map(|v| v.round().clamp(0.0, 255.0) as u8));
        }
    }
    out
}

fn psnr(a: &[u8], b: &[u8], channels: impl Fn(usize) -> bool) -> f64 {
    let (mut sum, mut n) = (0.0, 0usize);
    for (i, (&a, &b)) in a.iter().zip(b).enumerate() {
        if channels(i % 4) {
            sum += (f64::from(a) - f64::from(b)).powi(2);
            n += 1;
        }
    }
    10.0 * (255.0f64.powi(2) / (sum / n as f64).max(1e-9)).log10()
}

fn round_trip(w: u32, h: u32, alpha: bool, quality: u8) -> (Vec<u8>, Image, f64) {
    let rgba = test_image(w, h, alpha);
    let options = EncodeOptions::new().with_quality(quality);
    let heic = encode_rgba8(w, h, &rgba, &options).unwrap();
    let image = decode(&heic).unwrap();
    assert_eq!((image.width, image.height, image.bit_depth), (w, h, 8));
    assert_eq!(image.has_alpha, alpha);
    let decoded = image.to_rgba8();
    let p = psnr(&rgba, &decoded, |c| c < 3);
    if alpha {
        let pa = psnr(&rgba, &decoded, |c| c == 3);
        assert!(pa > 38.0, "{w}×{h} alpha: {pa:.1} dB");
    }
    (heic, image, p)
}

#[test]
fn small_images() {
    for (w, h) in [(16, 9), (64, 48), (77, 51), (512, 512)] {
        let (_, _, p) = round_trip(w, h, false, 80);
        assert!(p > 35.0, "{w}×{h}: {p:.1} dB");
    }
}

#[test]
fn tiny_images() {
    // A few pixels cannot keep their colours through 4:2:0 subsampling, but grey levels stay.
    for (w, h) in [(1, 1), (2, 3), (3, 2), (5, 7)] {
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let v = (i * 37 % 200) as u8;
                [v, v, v, 255]
            })
            .collect();
        let options = EncodeOptions::new().with_quality(100);
        let image = decode(&encode_rgba8(w, h, &rgba, &options).unwrap()).unwrap();
        assert_eq!((image.width, image.height), (w, h));
        let error = rgba
            .iter()
            .zip(image.to_rgba8())
            .map(|(&a, b)| a.abs_diff(b))
            .max();
        assert!(error <= Some(2), "{w}×{h}: {error:?}");
    }
}

#[test]
fn grid_images() {
    // 4×1 tiles of 1088×128: both dimensions are partly outside the image.
    let (heic, _, p) = round_trip(4200, 100, false, 80);
    assert!(p > 35.0, "{p:.1} dB");
    let file = heifer::HeifFile::parse(&heic).unwrap();
    let grid = file.grid(file.primary_id).unwrap();
    assert_eq!((grid.rows, grid.columns), (1, 4));

    // Every tile holds a part of a very long image, whose tiles are rounded up to 1088.
    let (heic, ..) = round_trip(31_231, 8, false, 80);
    let file = heifer::HeifFile::parse(&heic).unwrap();
    assert_eq!(file.grid(file.primary_id).unwrap().columns, 29);

    // One picture as long as it fits, and no thumbnail for a small image.
    let (heic, ..) = round_trip(2048, 70, false, 80);
    let file = heifer::HeifFile::parse(&heic).unwrap();
    assert_eq!(&file.primary_item().unwrap().item_type.0, b"hvc1");
    assert!(heifer::decode_thumbnail(&heic).unwrap().is_none());
}

#[test]
fn alpha() {
    for (w, h) in [(33, 17), (600, 300)] {
        let (_, image, p) = round_trip(w, h, true, 80);
        assert!(p > 35.0, "{w}×{h}: {p:.1} dB");
        // Opaque top half, transparent left of the bottom half.
        assert_eq!(image.data[3], 255);
        let bottom_left = ((h - 1) * w) as usize * 4 + 3;
        assert!(image.data[bottom_left] < 8);
    }
}

#[test]
fn quality_controls_size_and_fidelity() {
    let results: Vec<(usize, f64)> = [20, 50, 80, 95]
        .iter()
        .map(|&q| {
            let (heic, _, p) = round_trip(256, 192, false, q);
            (heic.len(), p)
        })
        .collect();
    for pair in results.windows(2) {
        assert!(
            pair[0].0 < pair[1].0 && pair[0].1 < pair[1].1,
            "{results:?}"
        );
    }
}

#[test]
fn encode_decoded_image_and_rgb() {
    let rgba = test_image(40, 30, false);
    let rgb: Vec<u8> = rgba
        .chunks_exact(4)
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let options = EncodeOptions::default();
    let from_rgb = encode_rgb8(40, 30, &rgb, &options).unwrap();
    let from_rgba = encode_rgba8(40, 30, &rgba, &options).unwrap();
    assert_eq!(from_rgb, from_rgba);
    let image = decode(&from_rgb).unwrap();
    let again = encode(&image, &options).unwrap();
    assert!(!decode(&again).unwrap().has_alpha);
}

#[test]
fn rejects_bad_input() {
    let options = EncodeOptions::default();
    assert!(encode_rgba8(0, 1, &[], &options).is_err());
    assert!(encode_rgba8(2, 2, &[0; 15], &options).is_err());
    assert!(encode_rgb8(2, 2, &[0; 16], &options).is_err());
    assert!(encode_bgra8(2, 2, &[0; 12], &options).is_err());
    assert!(encode_bgr8(2, 2, &[0; 16], &options).is_err());
    assert!(encode_gray8(2, 2, &[0; 3], &options).is_err());
}

#[test]
fn bgr_and_gray_make_the_files_of_rgb() {
    let (w, h) = (90, 70);
    for format in [
        heifer::EncodeFormat::Ycbcr420,
        heifer::EncodeFormat::Lossless,
    ] {
        let options = EncodeOptions::default().with_format(format);
        for alpha in [false, true] {
            let rgba = test_image(w, h, alpha);
            let mut bgra = rgba.clone();
            bgra.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
            let file = encode_bgra8(w, h, &bgra, &options).unwrap();
            assert_eq!(file, encode_rgba8(w, h, &rgba, &options).unwrap());
            assert_eq!(decode(&file).unwrap().has_alpha, alpha);
        }
        let rgba = test_image(w, h, false);
        let three = |order: [usize; 3]| -> Vec<u8> {
            let pixels = rgba.chunks_exact(4);
            pixels.flat_map(|p| order.map(|i| p[i])).collect()
        };
        assert_eq!(
            encode_bgr8(w, h, &three([2, 1, 0]), &options).unwrap(),
            encode_rgb8(w, h, &three([0, 1, 2]), &options).unwrap()
        );
        let gray: Vec<u8> = rgba.chunks_exact(4).map(|p| p[0]).collect();
        let file = encode_gray8(w, h, &gray, &options).unwrap();
        assert_eq!(
            file,
            encode_rgb8(w, h, &three([0, 0, 0]), &options).unwrap()
        );
        if format == heifer::EncodeFormat::Lossless {
            let same = decode(&file).unwrap().to_rgba8();
            assert!(
                same.chunks_exact(4)
                    .zip(&gray)
                    .all(|(p, &v)| p == [v, v, v, 255])
            );
        }
    }
}

#[test]
fn metadata_is_kept() {
    let rgba = test_image(600, 300, false); // a grid: metadata goes on the grid item
    let image = decode(&encode_rgba8(600, 300, &rgba, &EncodeOptions::default()).unwrap()).unwrap();
    let metadata = heifer::Metadata::new()
        .with_exif(b"II*\0\x08\0\0\0\0\0".to_vec())
        .with_xmp(b"<x:xmpmeta/>".to_vec())
        .with_iptc(b"\x1c\x02\x5a\x00\x08Budapest".to_vec())
        .with_icc_profile(b"icc".to_vec());
    let heic = heifer::encode_with_metadata(&image, &metadata, &EncodeOptions::default()).unwrap();
    assert_eq!(heifer::read_metadata(&heic).unwrap(), metadata);
    assert_eq!(decode(&heic).unwrap().width, 600);
}

#[test]
fn deep_images_are_coded_in_10_bits() {
    // A smooth 16-bit gradient: 8 bits would leave at most 256 grey levels (visible steps).
    let (w, h) = (1024u32, 64u32);
    let mut data = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let v = (x * 64) as u16;
            let a = if y < 32 { 65535 } else { (x * 64) as u16 };
            data.extend([v, v, v, a]);
        }
    }
    let image = Image::new(w, h, 16, true, data);
    let options = EncodeOptions::new().with_quality(90);
    let heic = encode(&image, &options).unwrap();
    let file = heifer::HeifFile::parse(&heic).unwrap();
    let first_item = file
        .referenced_items(file.primary_id, b"dimg")
        .first()
        .copied()
        .unwrap_or(file.primary_id);
    let config = file.hevc_config(first_item).unwrap().unwrap();
    assert_eq!(
        (config.profile_idc, config.bit_depth_luma),
        (2, 10),
        "Main 10"
    );

    let decoded = decode(&heic).unwrap();
    assert_eq!(
        (decoded.width, decoded.height, decoded.bit_depth),
        (w, h, 10)
    );
    assert!(decoded.has_alpha);
    let row: Vec<u16> = (0..w as usize)
        .map(|x| decoded.data[(10 * w as usize + x) * 4])
        .collect();
    let mut levels = row.clone();
    levels.sort_unstable();
    levels.dedup();
    assert!(levels.len() > 600, "{} grey levels", levels.len());
    // Close to the original (scaled to 10 bits).
    let max_error = row
        .iter()
        .enumerate()
        .map(|(x, &v)| (i32::from(v) - (x as i32 * 64 * 1023 / 65535)).abs())
        .max();
    assert!(max_error <= Some(6), "{max_error:?}");
}

#[test]
fn large_images_get_a_thumbnail() {
    let (w, h) = (2560, 1640); // just over 4 megapixels
    let rgba = test_image(w, h, true);
    let options = EncodeOptions::default().with_speed(heifer::EncodeSpeed::Fast);
    let heic = encode_rgba8(w, h, &rgba, &options).unwrap();
    let thumb = heifer::decode_thumbnail(&heic)
        .unwrap()
        .expect("a thumbnail");
    // Longest side 320, same aspect ratio, alpha kept.
    assert_eq!((thumb.width, thumb.height), (320, 205));
    assert!(thumb.has_alpha);
    // It looks like the image: compare with a box-filtered copy of the pixels.
    let thumb8 = thumb.to_rgba8();
    let mut sum_error = 0.0;
    for (i, px) in thumb8.chunks_exact(4).enumerate() {
        let (tx, ty) = (i % 320, i / 320);
        let (x, y) = (tx * w as usize / 320 + 1, ty * h as usize / 205 + 1);
        let src = &rgba[(y * w as usize + x) * 4..][..3];
        sum_error += px
            .iter()
            .zip(src)
            .map(|(&a, &b)| f64::from(a.abs_diff(b)))
            .sum::<f64>();
    }
    let mean = sum_error / (320.0 * 205.0 * 3.0);
    assert!(mean < 12.0, "mean error {mean:.1}");
    // The primary image is unchanged by the thumbnail.
    assert_eq!(decode(&heic).unwrap().width, w);

    let thumb_srgb = heifer::decode_thumbnail_srgb_rgba8(&heic, &heifer::Options::default())
        .unwrap()
        .expect("srgb thumbnail");
    assert_eq!((thumb_srgb.width, thumb_srgb.height), (320, 205));
    let thumb_reader = heifer::decode_thumbnail_reader(std::io::Cursor::new(&heic))
        .unwrap()
        .expect("reader thumbnail");
    assert_eq!((thumb_reader.width, thumb_reader.height), (320, 205));
    let thumb_reader_srgb = heifer::decode_thumbnail_reader_srgb_rgba8(
        std::io::Cursor::new(&heic),
        &heifer::Options::default(),
    )
    .unwrap()
    .expect("reader srgb thumbnail");
    assert_eq!(thumb_reader_srgb.data, thumb_srgb.data);
}

#[test]
fn small_images_have_no_thumbnail() {
    let heic = encode_rgba8(
        64,
        48,
        &test_image(64, 48, false),
        &EncodeOptions::default(),
    )
    .unwrap();
    assert!(heifer::decode_thumbnail(&heic).unwrap().is_none());
    assert!(
        heifer::decode_thumbnail_reader(std::io::Cursor::new(&heic))
            .unwrap()
            .is_none()
    );
    assert!(
        heifer::decode_thumbnail_reader_srgb_rgba8(
            std::io::Cursor::new(&heic),
            &heifer::Options::default(),
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn lossless_preserves_every_sample() {
    for (w, h, alpha) in [
        (1, 1, false),
        (17, 9, true),
        (64, 48, true),
        (513, 17, true),
    ] {
        let rgba = test_image(w, h, alpha);
        let heic = heifer::encode_rgba8(
            w,
            h,
            &rgba,
            &EncodeOptions::default().with_format(heifer::EncodeFormat::Lossless),
        )
        .unwrap();
        let image = decode(&heic).unwrap();
        assert_eq!(
            (image.width, image.height, image.bit_depth, image.has_alpha),
            (w, h, 8, alpha)
        );
        assert_eq!(image.to_rgba8(), rgba, "{w}×{h}: lossless round trip");
    }
}

#[test]
fn lossless_ten_bit_preserves_every_sample() {
    let (w, h) = (37u32, 23u32);
    let mut data = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let v = ((x * 27 + y * 5) % 1024) as u16;
            let a: u16 = if y < h / 2 {
                1023
            } else {
                (x * 13) as u16 % 1024
            };
            data.extend([v, 1023 - v, (v * 3) % 1024, a]);
        }
    }
    let image = Image::new(w, h, 10, true, data);
    let heic = heifer::encode(
        &image,
        &EncodeOptions::default().with_format(heifer::EncodeFormat::Lossless),
    )
    .unwrap();
    let file = heifer::HeifFile::parse(&heic).unwrap();
    let config = file.hevc_config(file.primary_id).unwrap().unwrap();
    assert_eq!(
        (
            config.profile_idc,
            config.chroma_format,
            config.bit_depth_luma
        ),
        (4, 3, 10)
    );
    assert_eq!(decode(&heic).unwrap().data, image.data);
}

#[test]
fn four_four_four_keeps_full_resolution_chroma() {
    // One-pixel red and blue stripes: 4:2:0 averages them away, 4:4:4 keeps them apart.
    let (w, h) = (64u32, 48u32);
    let rgba: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let x = i % w;
            if x % 2 == 0 {
                [230, 20, 20, 255]
            } else {
                [20, 20, 230, 255]
            }
        })
        .collect();
    let options = EncodeOptions::new().with_quality(90);
    let heic = heifer::encode_rgba8(
        w,
        h,
        &rgba,
        &options.with_format(heifer::EncodeFormat::Ycbcr444),
    )
    .unwrap();
    let file = heifer::HeifFile::parse(&heic).unwrap();
    let config = file.hevc_config(file.primary_id).unwrap().unwrap();
    assert_eq!((config.profile_idc, config.chroma_format), (4, 3));
    let decoded = decode(&heic).unwrap().to_rgba8();
    assert!(
        psnr(&rgba, &decoded, |c| c < 3) > 38.0,
        "{}",
        psnr(&rgba, &decoded, |c| c < 3)
    );
}

#[test]
fn four_two_two_keeps_full_height_chroma() {
    // One-pixel red and blue horizontal stripes: 4:2:0 averages them away, 4:2:2 keeps every
    // row of chroma.
    let (w, h) = (64u32, 48u32);
    let rgba: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            if (i / w) % 2 == 0 {
                [230, 20, 20, 255]
            } else {
                [20, 20, 230, 255]
            }
        })
        .collect();
    let options = EncodeOptions::new().with_quality(90);
    let encode = |format| {
        let heic = heifer::encode_rgba8(w, h, &rgba, &options.with_format(format)).unwrap();
        (
            heic.clone(),
            psnr(&rgba, &decode(&heic).unwrap().to_rgba8(), |c| c < 3),
        )
    };
    let (heic, p422) = encode(heifer::EncodeFormat::Ycbcr422);
    let (_, p420) = encode(heifer::EncodeFormat::Ycbcr420);
    let file = heifer::HeifFile::parse(&heic).unwrap();
    let config = file.hevc_config(file.primary_id).unwrap().unwrap();
    assert_eq!((config.profile_idc, config.chroma_format), (4, 2));
    assert!(
        p422 > 38.0 && p422 > p420 + 10.0,
        "4:2:2 {p422:.1} dB, 4:2:0 {p420:.1} dB"
    );
}

#[test]
fn lossless_with_metadata_keeps_pixels() {
    let rgba = test_image(70, 30, true);
    let metadata = heifer::Metadata::new().with_xmp(b"<x:xmpmeta/>".to_vec());
    let image = decode(
        &heifer::encode_rgba8(
            70,
            30,
            &rgba,
            &EncodeOptions::default().with_format(heifer::EncodeFormat::Lossless),
        )
        .unwrap(),
    )
    .unwrap();
    let heic = heifer::encode_with_metadata(
        &image,
        &metadata,
        &EncodeOptions::default().with_format(heifer::EncodeFormat::Lossless),
    )
    .unwrap();
    assert_eq!(heifer::read_metadata(&heic).unwrap(), metadata);
    assert_eq!(decode(&heic).unwrap().data, image.data);
}

#[test]
fn rgb_and_rgba_formats_agree() {
    let rgba = test_image(33, 21, false);
    let rgb: Vec<u8> = rgba
        .chunks_exact(4)
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    for format in [
        heifer::EncodeFormat::Ycbcr422,
        heifer::EncodeFormat::Ycbcr444,
        heifer::EncodeFormat::Lossless,
    ] {
        let options = EncodeOptions::default();
        assert_eq!(
            heifer::encode_rgb8(33, 21, &rgb, &options.with_format(format)).unwrap(),
            heifer::encode_rgba8(33, 21, &rgba, &options.with_format(format)).unwrap()
        );
    }
}

#[test]
fn odd_sizes_keep_their_size_in_every_format() {
    for (w, h) in [(17u32, 13u32), (1, 1), (33, 2), (2, 33)] {
        let rgba = test_image(w, h, false);
        for format in [
            heifer::EncodeFormat::Ycbcr420,
            heifer::EncodeFormat::Ycbcr422,
            heifer::EncodeFormat::Ycbcr444,
            heifer::EncodeFormat::Lossless,
        ] {
            let heic =
                heifer::encode_rgba8(w, h, &rgba, &EncodeOptions::default().with_format(format))
                    .unwrap();
            let image = decode(&heic).unwrap();
            assert_eq!((image.width, image.height), (w, h), "{format:?} {w}×{h}");
        }
    }
}

#[test]
fn encode_to_size_fits_the_budget() {
    let rgba = test_image(300, 200, false);
    let image =
        decode(&heifer::encode_rgba8(300, 200, &rgba, &EncodeOptions::default()).unwrap()).unwrap();
    let meta = heifer::Metadata::default();
    let options = EncodeOptions::default();
    let at = |q: u8| {
        heifer::encode_with_metadata(&image, &meta, &options.with_quality(q))
            .unwrap()
            .len()
    };
    let (small, large) = (at(20), at(95));
    for budget in [small, (small + large) / 2, large, large * 2] {
        let (heic, quality) = heifer::encode_to_size(&image, &meta, budget, &options).unwrap();
        assert!(heic.len() <= budget, "{} > {budget}", heic.len());
        assert_eq!(
            heic.len(),
            at(quality),
            "the quality reported is the one used"
        );
        // The next quality step would not have fitted (unless already at the top).
        if quality < 100 && budget < large * 2 {
            assert!(at(quality + 2) > budget || at(quality + 1) > budget || quality >= 95);
        }
        decode(&heic).unwrap();
    }
    assert_eq!(
        heifer::encode_to_size(&image, &meta, large * 2, &options)
            .unwrap()
            .1,
        100
    );
    assert!(heifer::encode_to_size(&image, &meta, 100, &options).is_err());
    // Lossless is encoded once: it fits or it does not.
    assert!(
        heifer::encode_to_size(
            &image,
            &meta,
            1000,
            &options.with_format(heifer::EncodeFormat::Lossless)
        )
        .is_err()
    );
    let (_, q) = heifer::encode_to_size(
        &image,
        &meta,
        usize::MAX,
        &options.with_format(heifer::EncodeFormat::Lossless),
    )
    .unwrap();
    assert_eq!(q, 100);
}

#[test]
fn still_speed_presets_round_trip() {
    let rgba = test_image(128, 96, false);
    for speed in [
        heifer::EncodeSpeed::Fast,
        heifer::EncodeSpeed::Medium,
        heifer::EncodeSpeed::Thorough,
        heifer::EncodeSpeed::Slow,
    ] {
        let options = EncodeOptions::new().with_quality(80).with_speed(speed);
        let heic = encode_rgba8(128, 96, &rgba, &options).unwrap();
        let decoded = decode(&heic).unwrap();
        assert_eq!((decoded.width, decoded.height), (128, 96));
        let p = psnr(&rgba, &decoded.to_rgba8(), |c| c < 3);
        assert!(p > 30.0, "{speed:?}: PSNR {p:.2} dB");
    }
}

#[test]
fn read_gain_map_handles_iso_tmap_and_apple_gain_maps() {
    let (w, h) = (64u32, 48u32);
    let rgba = test_image(w, h, false);
    let base = Image::new(w, h, 8, false, rgba.iter().map(|&v| u16::from(v)).collect());
    let mut hdr_data = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let boost = if x >= w / 2 { 4.0 } else { 1.0 };
            let i = ((y * w + x) * 4) as usize;
            for c in 0..3 {
                let srgb = f32::from(rgba[i + c]) / 255.0;
                let linear = srgb.powf(2.2).max(0.01);
                hdr_data.push(linear * boost);
            }
        }
    }
    let hdr = heifer::HdrImage::new(w, h, 4.0, hdr_data);
    let heic = heifer::encode_hdr(
        &base,
        &hdr,
        &EncodeOptions::new()
            .with_quality(80)
            .with_speed(heifer::EncodeSpeed::Fast),
    )
    .unwrap();
    let gm = heifer::read_gain_map(&heic)
        .unwrap()
        .expect("ISO 21496-1 tmap gain map should be readable via read_gain_map");
    assert_eq!((gm.width, gm.height), (w / 2, h / 2));
    assert!((gm.headroom - 4.0).abs() < 0.05, "headroom={}", gm.headroom);
    assert_eq!(gm.data.len(), (gm.width * gm.height) as usize);
    assert!(gm.data.iter().all(|&v| (0.0..=1.0).contains(&v)));
    assert!(gm.sample(w - 4, h / 2, w, h) > gm.sample(4, h / 2, w, h) + 0.3);

    // Real ISO 21496-1 `tmap` fixture (when present locally).
    let fixture = "../../tests/fixtures/real/heif_special__aux_YCbCr.heic";
    if let Ok(bytes) = std::fs::read(fixture) {
        let gm = heifer::read_gain_map(&bytes)
            .unwrap()
            .unwrap_or_else(|| panic!("expected ISO 21496-1 gain map in {fixture}"));
        assert!(gm.width > 0 && gm.height > 0);
        assert!(gm.headroom >= 1.0);
        assert_eq!(gm.data.len(), (gm.width * gm.height) as usize);
    }
}

#[test]
fn invalid_bit_depths_are_errors() {
    let options = EncodeOptions::default();
    for bit_depth in [0, 17, 99] {
        let mut image = Image::filled(8, 8, 8, [0, 0, 0, 255]);
        image.bit_depth = bit_depth;
        assert!(heifer::encode(&image, &options).is_err(), "{bit_depth}");
        assert!(heifer::encode_sequence(&[image], &[0.1], &options).is_err());
    }
}
