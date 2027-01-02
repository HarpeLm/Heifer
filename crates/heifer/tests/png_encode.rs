//! PNG files written by the public encoding functions, read back with heifer.

#[cfg(feature = "hdr")]
use heifer::HdrImage;
use heifer::{EncodeCodec, EncodeOptions, EncodeSpeed, Error, Image, Metadata};
use heifer_png::ColorType;

const PNG: EncodeOptions = EncodeOptions::new().with_codec(EncodeCodec::Png);

/// Little-endian TIFF data whose only tag is an orientation of 6.
#[cfg(feature = "metadata")]
const EXIF: &[u8] = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";

/// A textured picture, with translucent pixels if `alpha`.
fn picture(bit_depth: u8, gray: bool, alpha: bool) -> Image {
    let top = (1u32 << bit_depth) - 1;
    let pixels = (0..40 * 30u32).flat_map(|i| {
        let value = |v: u32| (v % (top + 1)) as u16;
        let r = value(i * 97);
        let [g, b] = if gray {
            [r, r]
        } else {
            [value(i * 31 + i / 256), value(i ^ 77)]
        };
        [r, g, b, if alpha { value(i * 13) } else { top as u16 }]
    });
    Image::new(40, 30, bit_depth, alpha, pixels.collect())
}

/// A header that only says for which pixels the profile is.
fn icc(space: &[u8; 4]) -> Vec<u8> {
    let mut icc = vec![0; 132];
    icc[16..20].copy_from_slice(space);
    icc
}

fn assert_unsupported<T>(result: Result<T, Error>, message: &str) {
    match result {
        Err(Error::Unsupported(text)) => assert!(text.contains(message), "{text}"),
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("accepted: {message}"),
    }
}

/// No function may write another format than the one asked for.
#[test]
fn every_function_writes_png_or_refuses() {
    let image = picture(8, false, true);
    let (rgba, rgb) = (image.to_rgba8(), image.to_rgb8());
    let metadata = Metadata::default();
    let (frames, times) = ([image.clone(), image.clone()], [0.1, 0.2]);
    for file in [
        heifer::encode(&image, &PNG),
        heifer::encode_with_metadata(&image, &metadata, &PNG),
        heifer::encode_rgba8(40, 30, &rgba, &PNG),
        heifer::encode_rgb8(40, 30, &rgb, &PNG),
        heifer::encode_to_size(&image, &metadata, 1 << 20, &PNG).map(|(file, _)| file),
        heifer::encode_sequence(&frames, &times, &PNG),
        heifer::encode_sequence_with_metadata(&frames, &times, &metadata, &PNG),
    ] {
        let file = file.unwrap();
        assert!(file.starts_with(b"\x89PNG"));
        assert_eq!(heifer::decode(&file).unwrap().to_rgb8(), rgb);
    }
    let result = heifer::encode_to_size(&image, &metadata, 100, &PNG);
    assert_unsupported(result, "lossless");
    #[cfg(feature = "hdr")]
    {
        let hdr = HdrImage::new(40, 30, 4.0, vec![1.0; 40 * 30 * 3]);
        assert_unsupported(heifer::encode_hdr(&image, &hdr, &PNG), "HDR");
    }
}

#[test]
fn pixels_come_back_exactly() {
    for depth in [8, 16] {
        for (gray, alpha) in [(false, false), (false, true), (true, false), (true, true)] {
            let image = picture(depth, gray, alpha);
            for speed in [
                EncodeSpeed::Fastest,
                EncodeSpeed::Fast,
                EncodeSpeed::Medium,
                EncodeSpeed::Slow,
            ] {
                let file = heifer::encode(&image, &PNG.with_speed(speed)).unwrap();
                assert_eq!(
                    heifer::decode(&file).unwrap(),
                    image,
                    "{depth} {gray} {alpha}"
                );
            }
        }
    }
    // Depths between the two are scaled to 16 bits.
    let file = heifer::encode(&picture(10, false, false), &PNG).unwrap();
    let decoded = heifer::decode(&file).unwrap();
    assert_eq!(decoded.bit_depth, 16);
    assert_eq!(decoded.to_rgba8(), picture(10, false, false).to_rgba8());
    let file = heifer::encode(&picture(16, false, false), &PNG.with_bit_depth(8)).unwrap();
    assert_eq!(heifer::read_info(&file).unwrap().bit_depth, 8);
}

#[test]
fn sequences_come_back_exactly() {
    for (depth, alpha) in [(8, false), (8, true), (16, true)] {
        let first = picture(depth, false, alpha);
        let mut second = first.clone();
        second.data.copy_within(0..40, 400);
        let frames = [first.clone(), second, first];
        let options = PNG.with_loop_count(4);
        let file = heifer::encode_sequence(&frames, &[0.04, 1.5, 0.0], &options).unwrap();
        let info = heifer::read_sequence(&file).unwrap().unwrap();
        assert_eq!(info.loop_count, 4);
        let durations: Vec<_> = info.frames.iter().map(|frame| frame.duration).collect();
        assert_eq!(durations, [0.04, 1.5, 0.0]);
        let decoded = heifer::decode_sequence(&file).unwrap();
        let decoded: Vec<_> = decoded.map(|frame| frame.unwrap().data).collect();
        assert!(decoded.iter().eq(frames.iter().map(|frame| &frame.data)));
    }
}

#[test]
fn long_frames_are_refused() {
    let frames = [picture(8, false, false)];
    let encode = |seconds| heifer::encode_sequence(&frames, &[seconds], &PNG);
    assert!(encode(65_535.0).is_ok());
    for seconds in [65_535.5, 1e6, 1e25] {
        assert_unsupported(encode(seconds), "18 hours");
    }
}

#[cfg(feature = "metadata")]
#[test]
fn metadata_are_kept() {
    let image = picture(8, false, true);
    let mut metadata = Metadata::default()
        .with_exif(EXIF.to_vec())
        .with_xmp(b"<x/>".to_vec())
        .with_icc_profile(icc(b"RGB "));
    metadata.content_light_level = Some(heifer::ContentLightLevel::new(1000, 400));
    let display = heifer::MasteringDisplayColourVolume::new(
        [(13250, 34500), (7500, 3000), (34000, 16000)],
        (15635, 16450),
        10_000_000,
        50,
    );
    metadata.mastering_display_colour_volume = Some(display);
    let file = heifer::encode_with_metadata(&image, &metadata, &PNG).unwrap();
    let read = heifer::read_metadata(&file).unwrap();
    // The pixels are upright.
    let exif = heifer::Exif::parse(read.exif.as_deref().unwrap()).unwrap();
    assert_eq!(exif.orientation(), Some(1));
    metadata.exif = read.exif.clone();
    assert_eq!(read, metadata);
    let display = heifer_png::read_metadata(&file).unwrap().mastering_display;
    assert_eq!(display.unwrap().primaries[0], (34000, 16000));
    let frames = [image.clone(), image.clone()];
    let file = heifer::encode_sequence_with_metadata(&frames, &[0.1, 0.1], &metadata, &PNG);
    assert_eq!(heifer::read_metadata(&file.unwrap()).unwrap(), metadata);

    // Data that cannot be read are no reason to fail.
    for (exif, kept) in [
        (b"garbage".to_vec(), false),
        ([b"Exif\0\0", EXIF].concat(), true),
    ] {
        let metadata = Metadata::default().with_exif(exif);
        let file = heifer::encode_with_metadata(&image, &metadata, &PNG).unwrap();
        let read = heifer::read_metadata(&file).unwrap();
        assert_eq!(read.exif.is_some(), kept);
    }
    // The other formats keep these, some of which PNG does not have.
    for (xmp, kept) in [
        (&b"<x/>\0\0"[..], Some(&b"<x/>"[..])),
        (b"\xFE\xFF\0<", None),
        (b"a\0b", None),
    ] {
        let metadata = Metadata::default().with_xmp(xmp.to_vec());
        let file = heifer::encode_with_metadata(&image, &metadata, &PNG).unwrap();
        let read = heifer::read_metadata(&file).unwrap();
        assert_eq!(read.xmp.as_deref(), kept);
    }
    let bright = heifer::MasteringDisplayColourVolume::new([(1, 2); 3], (3, 4), u32::MAX, 0);
    let metadata = Metadata::default().with_mastering_display_colour_volume(bright);
    let file = heifer::encode_with_metadata(&image, &metadata, &PNG).unwrap();
    let read = heifer::read_metadata(&file).unwrap();
    assert_eq!(read.mastering_display_colour_volume, None);

    let mut metadata = Metadata::default();
    metadata.iptc = Some(vec![0x1C, 2, 0, 0, 0]);
    let result = heifer::encode_with_metadata(&image, &metadata, &PNG);
    assert_unsupported(result, "IPTC");
}

#[test]
fn samples_match_the_profile() {
    for (gray, space, kept, color) in [
        (true, b"GRAY", true, ColorType::Gray),
        (true, b"RGB ", true, ColorType::Rgb),
        (true, b"CMYK", false, ColorType::Gray),
        (false, b"RGB ", true, ColorType::Rgb),
        (false, b"GRAY", false, ColorType::Rgb),
        (false, b"CMYK", false, ColorType::Rgb),
    ] {
        let metadata = Metadata::default().with_icc_profile(icc(space));
        let image = picture(8, gray, false);
        let file = heifer::encode_with_metadata(&image, &metadata, &PNG).unwrap();
        let read = heifer_png::read_metadata(&file).unwrap().icc;
        assert_eq!(read.is_some(), kept, "{gray} {space:?}");
        assert_eq!(heifer_png::read_info(&file).unwrap().color_type, color);
        assert_eq!(heifer::decode(&file).unwrap(), image);
    }
}

#[test]
fn colours_are_written_as_code_points() {
    let image = picture(8, false, false);
    let points = |options: &EncodeOptions, metadata: &Metadata| {
        let file = heifer::encode_with_metadata(&image, metadata, options).unwrap();
        let cicp = heifer_png::read_metadata(&file).unwrap().cicp;
        cicp.map(|cicp| (cicp.primaries, cicp.transfer, cicp.matrix))
    };
    let none = Metadata::default();
    assert_eq!(points(&PNG, &none), None);
    let p3 = PNG.with_nclx(12, 13, 6);
    assert_eq!(points(&p3, &none), Some((12, 13, 0)));
    assert_eq!(points(&PNG.with_hdr_pq(), &none), Some((9, 16, 0)));
    // As in the other formats, a profile is enough.
    let profile = Metadata::default().with_icc_profile(icc(b"RGB "));
    assert_eq!(points(&p3, &profile), None);
    let wrong = PNG.with_nclx(300, 13, 6);
    assert!(matches!(
        heifer::encode(&image, &wrong),
        Err(Error::Invalid(_))
    ));
}

#[cfg(feature = "image")]
#[test]
fn image_encoder_writes_png() {
    use heifer::image_crate::HeifEncoder;
    let expected = picture(16, false, true);
    let buffer = image::ImageBuffer::from_raw(40, 30, expected.data.clone()).unwrap();
    let mut file = Vec::new();
    image::DynamicImage::ImageRgba16(buffer)
        .write_with_encoder(HeifEncoder::with_options(&mut file, PNG))
        .unwrap();
    assert_eq!(heifer::decode(&file).unwrap(), expected);
}
