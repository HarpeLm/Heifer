//! End-to-end decoding of real HEIC files. Run `scripts/fetch-fixtures.sh` first; missing
//! files are skipped.

use heifer_isobmff::HeifFile;

fn load(name: &str) -> Option<Vec<u8>> {
    let path = format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let data = std::fs::read(&path).ok();
    if data.is_none() {
        eprintln!("skipping: {path} not found (run scripts/fetch-fixtures.sh)");
    }
    data
}

#[test]
fn decodes_all_fixtures() {
    for (name, w, h, alpha) in [
        ("single_image.heic", 1440, 960, false),
        ("grid.heic", 960, 640, false),
        ("alpha.heic", 1440, 960, false),
        ("collection.heic", 1440, 960, false),
        ("burst.heic", 1280, 720, false),
        ("libheif_example.heic", 1280, 854, false),
    ] {
        let Some(bytes) = load(name) else { continue };
        let img = heifer::decode(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((img.width, img.height), (w, h), "{name}");
        assert_eq!(img.has_alpha, alpha, "{name}");
        assert_eq!(img.data.len(), (w * h * 4) as usize);
        assert_eq!(img.to_rgb8().len(), (w * h * 3) as usize);
    }
}

#[test]
fn decodes_every_top_level_image() {
    for (name, count, w, h) in [
        ("single_image.heic", 1, 1440, 960),
        ("grid.heic", 1, 960, 640),
        ("burst.heic", 4, 1280, 720),
        ("collection.heic", 4, 1440, 960),
    ] {
        let Some(bytes) = load(name) else { continue };
        let images = heifer::decode_all(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(images.len(), count, "{name}");
        for img in &images {
            assert_eq!((img.width, img.height), (w, h), "{name}");
        }
        // The first image is the primary one, byte-identical to `decode`.
        assert_eq!(images[0], heifer::decode(&bytes).unwrap(), "{name}");
    }
}

#[cfg(feature = "color")]
#[test]
fn decode_all_srgb_rgba8_matches_the_single_image_path() {
    let Some(bytes) = load("collection.heic") else {
        return;
    };
    let all = heifer::decode_all_srgb_rgba8(&bytes, &heifer::Options::default()).unwrap();
    assert_eq!(all.len(), 4);
    let primary = heifer::decode_srgb_rgba8(&bytes, &heifer::Options::default()).unwrap();
    assert!(all[0].data == primary.data, "primary image differs");
}

#[test]
fn eight_bit_decoding_matches_the_wide_image_on_8_bit_files() {
    for name in [
        "single_image.heic",
        "grid.heic",
        "alpha.heic",
        "libheif_example.heic",
    ] {
        let Some(bytes) = load(name) else { continue };
        let wide = heifer::decode(&bytes).unwrap();
        let narrow = heifer::decode_rgba8(&bytes, &heifer::Options::default()).unwrap();
        assert_eq!(
            (narrow.width, narrow.height),
            (wide.width, wide.height),
            "{name}"
        );
        assert!(narrow.data == wide.to_rgba8(), "{name}: pixels differ");
    }
}

#[test]
fn mirror_property_exchanges_top_and_bottom_when_coded_0() {
    let Some(bytes) = load("mirrored.heic") else {
        return;
    };
    let file = HeifFile::parse(&bytes).unwrap();
    let image = heifer::decode(&bytes).unwrap();
    let plain = bytes_without_mirror(&bytes);
    assert_eq!(image, heifer::decode(&plain).unwrap().mirror(true));
    assert_eq!(file.primary_id, HeifFile::parse(&plain).unwrap().primary_id);
}

/// The same file with its `imir` property turned into a `free` box of the same size.
fn bytes_without_mirror(bytes: &[u8]) -> Vec<u8> {
    let at = bytes.windows(4).position(|w| w == b"imir").unwrap();
    let mut plain = bytes.to_vec();
    plain[at..at + 4].copy_from_slice(b"free");
    plain
}

#[test]
fn identity_item_rotates_its_source() {
    let Some(bytes) = load("iden_rotated.heic") else {
        return;
    };
    let file = HeifFile::parse(&bytes).unwrap();
    let source = heifer::decode_item(
        &file,
        file.referenced_items(file.primary_id, b"dimg")[0],
        &Default::default(),
    );
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (720, 1280));
    assert_eq!(image, source.unwrap().rotate_ccw(1));
}

#[test]
fn identity_item_of_an_identity_item_applies_both() {
    let Some(bytes) = load("iden_nested.heic") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (150, 150));
}

#[test]
fn zero_length_nal_unit_at_end_of_item_is_skipped() {
    let Some(bytes) = load("zero_length_nal.heic") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (1280, 720));
}

#[test]
fn predicted_primary_image_is_decoded_after_its_reference() {
    // Nokia C044: the primary item is a P picture with a `pred` reference to an intra item.
    let Some(bytes) = load("predicted.heic") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (1280, 720));
    // Reading only the items it needs, the reader must also load the reference.
    let from_reader = heifer::decode_reader(std::io::Cursor::new(&bytes)).unwrap();
    assert_eq!(from_reader, image);
    // The prediction is applied: the picture is not the reference picture.
    let file = HeifFile::parse(&bytes).unwrap();
    let reference = file.referenced_items(file.primary_id, b"pred")[0];
    let reference = heifer::decode_item(&file, reference, &Default::default()).unwrap();
    assert_eq!((reference.width, reference.height), (1280, 720));
    assert_ne!(reference, image);
}

#[test]
fn grid_tiles_are_placed_in_order() {
    let Some(bytes) = load("grid.heic") else {
        return;
    };
    let file = HeifFile::parse(&bytes).unwrap();
    let canvas = heifer::decode(&bytes).unwrap();
    let tiles = file.referenced_items(file.primary_id, b"dimg");
    for (i, &tile_id) in tiles.iter().enumerate() {
        let tile = heifer::decode_item(&file, tile_id, &Default::default()).unwrap();
        let (x0, y0) = ((i as u32 % 2) * tile.width, (i as u32 / 2) * tile.height);
        assert_eq!(
            canvas.crop(x0, y0, tile.width, tile.height),
            tile,
            "tile {i}"
        );
    }
}

#[test]
fn alpha_auxiliary_image_is_attached() {
    let Some(bytes) = load("alpha.heic") else {
        return;
    };
    let file = HeifFile::parse(&bytes).unwrap();
    // Item 1005 has an alpha plane (item 1008); the primary overlay composites it.
    let with_alpha = heifer::decode_item(&file, 1005, &Default::default()).unwrap();
    assert!(with_alpha.has_alpha);
    let alphas: Vec<u16> = with_alpha.data.chunks(4).map(|p| p[3]).collect();
    assert!(alphas.contains(&0), "fully transparent pixels expected");
    // The coded alpha reaches 234 (limited range 16..=235), i.e. 254 once expanded.
    assert!(
        alphas.iter().any(|&a| a >= 254),
        "nearly opaque pixels expected"
    );
}

#[test]
fn truncated_files_return_errors() {
    let Some(bytes) = load("single_image.heic") else {
        return;
    };
    for len in [0, 10, 100, 600, bytes.len() / 2] {
        assert!(heifer::decode(&bytes[..len]).is_err(), "length {len}");
    }
}

#[test]
fn parallel_and_sequential_decoding_match() {
    let Some(bytes) = load("grid.heic") else {
        return;
    };
    let sequential =
        heifer::decode_with_options(&bytes, &heifer::Options::new().with_max_threads(1)).unwrap();
    for threads in [0, 2, 3, 16] {
        let parallel =
            heifer::decode_with_options(&bytes, &heifer::Options::new().with_max_threads(threads))
                .unwrap();
        assert_eq!(parallel, sequential, "max_threads = {threads}");
    }
}

/// Real-world files from pillow-heif's test suite (`scripts/fetch-real.sh`).
fn load_real(name: &str) -> Option<Vec<u8>> {
    load(&format!("real/{name}"))
}

#[test]
fn real_world_photos() {
    // (file, width, height, alpha): sizes checked against the files' ispe/clap/irot and
    // compared with ffmpeg (≈ 60 dB PSNR).
    for (name, w, h, alpha) in [
        ("heif_other__pug.heic", 4032, 3024, false), // iPhone, 48 tiles, HDR gain map
        ("heif_other__arrow.heic", 3024, 4032, false), // rotated 270°
        ("heif_other__spatial_photo.heic", 2560, 2560, false), // iPhone spatial (stereo) photo
        ("heif_special__xiaomi.heic", 2592, 1944, false), // Android
        ("heif_special__aux_YCbCr.heic", 4000, 1848, false), // Samsung, gain map
        ("benchmarks__image_large.heic", 8000, 6000, false),
        ("heif_other__invalid_id.heic", 1197, 1227, false), // grid output crop
        ("heif_other__empty_icc.heic", 1025, 900, false),   // primary item, not the largest
        ("heif__RGBA_10__128x128.heif", 128, 128, true),
        ("heif__RGB_12__29x100.heif", 29, 100, false), // odd size: ispe crop
        ("heif__L_10__128x128.heif", 128, 128, false), // monochrome 10-bit
    ] {
        let Some(bytes) = load_real(name) else {
            continue;
        };
        let img = heifer::decode(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            (img.width, img.height, img.has_alpha),
            (w, h, alpha),
            "{name}"
        );
    }
}

#[test]
fn high_bit_depth_is_preserved() {
    for (name, depth) in [
        ("heif__RGB_10__128x128.heif", 10),
        ("heif__RGB_12__128x128.heif", 12),
    ] {
        let Some(bytes) = load_real(name) else {
            continue;
        };
        assert_eq!(heifer::decode(&bytes).unwrap().bit_depth, depth, "{name}");
    }
}

#[test]
fn broken_real_files_return_errors() {
    for name in [
        "heif_corrupted__corrupted.heic",
        "heif_corrupted__empty.heic",
    ] {
        let Some(bytes) = load_real(name) else {
            continue;
        };
        assert!(heifer::decode(&bytes).is_err(), "{name}");
    }
}

#[test]
fn a_truncated_real_file_keeps_its_complete_image() {
    let Some(bytes) = load_real("heif_truncated__truncated.heic") else {
        return;
    };
    // The primary image ends at byte 1648; the second one lacks its last byte.
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (16, 16));
    assert_eq!(heifer::decode(&bytes[..1648]).unwrap(), image);
    assert!(heifer::decode(&bytes[..1647]).is_err());
    assert!(heifer::decode_all(&bytes).is_err());
}

#[cfg(feature = "metadata")]
#[test]
fn metadata_of_real_photos() {
    // (file, make, model, date, orientation, gps, has xmp, has icc)
    for (name, make, model, date, orientation, gps, xmp, icc) in [
        (
            "heif_other__pug.heic",
            "Apple",
            "iPhone 13 Pro",
            "2023:02:21 14:33:08",
            Some(1),
            true,
            true,
            true,
        ),
        (
            "heif_other__arrow.heic",
            "Apple",
            "iPhone 8 Plus",
            "2018:07:31 14:52:07",
            Some(6),
            false,
            false,
            true,
        ),
        (
            "heif_special__200MP.heic",
            "samsung",
            "Galaxy S24 Ultra",
            "2025:01:19 14:53:27",
            Some(6),
            true,
            true,
            true,
        ),
        (
            "heif_other__L_exif_xmp_iptc.heic",
            "SONY",
            "ILCE-7SM3",
            "2020:09:14 11:09:34",
            None,
            false,
            true,
            false,
        ),
    ] {
        let Some(bytes) = load_real(name) else {
            continue;
        };
        let meta = heifer::read_metadata(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        let exif = meta
            .exif_fields()
            .unwrap_or_else(|| panic!("{name}: no EXIF"));
        assert_eq!(exif.make(), Some(make), "{name}");
        assert_eq!(exif.model(), Some(model), "{name}");
        assert_eq!(exif.date_time(), Some(date), "{name}");
        assert_eq!(exif.orientation(), orientation, "{name}");
        assert_eq!(exif.has_gps(), gps, "{name}");
        assert_eq!(meta.xmp.is_some(), xmp, "{name}");
        assert_eq!(meta.icc_profile.is_some(), icc, "{name}");
        if let Some(x) = &meta.xmp {
            assert!(
                x.windows(9).any(|w| w == b"x:xmpmeta"),
                "{name}: XMP is not an XMP packet"
            );
        }
        if let Some(icc) = &meta.icc_profile {
            assert_eq!(&icc[36..40], b"acsp", "{name}: invalid ICC profile");
        }
    }
}

#[cfg(feature = "metadata")]
#[test]
fn files_without_metadata() {
    let Some(bytes) = load("grid.heic") else {
        return;
    };
    assert_eq!(
        heifer::read_metadata(&bytes).unwrap(),
        heifer::Metadata::default()
    );
}

#[test]
#[cfg(all(feature = "heic-encoder", feature = "metadata"))]
fn reads_iptc_of_a_real_file() {
    let Some(p) = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/real/heif_other__L_exif_xmp_iptc.heic")
        .canonicalize()
        .ok()
    else {
        return;
    };
    let bytes = std::fs::read(p).unwrap();
    let block = heifer::read_iptc(&bytes)
        .unwrap()
        .expect("the file has an iptc item");
    let iptc = heifer::Iptc::parse(&block).unwrap();
    assert_eq!(iptc.city().as_deref(), Some("Budapest"));
    assert_eq!(iptc.country().as_deref(), Some("Hungary"));
    assert_eq!(
        iptc.keywords(),
        [
            "HvK", "2006", "summer", "July", "holiday", "Hungary", "Budapest"
        ]
    );
    // Re-encoding with the file's metadata keeps the block, once.
    let meta = heifer::read_metadata(&bytes).unwrap();
    assert_eq!(meta.iptc.as_deref(), Some(&block[..]));
    let image = heifer::decode(&bytes).unwrap();
    let again = heifer::encode_with_metadata(&image, &meta, &Default::default()).unwrap();
    assert_eq!(heifer::read_iptc(&again).unwrap(), Some(block));
    // Files without IPTC are unchanged.
    let plain = heifer::encode_rgba8(16, 16, &[128; 16 * 16 * 4], &Default::default()).unwrap();
    assert_eq!(heifer::read_iptc(&plain).unwrap(), None);
}

fn bytes_without_irot(bytes: &[u8]) -> Option<(Vec<u8>, u8)> {
    let mut plain = bytes.to_vec();
    let mut angle = None;
    let mut pos = 0;
    while let Some(rel) = plain[pos..]
        .windows(8)
        .position(|w| w[..4] == [0, 0, 0, 9] && &w[4..8] == b"irot")
    {
        let at = pos + rel + 4;
        angle.get_or_insert_with(|| plain.get(at + 4).copied().unwrap_or(0) & 3);
        plain[at..at + 4].copy_from_slice(b"free");
        pos = at + 4;
    }
    angle.map(|a| (plain, a))
}

#[test]
fn fused_grid_transforms_match_unfused_and_preserve_real_photos() {
    for name in ["heif_other__arrow.heic", "heif_other__invalid_id.heic"] {
        let Some(bytes) = load_real(name) else {
            continue;
        };
        let opts1 = heifer::Options::new()
            .with_max_threads(1)
            .with_max_pixels(1 << 29);
        let opts_mt = heifer::Options::new()
            .with_max_threads(0)
            .with_max_pixels(1 << 29);
        let fused_1t = heifer::decode_rgba8(&bytes, &opts1).unwrap();
        let fused_mt = heifer::decode_rgba8(&bytes, &opts_mt).unwrap();
        assert_eq!(
            (fused_1t.width, fused_1t.height, fused_1t.bit_depth),
            (fused_mt.width, fused_mt.height, fused_mt.bit_depth),
            "{name}"
        );
        assert!(
            fused_1t.data == fused_mt.data,
            "{name}: 1t vs multi-thread fused"
        );

        let fused_wide = heifer::decode_with_options(&bytes, &opts1).unwrap();
        assert!(fused_1t.data == fused_wide.to_rgba8(), "{name}: u8 vs u16");

        if let Some((without_irot, angle)) = bytes_without_irot(&bytes) {
            let unfused = heifer::decode_rgba8(&without_irot, &opts_mt)
                .unwrap()
                .rotate_ccw(angle);
            assert_eq!(
                (fused_1t.width, fused_1t.height),
                (unfused.width, unfused.height),
                "{name}"
            );
            assert!(
                fused_1t.data == unfused.data,
                "{name}: fused vs unfused rotation"
            );
        }
    }
}

/// Independent checks on fetched real fixtures across alpha, transforms, HDR gain maps,
/// depth/auxiliary items, metadata, thumbnails, and parity across all public entry points.
#[test]
fn real_fixtures_feature_checks_and_entry_point_parity() {
    use std::io::Cursor;

    let options = heifer::Options::new().with_max_threads(1);
    let check_parity = |name: &str, bytes: &[u8]| {
        let info = heifer::read_info(bytes).unwrap_or_else(|e| panic!("{name} info: {e}"));
        let info_rdr = heifer::read_info_reader(Cursor::new(bytes))
            .unwrap_or_else(|e| panic!("{name} info_reader: {e}"));
        assert_eq!(info, info_rdr, "{name}: info parity");

        #[cfg(feature = "metadata")]
        {
            let meta = heifer::read_metadata(bytes).unwrap_or_else(|e| panic!("{name} meta: {e}"));
            let meta_rdr = heifer::read_metadata_reader(Cursor::new(bytes))
                .unwrap_or_else(|e| panic!("{name} meta_reader: {e}"));
            assert_eq!(meta, meta_rdr, "{name}: metadata parity");
        }

        let full = heifer::decode_with_options(bytes, &options)
            .unwrap_or_else(|e| panic!("{name} decode: {e}"));
        assert_eq!(
            (info.width, info.height, info.bit_depth, info.has_alpha),
            (full.width, full.height, full.bit_depth, full.has_alpha),
            "{name}: info vs decode"
        );
        assert_eq!(
            heifer::decode_reader_with_options(Cursor::new(bytes), &options).unwrap(),
            full,
            "{name}: reader parity"
        );
        let full_8 = heifer::decode_rgba8(bytes, &options).unwrap();
        assert_eq!(
            heifer::decode_reader_rgba8(Cursor::new(bytes), &options).unwrap(),
            full_8,
            "{name}: rgba8 reader parity"
        );
        #[cfg(feature = "color")]
        {
            let srgb_8 = heifer::decode_srgb_rgba8(bytes, &options).unwrap();
            assert_eq!(
                heifer::decode_reader_srgb_rgba8(Cursor::new(bytes), &options).unwrap(),
                srgb_8,
                "{name}: srgb_rgba8 reader parity"
            );
        }
        let region = heifer::Region::new(
            full.width / 4,
            full.height / 4,
            full.width.min(37),
            full.height.min(29),
        );
        let expected_roi = full.crop(region.x, region.y, region.width, region.height);
        assert_eq!(
            heifer::decode_region_with_options(bytes, region, &options).unwrap(),
            expected_roi,
            "{name}: region parity"
        );
        assert_eq!(
            heifer::decode_reader_region_with_options(Cursor::new(bytes), region, &options)
                .unwrap(),
            expected_roi,
            "{name}: reader region parity"
        );
        let preview_opts = heifer::PreviewOptions::new(160, 160)
            .with_to_srgb(cfg!(feature = "color"))
            .with_decode_options(options);
        assert_eq!(
            heifer::decode_preview_rgba8(bytes, &preview_opts).unwrap(),
            heifer::decode_reader_preview_rgba8(Cursor::new(bytes), &preview_opts).unwrap(),
            "{name}: preview reader parity"
        );
        #[cfg(feature = "image")]
        {
            let decoder =
                heifer::image_crate::HeifDecoder::with_options(Cursor::new(bytes), &options)
                    .unwrap();
            let img = image::DynamicImage::from_decoder(decoder).unwrap();
            assert_eq!(img.width(), full.width, "{name}: image width");
            assert_eq!(img.height(), full.height, "{name}: image height");
            if full.bit_depth == 8 {
                assert_eq!(
                    img.to_rgba8().as_raw(),
                    &full_8.data,
                    "{name}: image pixels"
                );
            } else {
                // On 10- and 12-bit images, `HeifDecoder` yields 16-bit samples while
                // `decode_rgba8` converts directly at 8 bits (may differ by at most 1).
                let rgba8 = img.to_rgba8();
                assert!(
                    rgba8
                        .as_raw()
                        .iter()
                        .zip(&full_8.data)
                        .all(|(&a, &b)| a.abs_diff(b) <= 1),
                    "{name}: 10/12-bit image pixels differ by more than 1"
                );
            }
        }
        full
    };

    // Alpha, transforms, and metadata photos.
    for name in [
        "alpha.heic",
        "mirrored.heic",
        "iden_rotated.heic",
        "real/heif__RGBA_8__128x128.heif",
        "real/heif__RGBA_10__128x128.heif",
        "real/heif__LA_8__128x128.heif",
        "real/heif_other__arrow.heic",
        "real/heif_other__spatial_photo.heic",
        "real/heif_special__aux_YCbCr.heic",
    ] {
        let Some(bytes) = load(name) else { continue };
        let img = check_parity(name, &bytes);
        if name.contains("RGBA_") || name.contains("LA_") {
            assert!(img.has_alpha, "{name}: expected alpha");
        }
    }

    // ISO 21496-1 `tmap` gain map, HDR decoding, and embedded thumbnail on Samsung photo.
    if let Some(samsung) = load("real/heif_special__aux_YCbCr.heic") {
        let mt = heifer::Options::new().with_max_threads(4);
        #[cfg(feature = "hdr")]
        {
            let gm = heifer::read_gain_map(&samsung)
                .unwrap()
                .expect("Samsung ISO 21496-1 gain map");
            let gm_rdr = heifer::read_gain_map_reader(Cursor::new(&samsung), &mt)
                .unwrap()
                .expect("Samsung gain map reader");
            assert_eq!(gm, gm_rdr);
            assert!(gm.headroom > 1.0);
            let hdr =
                heifer::decode_hdr_with_options(&samsung, &mt, heifer::APPLE_MAX_HEADROOM).unwrap();
            let hdr_rdr = heifer::decode_hdr_reader_with_options(
                Cursor::new(&samsung),
                &mt,
                heifer::APPLE_MAX_HEADROOM,
            )
            .unwrap();
            assert_eq!(hdr, hdr_rdr);
            assert!(hdr.headroom > 1.0 && !hdr.gain_map_failed);
            let roi = heifer::Region::new(100, 120, 64, 48);
            assert_eq!(
                heifer::decode_hdr_region_with_options(
                    &samsung,
                    roi,
                    &mt,
                    heifer::APPLE_MAX_HEADROOM
                )
                .unwrap(),
                heifer::decode_hdr_reader_region_with_options(
                    Cursor::new(&samsung),
                    roi,
                    &mt,
                    heifer::APPLE_MAX_HEADROOM,
                )
                .unwrap()
            );
        }
        let thumb = heifer::decode_thumbnail_with_options(&samsung, &mt)
            .unwrap()
            .expect("Samsung thumbnail");
        let thumb_rdr = heifer::decode_thumbnail_reader_with_options(Cursor::new(&samsung), &mt)
            .unwrap()
            .expect("Samsung thumbnail reader");
        assert_eq!(thumb, thumb_rdr);
    }

    // Auxiliary depth/gain-map items, HDR, thumbnail, and reader parity on iPhone photo.
    if let Some(pug) = load("real/heif_other__pug.heic") {
        let mt = heifer::Options::new().with_max_threads(4);
        #[cfg(feature = "hdr")]
        {
            assert_eq!(
                heifer::read_gain_map(&pug).unwrap(),
                heifer::read_gain_map_reader(Cursor::new(&pug), &mt).unwrap()
            );
            let hdr =
                heifer::decode_hdr_with_options(&pug, &mt, heifer::APPLE_MAX_HEADROOM).unwrap();
            let hdr_rdr = heifer::decode_hdr_reader_with_options(
                Cursor::new(&pug),
                &mt,
                heifer::APPLE_MAX_HEADROOM,
            )
            .unwrap();
            assert_eq!(hdr, hdr_rdr);
            let roi = heifer::Region::new(100, 120, 64, 48);
            assert_eq!(
                heifer::decode_hdr_region_with_options(&pug, roi, &mt, heifer::APPLE_MAX_HEADROOM)
                    .unwrap(),
                heifer::decode_hdr_reader_region_with_options(
                    Cursor::new(&pug),
                    roi,
                    &mt,
                    heifer::APPLE_MAX_HEADROOM,
                )
                .unwrap()
            );
        }
        assert_eq!(
            heifer::decode_thumbnail_with_options(&pug, &mt).unwrap(),
            heifer::decode_thumbnail_reader_with_options(Cursor::new(&pug), &mt).unwrap()
        );
        let aux = heifer::auxiliary_images(&pug).unwrap();
        assert!(!aux.is_empty(), "expected auxiliary items on pug.heic");
        for a in aux {
            let decoded = heifer::decode_auxiliary_with_options(&pug, a.id, &mt).unwrap();
            assert!(decoded.width > 0 && decoded.height > 0);
        }
    }
}
