//! TIFF files written by the public encoding functions, read back with heifer.

#[cfg(feature = "hdr")]
use heifer::HdrImage;
use heifer::{EncodeCodec, EncodeOptions, Error, Image, Metadata};
use heifer_tiff::{Compression, Photometric};

const TIFF: EncodeOptions = EncodeOptions::new().with_codec(EncodeCodec::Tiff);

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
            [value(i * 31 + 5), value(i ^ 77)]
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
fn every_function_writes_tiff_or_refuses() {
    let image = picture(8, false, true);
    let (rgba, rgb) = (image.to_rgba8(), image.to_rgb8());
    let metadata = Metadata::default();
    for file in [
        heifer::encode(&image, &TIFF),
        heifer::encode_with_metadata(&image, &metadata, &TIFF),
        heifer::encode_rgba8(40, 30, &rgba, &TIFF),
        heifer::encode_rgb8(40, 30, &rgb, &TIFF),
        heifer::encode_to_size(&image, &metadata, 1 << 20, &TIFF).map(|(file, _)| file),
    ] {
        let file = file.unwrap();
        assert!(file.starts_with(b"II*\0"));
        assert_eq!(heifer::decode(&file).unwrap().to_rgb8(), rgb);
    }
    let result = heifer::encode_to_size(&image, &metadata, 100, &TIFF);
    assert_unsupported(result, "lossless");
    let (frames, times) = ([image.clone(), image.clone()], [0.1, 0.2]);
    for sequence in [
        heifer::encode_sequence(&frames, &times, &TIFF),
        heifer::encode_sequence_with_metadata(&frames, &times, &metadata, &TIFF),
        heifer::encode_sequence_to_size(&frames, &times, 1 << 20, &TIFF).map(|(file, _)| file),
    ] {
        assert_unsupported(sequence, "sequences");
    }
    #[cfg(feature = "hdr")]
    {
        let hdr = HdrImage::new(40, 30, 4.0, vec![1.0; 40 * 30 * 3]);
        assert_unsupported(heifer::encode_hdr(&image, &hdr, &TIFF), "HDR");
        let hdr = heifer::encode_hdr_with_metadata(&image, &hdr, &metadata, &TIFF);
        assert_unsupported(hdr, "HDR");
    }
}

#[test]
fn pixels_come_back_exactly() {
    for depth in [8, 16] {
        for (gray, alpha) in [(false, false), (false, true), (true, false), (true, true)] {
            let image = picture(depth, gray, alpha);
            let file = heifer::encode(&image, &TIFF).unwrap();
            assert_eq!(heifer::decode(&file).unwrap(), image);
            let info = heifer_tiff::read_info(&file).unwrap();
            let channels = if gray { 1 } else { 3 } + u16::from(alpha);
            assert_eq!(info.samples_per_pixel, channels);
            assert_eq!(info.compression, Compression::Lzw);
        }
    }
    // Other depths take 16 bits, whose highest value is white too.
    let file = heifer::encode(&picture(10, false, false), &TIFF).unwrap();
    let back = heifer::decode(&file).unwrap();
    assert_eq!((back.bit_depth, back.data[3]), (16, 0xFFFF));
    let image = picture(16, false, false);
    let file = heifer::encode(&image, &TIFF.with_bit_depth(8)).unwrap();
    assert_eq!(heifer::decode(&file).unwrap().to_rgba8(), image.to_rgba8());
}

#[cfg(feature = "metadata")]
#[test]
fn metadata_are_kept() {
    let image = picture(8, false, false);
    let metadata = Metadata::default()
        .with_exif(EXIF.to_vec())
        .with_xmp(b"<x/>".to_vec())
        .with_icc_profile(icc(b"RGB "));
    let file = heifer::encode_with_metadata(&image, &metadata, &TIFF).unwrap();
    let read = heifer::read_metadata(&file).unwrap();
    assert_eq!(
        (&read.xmp, &read.icc_profile),
        (&metadata.xmp, &metadata.icc_profile)
    );
    // The pixels are upright.
    let orientation = heifer_tiff::read_info(&file).unwrap().orientation;
    assert_eq!(orientation, heifer_tiff::Orientation::TopLeft);

    let prefixed = [b"Exif\0\0", EXIF].concat();
    let metadata = Metadata::default().with_exif(prefixed);
    let file = heifer::encode_with_metadata(&image, &metadata, &TIFF).unwrap();
    let orientation = heifer_tiff::read_info(&file).unwrap().orientation;
    assert_eq!(orientation, heifer_tiff::Orientation::TopLeft);

    // Data that cannot be read are no reason to fail.
    let metadata = Metadata::default().with_exif(b"garbage".to_vec());
    let file = heifer::encode_with_metadata(&image, &metadata, &TIFF).unwrap();
    assert_eq!(heifer::read_metadata(&file).unwrap(), Metadata::default());
}

#[test]
fn samples_match_the_profile() {
    for (gray, space, kept, photometric) in [
        (true, b"GRAY", true, Photometric::BlackIsZero),
        (true, b"RGB ", true, Photometric::Rgb),
        (true, b"CMYK", false, Photometric::BlackIsZero),
        (false, b"RGB ", true, Photometric::Rgb),
        (false, b"GRAY", false, Photometric::Rgb),
        (false, b"CMYK", false, Photometric::Rgb),
    ] {
        let metadata = Metadata::default().with_icc_profile(icc(space));
        let image = picture(8, gray, false);
        let file = heifer::encode_with_metadata(&image, &metadata, &TIFF).unwrap();
        let read = heifer_tiff::read_metadata(&file).unwrap().icc;
        assert_eq!(read.is_some(), kept, "{gray} {space:?}");
        let info = heifer_tiff::read_info(&file).unwrap();
        assert_eq!(info.photometric, photometric);
        assert_eq!(heifer::decode(&file).unwrap(), image);
    }
}

#[test]
fn what_tiff_cannot_hold_is_refused() {
    let image = picture(8, false, false);
    let p3 = TIFF.with_nclx(12, 13, 6);
    assert_unsupported(heifer::encode(&image, &p3), "sRGB");
    assert_unsupported(heifer::encode(&image, &TIFF.with_hdr_pq()), "sRGB");
    let metadata = Metadata::default().with_icc_profile(icc(b"RGB "));
    heifer::encode_with_metadata(&image, &metadata, &p3).unwrap();
    let mut metadata = Metadata::default();
    metadata.iptc = Some(vec![0x1C, 2, 0, 0, 0]);
    let result = heifer::encode_with_metadata(&image, &metadata, &TIFF);
    assert_unsupported(result, "IPTC");
}

#[cfg(feature = "image")]
#[test]
fn image_encoder_writes_tiff() {
    use heifer::image_crate::HeifEncoder;
    use image::DynamicImage;
    for (gray, alpha) in [(false, false), (false, true), (true, false), (true, true)] {
        let expected = picture(16, gray, alpha);
        let buffer = image::ImageBuffer::from_raw(40, 30, expected.data.clone()).unwrap();
        let rgba = DynamicImage::ImageRgba16(buffer);
        let image = match (gray, alpha) {
            (false, false) => DynamicImage::ImageRgb16(rgba.into_rgb16()),
            (false, true) => rgba,
            (true, false) => DynamicImage::ImageLuma16(rgba.into_luma16()),
            (true, true) => DynamicImage::ImageLumaA16(rgba.into_luma_alpha16()),
        };
        let mut file = Vec::new();
        image
            .write_with_encoder(HeifEncoder::with_options(&mut file, TIFF))
            .unwrap();
        assert_eq!(heifer::decode(&file).unwrap(), expected);
    }
}
