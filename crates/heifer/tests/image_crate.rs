//! Integration with the `image` crate. Run with `--features image`.
#![cfg(feature = "image")]

use heifer::image_crate::HeifEncoder;
use heifer::{EncodeFormat, EncodeOptions};
use image::{ColorType, DynamicImage, GenericImageView, ImageDecoder};

fn path(name: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name);
    p.exists().then_some(p)
}

#[test]
fn image_open_decodes_heic_after_registration() {
    assert!(
        heifer::image_crate::register_image_decoder_hooks()
            || image::hooks::decoding_hook_registered("heic".as_ref())
    );
    let Some(p) = path("real/heif_other__pug.heic") else {
        return;
    };
    let img = image::open(&p).unwrap();
    assert_eq!(img.dimensions(), (4032, 3024));
    assert_eq!(img.color(), ColorType::Rgb8);
    // Same pixels as heifer's own API.
    let direct = heifer::decode(&std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(img.to_rgb8().into_raw(), direct.to_rgb8());
}

#[test]
fn content_detection_from_memory() {
    heifer::image_crate::register_image_decoder_hooks();
    // iPhone files use the `heic` major brand, detected from the content.
    let Some(p) = path("real/heif_other__arrow.heic") else {
        return;
    };
    let img = image::load_from_memory(&std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(img.dimensions(), (3024, 4032));
}

/// The major brand can be a generic one, or that of a sequence, and name no still image codec.
#[test]
fn content_detection_with_other_major_brands() {
    heifer::image_crate::register_image_decoder_hooks();
    let rgb = [140u8; 64 * 48 * 3];
    let mut file = heifer::encode_rgb8(64, 48, &rgb, &heifer::EncodeOptions::default()).unwrap();
    for brand in [b"mif1", b"mif2", b"msf1", b"hevc", b"hevx"] {
        file[8..12].copy_from_slice(brand);
        let name = String::from_utf8_lossy(brand);
        let img = image::load_from_memory(&file).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(img.dimensions(), (64, 48), "{name}");
    }
}

#[cfg(feature = "heic")]
#[test]
fn heif_sequences_open_by_their_extension() {
    heifer::image_crate::register_image_decoder_hooks();
    let frames = [40, 200].map(|v| heifer::Image::filled(32, 16, 8, [v, v, v, 255]));
    let bytes = heifer::encode_sequence(&frames, &[0.1; 2], &EncodeOptions::new()).unwrap();
    for extension in ["heics", "heifs"] {
        let name = format!("heifer-{}.{extension}", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, &bytes).unwrap();
        let image = image::open(&file);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(image.unwrap().dimensions(), (32, 16), "{extension}");
    }
}

/// AVIF image sequences (`avis` brand, `.avis` extension) decode to their primary image.
#[cfg(feature = "avif")]
#[test]
fn avif_sequences_decode_their_primary_image() {
    heifer::image_crate::register_image_decoder_hooks();
    let Some(p) = path("avif/fox.profile0.8bpc.yuv420.avif") else {
        return;
    };
    let mut bytes = std::fs::read(&p).unwrap();
    assert_eq!(&bytes[4..12], b"ftypavif");
    bytes[8..12].copy_from_slice(b"avis");
    let expected = heifer::decode_rgba8(&bytes, &heifer::Options::default()).unwrap();
    let from_memory = image::load_from_memory(&bytes).unwrap();
    assert_eq!(
        from_memory.to_rgba8().into_raw(),
        expected.data,
        "detected from the avis brand"
    );
    let file = std::env::temp_dir().join(format!("heifer-{}.avis", std::process::id()));
    std::fs::write(&file, &bytes).unwrap();
    let from_file = image::open(&file);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(
        from_file.unwrap().to_rgba8().into_raw(),
        expected.data,
        "opened by its extension"
    );
}

#[test]
fn decoder_metadata_and_orientation() {
    let Some(p) = path("real/heif_other__arrow.heic") else {
        return;
    };
    let mut dec = heifer::image_crate::HeifDecoder::new(std::fs::File::open(&p).unwrap()).unwrap();
    assert_eq!(dec.dimensions(), (3024, 4032), "rotation already applied");
    // EXIF says orientation 6, but irot is already applied: no further transform.
    assert_eq!(
        dec.orientation().unwrap(),
        image::metadata::Orientation::NoTransforms
    );
    let exif = dec.exif_metadata().unwrap().unwrap();
    let exif = heifer::Exif::parse(&exif).unwrap();
    assert_eq!(exif.orientation(), Some(1), "nor for who reads the tag");
    assert!(dec.icc_profile().unwrap().is_some());
}

#[test]
fn high_bit_depth_and_alpha() {
    let Some(p) = path("real/heif__RGBA_10__128x128.heif") else {
        return;
    };
    let dec = heifer::image_crate::HeifDecoder::new(std::fs::File::open(&p).unwrap()).unwrap();
    assert_eq!(dec.color_type(), ColorType::Rgba16);
    let img = DynamicImage::from_decoder(dec).unwrap();
    let px = img.to_rgba16();
    assert!(px.pixels().any(|p| p[3] < 65535), "alpha expected");
    assert!(px.pixels().any(|p| p[0] > 255), "16-bit range expected");
}

fn gradient(w: u32, h: u32) -> image::RgbaImage {
    image::RgbaImage::from_fn(w, h, |x, y| {
        let a = if y < h / 2 { 255 } else { (x * 255 / w) as u8 };
        image::Rgba([(x * 255 / w) as u8, (y * 255 / h) as u8, 128, a])
    })
}

fn encode_with_image(img: &DynamicImage) -> Vec<u8> {
    let mut heic = Vec::new();
    img.write_with_encoder(heifer::image_crate::HeifEncoder::new(&mut heic))
        .unwrap();
    heic
}

#[test]
fn encoder_writes_every_colour_type() {
    let rgba = DynamicImage::ImageRgba8(gradient(70, 40));
    for (img, alpha) in [
        (DynamicImage::ImageRgb8(rgba.to_rgb8()), false),
        (rgba.clone(), true),
        (DynamicImage::ImageLuma8(rgba.to_luma8()), false),
        (DynamicImage::ImageLumaA8(rgba.to_luma_alpha8()), true),
        (DynamicImage::ImageRgb16(rgba.to_rgb16()), false),
        (DynamicImage::ImageRgba16(rgba.to_rgba16()), true),
    ] {
        let decoded = heifer::decode(&encode_with_image(&img)).unwrap();
        assert_eq!(
            (decoded.width, decoded.height),
            (70, 40),
            "{:?}",
            img.color()
        );
        assert_eq!(decoded.has_alpha, alpha, "{:?}", img.color());
        // Same pixels, within compression error.
        let expected = img.to_rgba8();
        let max_error = expected
            .as_raw()
            .iter()
            .zip(decoded.to_rgba8())
            .map(|(&a, b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!(max_error < 40, "{:?}: {max_error}", img.color());
    }
}

#[test]
fn encoder_with_format_codes_444_and_lossless() {
    use heifer::image_crate::HeifEncoder;

    let rgb = DynamicImage::ImageRgba8(gradient(64, 48)).to_rgb8();
    let img = DynamicImage::ImageRgb8(rgb.clone());
    let encode = |format| {
        let mut heic = Vec::new();
        img.write_with_encoder(HeifEncoder::with_options(
            &mut heic,
            heifer::EncodeOptions::default().with_format(format),
        ))
        .unwrap();
        heic
    };

    let lossless = heifer::decode(&encode(EncodeFormat::Lossless)).unwrap();
    assert_eq!(
        lossless.to_rgb8(),
        rgb.as_raw().clone(),
        "lossless is exact"
    );

    let full = heifer::decode(&encode(EncodeFormat::Ycbcr444)).unwrap();
    assert_eq!((full.width, full.height), (64, 48));
}

#[test]
fn encoder_rejects_float_images() {
    let img = DynamicImage::ImageRgb32F(image::Rgb32FImage::new(4, 4));
    let mut out = Vec::new();
    assert!(
        img.write_with_encoder(heifer::image_crate::HeifEncoder::new(&mut out))
            .is_err()
    );
}

#[test]
fn encoder_stores_icc_and_exif() {
    use image::ImageEncoder;
    // Big-endian TIFF with one IFD0 entry: orientation (SHORT) = 6.
    let exif = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0".to_vec();
    let mut prefixed = b"Exif\0\0".to_vec();
    prefixed.extend_from_slice(&exif);
    let img = gradient(16, 16);
    let mut heic = Vec::new();
    let mut encoder = heifer::image_crate::HeifEncoder::new(&mut heic);
    encoder.set_icc_profile(b"fake icc".to_vec()).unwrap();
    encoder.set_exif_metadata(prefixed).unwrap();
    encoder
        .write_image(img.as_raw(), 16, 16, image::ExtendedColorType::Rgba8)
        .unwrap();

    #[cfg(feature = "metadata")]
    {
        let meta = heifer::read_metadata(&heic).unwrap();
        assert_eq!(meta.icc_profile.as_deref(), Some(&b"fake icc"[..]));
        // Stored without the prefix, with the orientation reset to upright: the file rotates it.
        assert_eq!(meta.exif_fields().unwrap().orientation(), Some(1));
        assert_eq!(meta.exif.unwrap().len(), exif.len());
    }
    #[cfg(not(feature = "metadata"))]
    let _ = exif;

    // And read back through the decoder.
    let mut decoder = heifer::image_crate::HeifDecoder::new(&heic[..]).unwrap();
    assert_eq!(
        decoder.icc_profile().unwrap().as_deref(),
        Some(&b"fake icc"[..])
    );
}

/// Little-endian TIFF data whose only tag is an orientation.
fn exif(orientation: u8) -> Vec<u8> {
    let mut exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    exif.extend([orientation, 0, 0, 0, 0, 0, 0, 0]);
    exif
}

fn encode_with_exif(img: &image::DynamicImage, options: EncodeOptions, exif: Vec<u8>) -> Vec<u8> {
    use image::ImageEncoder;
    let mut file = Vec::new();
    let mut encoder = HeifEncoder::with_options(&mut file, options);
    encoder.set_exif_metadata(exif).unwrap();
    img.write_with_encoder(encoder).unwrap();
    file
}

#[test]
fn encoder_applies_the_exif_orientation() {
    use image::ImageDecoder;
    use image::metadata::Orientation;
    let options = EncodeOptions::new().with_format(EncodeFormat::Lossless);
    #[cfg(all(feature = "avif", feature = "avif-encoder"))]
    let codecs = [heifer::EncodeCodec::Hevc, heifer::EncodeCodec::Av1];
    #[cfg(not(all(feature = "avif", feature = "avif-encoder")))]
    let codecs = [heifer::EncodeCodec::Hevc];
    // With an alpha that changes too: it must be rotated with the colours.
    let mut img = gradient(24, 16);
    img.enumerate_pixels_mut()
        .for_each(|(x, y, p)| p.0[3] = (x * 10 + y) as u8);
    let img = image::DynamicImage::ImageRgba8(img);
    for codec in codecs {
        for orientation in 1..=8 {
            let file = encode_with_exif(&img, options.with_codec(codec), exif(orientation));
            let mut upright = img.clone();
            upright.apply_orientation(Orientation::from_exif(orientation).unwrap());
            let mut decoder = heifer::image_crate::HeifDecoder::new(&file[..]).unwrap();
            let stored = decoder.exif_metadata().unwrap().unwrap();
            assert_eq!(stored, exif(1));
            let shown = image::DynamicImage::from_decoder(decoder).unwrap();
            assert_eq!(shown, upright, "{codec:?} {orientation}");

            // Written again from what the decoder gives: not rotated twice.
            let again = encode_with_exif(&shown, options.with_codec(codec), stored);
            let again = heifer::decode_rgba8(&again, &heifer::Options::default()).unwrap();
            assert_eq!(again.data, upright.as_bytes(), "{codec:?} {orientation}");
        }
    }
}

/// The alpha plane of a grid has its own transforms: it must not turn twice.
#[test]
fn encoder_rotates_a_grid_with_alpha() {
    use image::metadata::Orientation;
    let mut img = image::RgbaImage::new(2600, 600);
    img.enumerate_pixels_mut().for_each(|(x, y, p)| {
        p.0 = [(x / 11) as u8, (y / 3) as u8, 128, (x / 16 + y / 8) as u8];
    });
    let img = image::DynamicImage::ImageRgba8(img);
    let options = EncodeOptions::new().with_format(EncodeFormat::Lossless);
    for orientation in 2..=8 {
        let file = encode_with_exif(&img, options, exif(orientation));
        let mut upright = img.clone();
        upright.apply_orientation(Orientation::from_exif(orientation).unwrap());
        let shown = heifer::decode_rgba8(&file, &heifer::Options::default()).unwrap();
        assert!(shown.data == upright.as_bytes(), "{orientation}");
    }
}

/// A tag of the wrong type is not reset, so it must not turn the image either: it would again at
/// each new encoding.
#[test]
fn encoder_ignores_a_malformed_orientation() {
    let mut long = exif(6);
    long[12] = 4;
    let img = image::DynamicImage::ImageRgba8(gradient(24, 16));
    let file = encode_with_exif(&img, EncodeOptions::new(), long);
    let info = heifer::read_info(&file).unwrap();
    assert_eq!((info.width, info.height), (24, 16));
}

#[test]
fn encoder_rotates_the_thumbnail() {
    let img = image::DynamicImage::ImageRgb8(image::RgbImage::new(2400, 1800));
    let options = EncodeOptions::new().with_speed(heifer::EncodeSpeed::Fastest);
    let file = encode_with_exif(&img, options, exif(6));
    let info = heifer::read_info(&file).unwrap();
    assert_eq!((info.width, info.height), (1800, 2400));
    let thumbnail = heifer::decode_thumbnail(&file).unwrap().unwrap();
    assert_eq!((thumbnail.width, thumbnail.height), (240, 320));
}

#[test]
fn lossless_16_bit_images_are_not_reduced_silently() {
    let write = |img: &image::DynamicImage, options: EncodeOptions| {
        let mut file = Vec::new();
        let options = options.with_format(EncodeFormat::Lossless);
        img.write_with_encoder(HeifEncoder::with_options(&mut file, options))
            .map(|()| file)
    };
    let picture = |sample: fn(u32) -> u16| {
        let pixel = |x, y| image::Rgb([x, y, x + y].map(sample));
        image::DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(40, 30, pixel))
    };
    let options = EncodeOptions::new();
    let exact = picture(|v| (v * 901) as u16);
    let error = write(&exact, options).unwrap_err().to_string();
    assert!(
        error.contains("a bit depth of 10") && error.contains("PNG or TIFF"),
        "{error}"
    );
    // What it says to do works.
    let reduced = heifer::decode(&write(&exact, options.with_bit_depth(10)).unwrap()).unwrap();
    assert_eq!(reduced.bit_depth, 10);
    #[cfg(all(feature = "tiff", feature = "tiff-encoder"))]
    {
        let tiff = write(&exact, options.with_codec(heifer::EncodeCodec::Tiff)).unwrap();
        let tiff = heifer::decode(&tiff).unwrap();
        let samples = tiff.data.chunks_exact(4).flat_map(|p| &p[..3]);
        assert!(samples.eq(exact.as_rgb16().unwrap().as_raw()));
    }
    #[cfg(all(feature = "png", feature = "png-encoder"))]
    {
        let png = write(&exact, options.with_codec(heifer::EncodeCodec::Png)).unwrap();
        let png = heifer::decode(&png).unwrap();
        let samples = png.data.chunks_exact(4).flat_map(|p| &p[..3]);
        assert!(samples.eq(exact.as_rgb16().unwrap().as_raw()));
    }
    // 10-bit samples widened to 16, as the decoder gives them, lose nothing.
    let widened = picture(|v| ((v * 14 * 65535 + 511) / 1023) as u16);
    let file = write(&widened, options).unwrap();
    let decoder = heifer::image_crate::HeifDecoder::new(&file[..]).unwrap();
    assert_eq!(image::DynamicImage::from_decoder(decoder).unwrap(), widened);

    // The same with the images of heifer, alone or in a sequence.
    let image = |bit_depth, value| heifer::Image::filled(16, 16, bit_depth, [value; 4]);
    let options = options.with_format(EncodeFormat::Lossless);
    for (bit_depth, value, fits) in [
        (12, 1, false),
        (16, 0x8001, false),
        (16, 65535, true),
        (10, 1, true),
    ] {
        let image = image(bit_depth, value);
        assert_eq!(heifer::encode(&image, &options).is_ok(), fits);
        let accepted = options.with_bit_depth(10);
        assert!(heifer::encode(&image, &accepted).is_ok());
        assert_eq!(
            heifer::encode_sequence(std::slice::from_ref(&image), &[1.0], &options).is_ok(),
            fits
        );
        assert!(heifer::encode_sequence(&[image], &[1.0], &accepted).is_ok());
    }
}

#[test]
fn profiles_of_other_colour_spaces_are_ignored() {
    use image::ImageEncoder;
    let profile = |space: &[u8; 4]| {
        let mut icc = vec![0; 132];
        icc[16..20].copy_from_slice(space);
        icc[36..40].copy_from_slice(b"acsp");
        icc
    };
    for (space, kept) in [
        (b"CMYK", false),
        (b"Lab ", false),
        (b"RGB ", true),
        (b"GRAY", true),
    ] {
        let mut file = Vec::new();
        let mut encoder = HeifEncoder::new(&mut file);
        encoder.set_icc_profile(profile(space)).unwrap();
        let img = image::DynamicImage::ImageRgba8(gradient(16, 16));
        img.write_with_encoder(encoder).unwrap();
        let written = file.windows(4).any(|w| w == space);
        assert_eq!(written, kept);
        #[cfg(feature = "metadata")]
        assert_eq!(
            heifer::read_metadata(&file).unwrap().icc_profile.is_some(),
            kept
        );
        // A file that has it: the profile is ignored, not the one of the pixels.
        if kept {
            let at = file.windows(4).position(|w| w == space).unwrap();
            file[at..at + 4].copy_from_slice(b"CMYK");
            #[cfg(feature = "metadata")]
            assert_eq!(heifer::read_metadata(&file).unwrap().icc_profile, None);
            #[cfg(feature = "color")]
            {
                let image = heifer::decode_srgb_rgba8(&file, &heifer::Options::default()).unwrap();
                let stored = heifer::decode_rgba8(&file, &heifer::Options::default()).unwrap();
                assert_eq!(image, stored);
            }
        }
    }
}

#[test]
fn decoder_with_options() {
    // A 2100×300 image: two grid tiles, decoded on one thread here.
    let (w, h) = (2100u32, 300u32);
    let rgba: Vec<u8> = (0..w * h * 4)
        .map(|i| (i % 4 * 60 + i / 4 % w / 5) as u8)
        .collect();
    let heic = heifer::encode_rgba8(w, h, &rgba, &heifer::EncodeOptions::default()).unwrap();
    let options = heifer::Options::new().with_max_threads(1);
    let dec = heifer::image_crate::HeifDecoder::with_options(&heic[..], &options).unwrap();
    assert_eq!(dec.dimensions(), (w, h));
    let img = DynamicImage::from_decoder(dec).unwrap();
    assert_eq!(
        img.to_rgb8().into_raw(),
        heifer::decode(&heic).unwrap().to_rgb8()
    );

    // Too many pixels for the limit: an error, not a panic.
    let small = heifer::Options::new().with_max_pixels(1000);
    assert!(heifer::image_crate::HeifDecoder::with_options(&heic[..], &small).is_err());
}

#[test]
fn sequences_decode_as_animations() {
    use heifer::image_crate::HeifSequenceDecoder;
    use image::AnimationDecoder;

    // 24 frames of 40 ms whose brightness grows with the display index (see sequence.rs).
    let bytes = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4"),
    )
    .unwrap();
    let decoder = HeifSequenceDecoder::new(std::io::Cursor::new(&bytes)).unwrap();
    assert_eq!(decoder.len(), 24);
    let frames = decoder.into_frames().collect_frames().unwrap();
    assert_eq!(frames.len(), 24);
    let mean = |f: &image::Frame| {
        let b = f.buffer();
        b.pixels().map(|p| f64::from(p.0[1])).sum::<f64>() / f64::from(b.width() * b.height())
    };
    for pair in frames.windows(2) {
        assert!(mean(&pair[1]) > mean(&pair[0]) + 3.0, "frames out of order");
    }
    for f in &frames {
        assert_eq!(f.delay().numer_denom_ms(), (40, 1));
        assert_eq!(f.buffer().dimensions(), (128, 96));
        assert_eq!((f.left(), f.top()), (0, 0));
    }
    // The same pixels as heifer's own iterator.
    let own: Vec<heifer::Image> = heifer::decode_sequence(&bytes)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(frames[5].buffer().as_raw(), &own[5].to_rgba8());

    // `image` limits apply to sequences too: the frame size, then `max_alloc`.
    let mut decoder = HeifSequenceDecoder::new(std::io::Cursor::new(&bytes)).unwrap();
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(64);
    assert!(decoder.set_limits(limits).is_err());
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(1000);
    decoder.set_limits(limits).unwrap();
    assert!(decoder.into_frames().collect_frames().is_err());

    // The track header may have no size (its last 8 bytes): each frame is checked.
    let mut no_size = bytes.clone();
    let tkhd = no_size.windows(4).position(|w| w == b"tkhd").unwrap() - 4;
    let end = tkhd + u32::from_be_bytes(no_size[tkhd..tkhd + 4].try_into().unwrap()) as usize;
    no_size[end - 8..end].fill(0);
    let mut decoder = HeifSequenceDecoder::new(std::io::Cursor::new(&no_size)).unwrap();
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(64);
    decoder.set_limits(limits).unwrap();
    assert!(decoder.into_frames().next().unwrap().is_err());

    // A still image without a sequence is refused.
    if let Some(p) = path("single_image.heic") {
        let still = std::fs::read(p).unwrap();
        assert!(heifer::decode(&still).is_ok());
        assert!(HeifSequenceDecoder::from_vec(still, &heifer::Options::default()).is_err());
    }
}

fn corrupt_primary_image_payload(heic: &mut [u8]) {
    let file = heifer::HeifFile::parse(heic).unwrap();
    let item = file.primary_item().unwrap();
    let loc = item.location.as_ref().unwrap();
    let ranges: Vec<(usize, usize)> = loc
        .extents
        .iter()
        .map(|e| (e.offset as usize, e.offset as usize + e.length as usize))
        .collect();
    for (start, end) in ranges {
        for byte in &mut heic[start..end] {
            *byte ^= 0xFF;
        }
    }
}

#[test]
fn image_dimensions_uses_headers_without_decoding() {
    heifer::image_crate::register_image_decoder_hooks();
    if let Some(p) = path("real/heif_other__arrow.heic") {
        assert_eq!(image::image_dimensions(&p).unwrap(), (3024, 4032));
    }
    if let Some(p) = path("real/heif_special__200MP.heic") {
        assert_eq!(image::image_dimensions(&p).unwrap(), (12240, 16320));
    }
}

#[test]
fn decoder_is_lazy_and_does_not_decode_on_construct() {
    use image::ImageEncoder;

    let exif = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x01\0\0\0\0\0\0".to_vec();
    let img = gradient(32, 24);
    let mut heic = Vec::new();
    let mut encoder = heifer::image_crate::HeifEncoder::new(&mut heic);
    encoder.set_icc_profile(b"fake icc".to_vec()).unwrap();
    encoder.set_exif_metadata(exif).unwrap();
    encoder
        .write_image(img.as_raw(), 32, 24, image::ExtendedColorType::Rgba8)
        .unwrap();
    corrupt_primary_image_payload(&mut heic);

    let mut dec =
        heifer::image_crate::HeifDecoder::from_bytes(&heic, &heifer::Options::default()).unwrap();
    assert_eq!(dec.dimensions(), (32, 24));
    assert_eq!(dec.color_type(), ColorType::Rgba8);
    assert_eq!(
        dec.orientation().unwrap(),
        image::metadata::Orientation::NoTransforms
    );
    assert_eq!(
        dec.icc_profile().unwrap().as_deref(),
        Some(&b"fake icc"[..])
    );
    assert!(dec.exif_metadata().unwrap().is_some());

    // Decoding happens only now, when pixels are requested.
    assert!(matches!(
        DynamicImage::from_decoder(dec),
        Err(image::ImageError::Decoding(_))
    ));
}

#[test]
fn decoder_enforces_limits_before_decoding() {
    heifer::image_crate::register_image_decoder_hooks();
    let mut heic = heifer::encode_rgb8(
        64,
        48,
        &[140u8; 64 * 48 * 3],
        &heifer::EncodeOptions::default(),
    )
    .unwrap();
    corrupt_primary_image_payload(&mut heic);

    let mut dec =
        heifer::image_crate::HeifDecoder::from_bytes(&heic, &heifer::Options::default()).unwrap();
    let mut dim_limits = image::Limits::no_limits();
    dim_limits.max_image_width = Some(32);
    assert!(matches!(
        dec.set_limits(dim_limits),
        Err(image::ImageError::Limits(_))
    ));

    let mut mem_limits = image::Limits::no_limits();
    mem_limits.max_alloc = Some(16);
    dec.set_limits(mem_limits).unwrap();
    // Because limits are enforced before decoding, `InsufficientMemory` fires instead of `DecodingError`.
    let mut buf = vec![0u8; dec.total_bytes() as usize];
    assert!(matches!(
        dec.read_image(&mut buf),
        Err(image::ImageError::Limits(_))
    ));

    // HookDecoder enforces limits via `ImageReader::limits` too.
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&heic))
        .with_guessed_format()
        .unwrap();
    let mut hook_limits = image::Limits::no_limits();
    hook_limits.max_alloc = Some(16);
    reader.limits(hook_limits);
    assert!(matches!(reader.decode(), Err(image::ImageError::Limits(_))));
}

#[test]
fn decoder_8bit_and_16bit_pixel_parity() {
    heifer::image_crate::register_image_decoder_hooks();

    let rgba = gradient(48, 36);
    let rgba_heic =
        heifer::encode_rgba8(48, 36, rgba.as_raw(), &heifer::EncodeOptions::default()).unwrap();
    let direct_rgba = heifer::decode(&rgba_heic).unwrap();
    let dec_rgba = heifer::image_crate::HeifDecoder::new(&rgba_heic[..]).unwrap();
    assert_eq!(dec_rgba.color_type(), ColorType::Rgba8);
    let img_rgba = DynamicImage::from_decoder(dec_rgba).unwrap();
    assert_eq!(img_rgba.to_rgba8().into_raw(), direct_rgba.to_rgba8());
    let hook_rgba = image::load_from_memory(&rgba_heic).unwrap();
    assert_eq!(hook_rgba.to_rgba8().into_raw(), direct_rgba.to_rgba8());

    let rgb = DynamicImage::ImageRgba8(rgba).to_rgb8();
    let rgb_heic =
        heifer::encode_rgb8(48, 36, rgb.as_raw(), &heifer::EncodeOptions::default()).unwrap();
    let direct_rgb = heifer::decode(&rgb_heic).unwrap();
    let dec_rgb = heifer::image_crate::HeifDecoder::new(&rgb_heic[..]).unwrap();
    assert_eq!(dec_rgb.color_type(), ColorType::Rgb8);
    let img_rgb = DynamicImage::from_decoder(dec_rgb).unwrap();
    assert_eq!(img_rgb.to_rgb8().into_raw(), direct_rgb.to_rgb8());

    // 10-bit RGB and RGBA via 16-bit encoder -> 16-bit output parity.
    let rgb16 = image::RgbImage::from_fn(32, 24, |x, y| {
        image::Rgb([(x * 8) as u8, (y * 10) as u8, 200])
    });
    let wide_rgb16 = DynamicImage::ImageRgb8(rgb16).to_rgb16();
    let mut heic10_rgb = Vec::new();
    DynamicImage::ImageRgb16(wide_rgb16)
        .write_with_encoder(heifer::image_crate::HeifEncoder::new(&mut heic10_rgb))
        .unwrap();
    let dec10 = heifer::image_crate::HeifDecoder::new(&heic10_rgb[..]).unwrap();
    assert_eq!(dec10.color_type(), ColorType::Rgb16);
    let img10 = DynamicImage::from_decoder(dec10).unwrap();
    assert_eq!(
        img10.to_rgb16().into_raw(),
        DynamicImage::from_decoder(
            heifer::image_crate::HeifDecoder::from_bytes(&heic10_rgb, &Default::default()).unwrap()
        )
        .unwrap()
        .to_rgb16()
        .into_raw()
    );
    let hook10 = image::load_from_memory(&heic10_rgb).unwrap();
    assert_eq!(hook10.to_rgb16().into_raw(), img10.to_rgb16().into_raw());
}

#[cfg(all(feature = "avif", feature = "avif-encoder"))]
#[test]
fn avif_encoder_and_avis_animation_work_through_image_crate() {
    use heifer::image_crate::{HeifDecoder, HeifEncoder, HeifSequenceDecoder};
    use heifer::{EncodeCodec, EncodeOptions, EncodeSpeed, Image};
    use image::{AnimationDecoder, ImageDecoder};

    let rgba = gradient(48, 36);
    let mut avif8 = Vec::new();
    DynamicImage::ImageRgba8(rgba.clone())
        .write_with_encoder(HeifEncoder::with_options(
            &mut avif8,
            EncodeOptions::new()
                .with_codec(EncodeCodec::Av1)
                .with_speed(EncodeSpeed::Fast)
                .with_quality(85),
        ))
        .unwrap();
    let dec8 = HeifDecoder::new(&avif8[..]).unwrap();
    assert_eq!(dec8.color_type(), ColorType::Rgba8);
    let out8 = DynamicImage::from_decoder(dec8).unwrap().to_rgba8();
    let max_err = rgba
        .as_raw()
        .iter()
        .zip(out8.as_raw())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap();
    assert!(max_err < 35, "max_err={max_err}");

    let rgba16 = DynamicImage::ImageRgba8(rgba).to_rgba16();
    let mut avif12 = Vec::new();
    DynamicImage::ImageRgba16(rgba16)
        .write_with_encoder(HeifEncoder::with_options(
            &mut avif12,
            EncodeOptions::new()
                .with_codec(EncodeCodec::Av1)
                .with_speed(EncodeSpeed::Fast)
                .with_quality(90),
        ))
        .unwrap();
    let info12 = heifer::read_info(&avif12).unwrap();
    assert_eq!(info12.bit_depth, 12);
    let dec12 = HeifDecoder::new(&avif12[..]).unwrap();
    assert_eq!(dec12.color_type(), ColorType::Rgba16);

    let f0 = Image::filled(32, 24, 8, [20, 60, 180, 255]);
    let f1 = Image::filled(32, 24, 8, [180, 60, 20, 255]);
    let avis = heifer::encode_sequence(
        &[f0, f1],
        &[0.08, 0.12],
        &EncodeOptions::new()
            .with_codec(EncodeCodec::Av1)
            .with_speed(EncodeSpeed::Fast),
    )
    .unwrap();
    let seq_dec = HeifSequenceDecoder::new(std::io::Cursor::new(&avis)).unwrap();
    assert_eq!(seq_dec.len(), 2);
    let anim = seq_dec.into_frames().collect_frames().unwrap();
    assert_eq!(anim.len(), 2);
    assert_eq!(anim[0].delay().numer_denom_ms(), (80, 1));
    assert_eq!(anim[1].delay().numer_denom_ms(), (120, 1));
}
