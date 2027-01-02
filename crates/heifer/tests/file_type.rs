//! `check_file_type`: type sniffing from the leading bytes, without decoding.

use heifer::{FileTypeResult, check_file_type};

/// A 12-byte prefix: a box header followed by `ftyp` and a major brand.
fn ftyp(brand: &[u8; 4]) -> [u8; 12] {
    let mut bytes = [0u8; 12];
    bytes[4..8].copy_from_slice(b"ftyp");
    bytes[8..12].copy_from_slice(brand);
    bytes
}

#[cfg(feature = "heic")]
#[test]
fn hevc_image_brands_are_supported() {
    assert_eq!(check_file_type(&ftyp(b"heic")), FileTypeResult::Supported);
    assert_eq!(check_file_type(&ftyp(b"heix")), FileTypeResult::Supported);
    // HEVC image sequences.
    assert_eq!(check_file_type(&ftyp(b"hevc")), FileTypeResult::Supported);
    assert_eq!(check_file_type(&ftyp(b"hevx")), FileTypeResult::Supported);
}

#[test]
fn avif_images_are_supported() {
    let expected = if cfg!(feature = "avif") {
        FileTypeResult::Supported
    } else {
        FileTypeResult::Unsupported
    };
    assert_eq!(check_file_type(&ftyp(b"avif")), expected);
}

#[test]
fn generic_heif_brands_are_maybe() {
    // The codec is in the items, not in the major brand.
    assert_eq!(check_file_type(&ftyp(b"mif1")), FileTypeResult::MayBe);
    assert_eq!(check_file_type(&ftyp(b"mif2")), FileTypeResult::MayBe);
    assert_eq!(check_file_type(&ftyp(b"msf1")), FileTypeResult::MayBe);
}

#[test]
fn codecs_heifer_does_not_decode_are_unsupported() {
    // Other codecs, AV1 sequences, and multi-layer HEVC (scalable, multiview).
    for brand in [b"avis", b"jpeg", b"j2ki", b"heim", b"heis"] {
        assert_eq!(
            check_file_type(&ftyp(brand)),
            FileTypeResult::Unsupported,
            "brand {}",
            String::from_utf8_lossy(brand)
        );
    }
}

#[test]
fn too_few_bytes_is_maybe() {
    assert_eq!(check_file_type(&[]), FileTypeResult::MayBe);
    assert_eq!(check_file_type(b"\0\0\0\x18fty"), FileTypeResult::MayBe);
    // A `ftyp` box header without its major brand.
    assert_eq!(check_file_type(b"\0\0\0\x18ftyp"), FileTypeResult::MayBe);
}

#[test]
fn not_an_isobmff_file_is_no() {
    // A JPEG start of image, and arbitrary text.
    assert_eq!(
        check_file_type(b"\xff\xd8\xff\xe0\x00\x10JFIF"),
        FileTypeResult::No
    );
    assert_eq!(check_file_type(b"not a heif file"), FileTypeResult::No);
}

#[cfg(feature = "heic")]
#[test]
fn bytes_after_the_major_brand_are_ignored() {
    let mut bytes = ftyp(b"heic").to_vec();
    bytes.extend_from_slice(b"mif1heic\0\0\0\0");
    assert_eq!(check_file_type(&bytes), FileTypeResult::Supported);
}

#[cfg(not(feature = "color"))]
#[test]
fn color_functions_report_missing_color_feature() {
    let bytes = ftyp(b"heic");
    let err = heifer::decode_srgb(&bytes).unwrap_err();
    assert!(
        matches!(&err, heifer::Error::Unsupported(msg) if msg.contains("`color` feature")),
        "{err}"
    );
}

#[cfg(not(feature = "metadata"))]
#[test]
fn metadata_functions_report_missing_metadata_feature() {
    let bytes = ftyp(b"heic");
    let err = heifer::read_metadata(&bytes).unwrap_err();
    assert!(
        matches!(&err, heifer::Error::Unsupported(msg) if msg.contains("`metadata` feature")),
        "{err}"
    );
}

#[cfg(not(feature = "hdr"))]
#[test]
fn hdr_functions_report_missing_hdr_feature() {
    let bytes = ftyp(b"heic");
    for err in [
        heifer::decode_hdr(&bytes).unwrap_err(),
        heifer::read_gain_map(&bytes).unwrap_err(),
    ] {
        assert!(
            matches!(&err, heifer::Error::Unsupported(msg) if msg.contains("`hdr` feature")),
            "{err}"
        );
    }
}

#[cfg(not(feature = "_heif"))]
#[test]
fn heif_files_report_missing_heif_feature() {
    for (brand, expected) in [
        (b"heic", "`heic` feature"),
        (b"avif", "`avif` feature"),
        (b"mif1", "`heic` or `avif` feature"),
    ] {
        let bytes = ftyp(brand);
        let err = heifer::decode(&bytes).unwrap_err();
        assert!(
            matches!(&err, heifer::Error::Unsupported(msg) if msg.contains(expected)),
            "{brand:?}: {err}"
        );
    }
}

#[cfg(all(feature = "png", not(feature = "color")))]
#[test]
fn decode_and_to_rgba8_work_without_color_for_png() {
    let samples = heifer_png::Samples::new(
        2,
        2,
        3,
        heifer_png::SampleData::U8(vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 10, 20, 30]),
    );
    let file = heifer_png::encode_samples(&samples, &heifer_png::EncodeOptions::default()).unwrap();
    let image = heifer::decode(&file).unwrap();
    assert_eq!(
        image.to_rgba8(),
        vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 10, 20, 30, 255
        ]
    );
}

#[cfg(all(feature = "tiff", not(feature = "color")))]
#[test]
fn decode_and_to_rgba8_work_without_color_for_tiff() {
    let samples = heifer_tiff::Samples::new(
        2,
        2,
        3,
        heifer_tiff::SampleData::U8(vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 10, 20, 30]),
    );
    let file =
        heifer_tiff::encode_samples(&samples, &heifer_tiff::EncodeOptions::default()).unwrap();
    let image = heifer::decode(&file).unwrap();
    assert_eq!(
        image.to_rgba8(),
        vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 10, 20, 30, 255
        ]
    );
}

#[cfg(all(feature = "heic", not(feature = "color")))]
#[test]
fn decode_and_to_rgba8_work_without_color_for_heic() {
    let path = format!(
        "{}/../../tests/fixtures/single_image.heic",
        env!("CARGO_MANIFEST_DIR")
    );
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(
        image.to_rgba8().len(),
        (image.width * image.height * 4) as usize
    );
}

#[cfg(all(feature = "avif", not(feature = "color")))]
#[test]
fn decode_and_to_rgba8_work_without_color_for_avif() {
    let path = format!(
        "{}/../../tests/fixtures/avif/fox.profile0.8bpc.yuv420.avif",
        env!("CARGO_MANIFEST_DIR")
    );
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(
        image.to_rgba8().len(),
        (image.width * image.height * 4) as usize
    );
}
