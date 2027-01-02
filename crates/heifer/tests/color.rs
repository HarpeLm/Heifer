//! Colour management: `decode_srgb`, and the ICC profile the encoder writes.

use heifer::{EncodeOptions, Image, Metadata};
use heifer_isobmff::HeifFile;
use heifer_isobmff::boxes::{ColorInfo, Property};

fn load(name: &str) -> Option<Vec<u8>> {
    let path = format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let data = std::fs::read(&path).ok();
    if data.is_none() {
        eprintln!("skipping: {path} not found (run scripts/fetch-fixtures.sh)");
    }
    data
}

/// The sRGB profile of the system, or `None` where there is none (CI runners other than macOS).
fn srgb_profile() -> Option<Vec<u8>> {
    std::fs::read("/System/Library/ColorSync/Profiles/sRGB Profile.icc").ok()
}

/// The `colr` properties of an item, descriptor before transformative ones.
fn colors(file: &HeifFile<'_>, id: heifer_isobmff::ItemId) -> Vec<ColorInfo> {
    file.item_properties(id)
        .unwrap()
        .filter_map(|p| match p {
            Property::Color(c) => Some(c.clone()),
            _ => None,
        })
        .collect()
}

/// A small RGB gradient, opaque.
fn gradient(width: u32, height: u32) -> Image {
    let mut image = Image::filled(width, height, 8, [0, 0, 0, 255]);
    for y in 0..height {
        for x in 0..width {
            let i = (y * width + x) as usize;
            image.data[i * 4] = u16::from((x * 255 / width.max(1)) as u8);
            image.data[i * 4 + 1] = u16::from((y * 255 / height.max(1)) as u8);
            image.data[i * 4 + 2] = u16::from(((x + y) * 255 / (width + height).max(1)) as u8);
        }
    }
    image
}

#[test]
fn files_without_colour_information_are_left_as_coded() {
    // These fixtures carry neither an ICC profile nor `nclx`: `decode_srgb` cannot know the
    // colour space, so it returns the samples untouched.
    for name in ["alpha.heic", "grid.heic", "single_image.heic"] {
        let Some(bytes) = load(name) else { continue };
        let raw = heifer::decode(&bytes).unwrap();
        let srgb = heifer::decode_srgb(&bytes).unwrap();
        assert_eq!((srgb.width, srgb.height), (raw.width, raw.height), "{name}");
        assert!(srgb.data == raw.data, "{name}: samples changed");
    }
}

#[test]
fn nclx_srgb_files_are_left_as_coded() {
    // Our own encoder tags sRGB files with `nclx` (BT.709 primaries, sRGB transfer): converting
    // them to sRGB must be a no-op.
    let rgba: Vec<u8> = (0..64 * 48)
        .flat_map(|i| {
            let v = (i % 256) as u8;
            [v, v.wrapping_mul(3), v.wrapping_mul(7), 255]
        })
        .collect();
    let bytes = heifer::encode_rgba8(64, 48, &rgba, &EncodeOptions::default()).unwrap();
    let raw = heifer::decode(&bytes).unwrap();
    let srgb = heifer::decode_srgb(&bytes).unwrap();
    assert!(srgb.data == raw.data);
    assert!(
        heifer::decode_srgb_rgba8(&bytes, &heifer::Options::default())
            .unwrap()
            .data
            == heifer::decode_rgba8(&bytes, &heifer::Options::default())
                .unwrap()
                .data
    );
}

#[test]
fn icc_profile_is_applied_to_the_decoded_image() {
    // `heif_other__pug.heic` carries a Display P3 ICC profile: converting to sRGB must move the
    // samples (a large gamut maps outside sRGB) without changing the image's shape.
    let Some(bytes) = load("real/heif_other__pug.heic") else {
        return;
    };
    let raw = heifer::decode(&bytes).unwrap();
    let srgb = heifer::decode_srgb(&bytes).unwrap();
    assert_eq!((srgb.width, srgb.height), (raw.width, raw.height));
    assert_eq!(srgb.has_alpha, raw.has_alpha);
    let changed = raw
        .data
        .iter()
        .zip(&srgb.data)
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        changed > raw.data.len() / 4,
        "the ICC profile was ignored ({changed} samples changed)"
    );
    // The 8-bit variant agrees with the wide one on 8-bit files.
    if raw.bit_depth <= 8 {
        let narrow = heifer::decode_srgb_rgba8(&bytes, &heifer::Options::default()).unwrap();
        assert!(narrow.data == srgb.to_rgba8());
    }
}

#[test]
fn icc_profile_replaces_nclx_on_every_item() {
    let Some(icc) = srgb_profile() else {
        eprintln!("skipping: no system sRGB profile");
        return;
    };
    let image = gradient(4200, 1000); // a grid of four tiles, plus a thumbnail
    let metadata = Metadata::new().with_icc_profile(icc.clone());
    let bytes = heifer::encode_with_metadata(&image, &metadata, &EncodeOptions::default()).unwrap();

    let file = HeifFile::parse(&bytes).unwrap();
    let grid = file.primary_id;
    assert!(file.item(grid).unwrap().item_type.0 == *b"grid");
    let mut items = vec![grid];
    items.extend_from_slice(file.referenced_items(grid, b"dimg")); // tiles
    items.extend(file.referencing_items(grid, b"thmb")); // thumbnail
    for id in items {
        let colors = colors(&file, id);
        assert_eq!(colors.len(), 1, "item {id}: {colors:?}");
        match &colors[0] {
            ColorInfo::Icc(embedded) => assert_eq!(embedded, &icc),
            other => panic!("item {id}: expected the ICC profile, got {other:?}"),
        }
    }

    // The profile is read back, and decoding to sRGB succeeds.
    let read = heifer::read_metadata(&bytes).unwrap();
    assert_eq!(read.icc_profile.as_deref(), Some(icc.as_slice()));
    heifer::decode_srgb(&bytes).unwrap();
}

#[test]
fn srgb_icc_conversion_is_nearly_the_identity() {
    let Some(icc) = srgb_profile() else {
        eprintln!("skipping: no system sRGB profile");
        return;
    };
    let image = gradient(64, 48);
    let metadata = Metadata::new().with_icc_profile(icc);
    let options = EncodeOptions::new().with_quality(100);
    let bytes = heifer::encode_with_metadata(&image, &metadata, &options).unwrap();

    // The file is tagged sRGB (through its profile): converting to sRGB must not move the
    // samples. Comparing `decode_srgb` to `decode` isolates the profile conversion from the
    // (lossy) codec round trip.
    let raw = heifer::decode(&bytes).unwrap();
    let decoded = heifer::decode_srgb(&bytes).unwrap();
    let max = raw
        .data
        .iter()
        .zip(&decoded.data)
        .map(|(a, b)| i32::from(*a).abs_diff(i32::from(*b)))
        .max()
        .unwrap();
    assert!(max <= 1, "the sRGB profile changed the samples by {max}");
}

/// Deterministic Display P3 matrix/TRC ICC v2 profile (D50-adapted colourants + sRGB `para` 3).
fn display_p3_profile() -> Vec<u8> {
    let s15 = |v: f32| ((v * 65536.0) as i32).to_be_bytes();
    let xyz = |v: [f32; 3]| {
        let mut out = b"XYZ \0\0\0\0".to_vec();
        for c in v {
            out.extend_from_slice(&s15(c));
        }
        out
    };
    let mut para = b"para\0\0\0\0\0\x03\0\0".to_vec();
    for v in [2.4f32, 1.0 / 1.055, 0.055 / 1.055, 0.077_399, 0.040_45] {
        para.extend_from_slice(&s15(v));
    }
    let tags: [(&[u8; 4], Vec<u8>); 7] = [
        (b"wtpt", xyz([0.964_203, 1.0, 0.824_905])),
        (b"rXYZ", xyz([0.515_076, 0.241_165, -0.001_053])),
        (b"gXYZ", xyz([0.291_946, 0.692_230, 0.041_885])),
        (b"bXYZ", xyz([0.157_181, 0.066_589, 0.784_546])),
        (b"rTRC", para.clone()),
        (b"gTRC", para.clone()),
        (b"bTRC", para),
    ];
    let mut out = vec![0u8; 128];
    out[8] = 2;
    out[9] = 0x10;
    out[12..16].copy_from_slice(b"mntr");
    out[16..20].copy_from_slice(b"RGB ");
    out[20..24].copy_from_slice(b"XYZ ");
    out[36..40].copy_from_slice(b"acsp");
    for (i, v) in [0.964_203f32, 1.0, 0.824_905].iter().enumerate() {
        out[68 + 4 * i..72 + 4 * i].copy_from_slice(&s15(*v));
    }
    out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
    let mut offset = 132 + 12 * tags.len();
    for (sig, data) in &tags {
        out.extend_from_slice(*sig);
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tags {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let size = out.len() as u32;
    out[..4].copy_from_slice(&size.to_be_bytes());
    out
}

/// Little-endian TIFF with IFD0: Make (`Apple`) and Orientation = 6 (90° CW).
fn exif_orientation_6() -> Vec<u8> {
    let mut d = b"II*\0".to_vec();
    d.extend_from_slice(&8u32.to_le_bytes());
    d.extend_from_slice(&2u16.to_le_bytes());
    // Make (0x010F): ASCII, count 6, offset 38
    d.extend_from_slice(&0x010Fu16.to_le_bytes());
    d.extend_from_slice(&2u16.to_le_bytes());
    d.extend_from_slice(&6u32.to_le_bytes());
    d.extend_from_slice(&38u32.to_le_bytes());
    // Orientation (0x0112): SHORT, count 1, value 6
    d.extend_from_slice(&0x0112u16.to_le_bytes());
    d.extend_from_slice(&3u16.to_le_bytes());
    d.extend_from_slice(&1u32.to_le_bytes());
    d.extend_from_slice(&[6, 0, 0, 0]);
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(b"Apple\0");
    d
}

fn psnr_10bit(a: &[u16], b: &[u16]) -> f64 {
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in 0..3 {
            let d = f64::from(pa[c]) - f64::from(pb[c]);
            sum += d * d;
            count += 1;
        }
    }
    let mse = sum / count as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (1023.0f64 * 1023.0 / mse).log10()
    }
}

#[test]
fn export_10bit_display_p3_with_exif_xmp_iptc_round_trips() {
    use heifer_hevc_dec::nal::NalUnit;
    use heifer_hevc_dec::params::ParameterSets;

    let (w, h) = (600u32, 520u32);
    let mut image = Image::filled(w, h, 10, [0, 0, 0, 1023]);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            image.data[i * 4] = (150 + (x * 800) / (w - 1)) as u16;
            image.data[i * 4 + 1] = (950 - (y * 800) / (h - 1)) as u16;
            image.data[i * 4 + 2] = (150 + ((x + y) * 500) / (w + h - 2)) as u16;
        }
    }

    let xmp = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">heifer-p3</x:xmpmeta>".to_vec();
    let mut iptc = b"\x1c\x02\x5a\x00\x05Paris".to_vec();
    iptc.extend_from_slice(b"\x1c\x02\x19\x00\x06heifer");
    let options = EncodeOptions::new().with_quality(90);

    let mut profiles = vec![display_p3_profile()];
    if let Ok(sys_p3) = std::fs::read("/System/Library/ColorSync/Profiles/Display P3.icc") {
        profiles.push(sys_p3);
    }

    for p3 in profiles {
        let meta = Metadata::new()
            .with_icc_profile(p3.clone())
            .with_exif(exif_orientation_6())
            .with_xmp(xmp.clone())
            .with_iptc(iptc.clone());
        let heic = heifer::encode_with_metadata(&image, &meta, &options).unwrap();

        let info = heifer::read_info(&heic).unwrap();
        assert_eq!(
            (info.width, info.height, info.bit_depth, info.has_alpha),
            (w, h, 10, false)
        );

        let raw = heifer::decode(&heic).unwrap();
        assert_eq!((raw.width, raw.height, raw.bit_depth), (w, h, 10));
        let p = psnr_10bit(&image.data, &raw.data);
        assert!(p > 38.0, "10-bit PSNR too low: {p:.2} dB");

        let srgb = heifer::decode_srgb(&heic).unwrap();
        assert_eq!((srgb.width, srgb.height, srgb.bit_depth), (w, h, 10));
        let moved = raw
            .data
            .chunks_exact(4)
            .zip(srgb.data.chunks_exact(4))
            .filter(|(a, b)| a[..3] != b[..3])
            .count();
        assert!(
            moved > (w * h) as usize / 2,
            "expected Display P3 -> sRGB conversion on wide-gamut gradient (moved {moved})"
        );

        let got_meta = heifer::read_metadata(&heic).unwrap();
        assert_eq!(got_meta.icc_profile.as_deref(), Some(p3.as_slice()));
        assert_eq!(got_meta.xmp.as_deref(), Some(xmp.as_slice()));
        assert_eq!(got_meta.iptc.as_deref(), Some(iptc.as_slice()));
        let parsed_iptc = heifer::Iptc::parse(got_meta.iptc.as_deref().unwrap()).unwrap();
        assert_eq!(parsed_iptc.city().as_deref(), Some("Paris"));
        assert_eq!(parsed_iptc.keywords(), vec!["heifer"]);
        let parsed_exif = got_meta.exif_fields().unwrap();
        assert_eq!(parsed_exif.make(), Some("Apple"));
        assert_eq!(parsed_exif.orientation(), Some(1));

        let file = HeifFile::parse(&heic).unwrap();
        let grid = file.primary_id;
        let mut items = vec![grid];
        items.extend_from_slice(file.referenced_items(grid, b"dimg"));
        items.extend(file.referencing_items(grid, b"thmb"));
        for id in items {
            let colrs = colors(&file, id);
            assert_eq!(colrs.len(), 1, "item {id}: {colrs:?}");
            assert!(matches!(&colrs[0], ColorInfo::Icc(icc) if icc == &p3));
        }

        let first_tile = file
            .referenced_items(grid, b"dimg")
            .first()
            .copied()
            .unwrap_or(grid);
        let cfg = file.hevc_config(first_tile).unwrap().unwrap();
        assert_eq!((cfg.profile_idc, cfg.bit_depth_luma), (2, 10));
        let mut sets = ParameterSets::default();
        for nal in &cfg.nal_units {
            sets.add(&NalUnit::parse(nal).unwrap()).unwrap();
        }
        let sps = sets.sps.iter().flatten().next().unwrap();
        let vui = sps.vui.as_ref().expect("SPS VUI must be present");
        assert_eq!(
            (
                vui.colour_primaries,
                vui.transfer_characteristics,
                vui.matrix_coeffs
            ),
            (2, 2, 6)
        );
    }
}

#[test]
fn output_color_spaces_custom_icc_and_direct_hdr_encode_work() {
    use heifer_isobmff::boxes::{ColorInfo, Property};

    let image = Image::filled(8, 8, 10, [600, 400, 200, 1023]);
    let pq_opts = EncodeOptions::new().with_hdr_pq().with_quality(90);
    let mut clli = heifer::ContentLightLevel::default();
    clli.max_content_light_level = 1000;
    clli.max_pic_average_light_level = 400;
    let meta = Metadata::new().with_content_light_level(clli);
    let heic_pq = heifer::encode_with_metadata(&image, &meta, &pq_opts).unwrap();

    let file = heifer::HeifFile::parse(&heic_pq).unwrap();
    let has_pq_nclx = file.item_properties(file.primary_id).unwrap().any(|p| {
        matches!(
            p,
            Property::Color(ColorInfo::Nclx {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                ..
            })
        )
    });
    assert!(has_pq_nclx);
    assert_eq!(
        file.content_light_level(file.primary_id)
            .unwrap()
            .map(Into::into),
        Some(clli)
    );

    let rec2020 = heifer::decode_color_space(&heic_pq, heifer::OutputColorSpace::Rec2020).unwrap();
    let adobe = heifer::decode_color_space(&heic_pq, heifer::OutputColorSpace::AdobeRgb).unwrap();
    assert_eq!((rec2020.width, rec2020.height), (8, 8));
    assert_eq!((adobe.width, adobe.height), (8, 8));

    let p3_icc = display_p3_profile();
    let to_p3 = heifer::decode_to_icc(
        &heic_pq,
        &p3_icc,
        heifer::RenderingIntent::RelativeColorimetric,
        true,
        &heifer::Options::default(),
    )
    .unwrap();
    assert_eq!((to_p3.width, to_p3.height), (8, 8));

    let hlg_opts = EncodeOptions::new().with_hdr_hlg().with_quality(90);
    let heic_hlg = heifer::encode_with_metadata(&image, &meta, &hlg_opts).unwrap();
    let file_hlg = heifer::HeifFile::parse(&heic_hlg).unwrap();
    let has_hlg_nclx = file_hlg
        .item_properties(file_hlg.primary_id)
        .unwrap()
        .any(|p| {
            matches!(
                p,
                Property::Color(ColorInfo::Nclx {
                    primaries: 9,
                    transfer: 18,
                    matrix: 9,
                    ..
                })
            )
        });
    assert!(has_hlg_nclx);
}

fn wrap_hevc_with_nclx(
    picture: &heifer_hevc_enc::encoder::EncodedPicture,
    bit_depth: u8,
    primaries: u16,
    transfer: u16,
    matrix: u16,
    full_range: bool,
) -> Vec<u8> {
    use heifer_isobmff::boxes::HevcConfig;
    use heifer_isobmff::writer::{HeifWriter, ImageSpec};

    let config = HevcConfig::new(
        picture.profile_idc,
        picture.level_idc,
        picture.chroma_format,
        bit_depth,
        picture.parameter_sets.clone(),
    );
    let mut spec = ImageSpec::new(picture.width, picture.height, config, &picture.slices);
    spec.color = Some(ColorInfo::Nclx {
        primaries,
        transfer,
        matrix,
        full_range,
    });
    let mut writer = HeifWriter::new();
    let id = writer.add_image(&spec);
    writer.set_primary(id);
    writer.finish()
}

#[test]
fn h273_matrices_11_14_16_17_decode_and_15_remains_unsupported() {
    use heifer_hevc_enc::encoder::{
        ChromaFormat, CodingOptions, EncoderConfig, Planes16, encode_picture16_with,
    };

    let (w, h) = (8u32, 8u32);
    let n = (w * h) as usize;
    let coding = CodingOptions::new(ChromaFormat::Chroma444, true);

    // 1. Lossless 8-bit RGB round-trip encoded as 10-bit 4:4:4 YCgCo-Re (matrix 16).
    let rgb: Vec<[i32; 3]> = (0..n)
        .map(|i| {
            [
                ((i * 37) % 256) as i32,
                ((i * 73 + 19) % 256) as i32,
                ((i * 11 + 200) % 256) as i32,
            ]
        })
        .collect();
    let mut y = Vec::with_capacity(n);
    let mut cg = Vec::with_capacity(n);
    let mut co = Vec::with_capacity(n);
    for &[r, g, b] in &rgb {
        let co_v = r - b;
        let t = b + (co_v >> 1);
        let cg_v = g - t;
        let y_v = t + (cg_v >> 1);
        y.push(y_v as u16);
        cg.push((cg_v + 512) as u16);
        co.push((co_v + 512) as u16);
    }
    let pic_re = encode_picture16_with(
        w,
        h,
        Planes16 {
            y: &y,
            chroma: Some((&cg, &co)),
            bit_depth: 10,
        },
        &coding,
        &EncoderConfig::default(),
    )
    .unwrap();
    let heic_re = wrap_hevc_with_nclx(&pic_re, 10, 1, 13, 16, true);
    let decoded_re = heifer::decode(&heic_re).unwrap();
    assert_eq!(decoded_re.bit_depth, 8);
    for (px, &[r, g, b]) in decoded_re.data.chunks_exact(4).zip(&rgb) {
        assert_eq!(&px[..3], &[r as u16, g as u16, b as u16]);
    }

    // 2. YCgCo-Ro (matrix 17), YDzDx (11), ICtCp (14) all decode without Unsupported.
    let neutral = vec![512u16; n];
    let pic_neutral = encode_picture16_with(
        w,
        h,
        Planes16 {
            y: &neutral,
            chroma: Some((&neutral, &neutral)),
            bit_depth: 10,
        },
        &coding,
        &EncoderConfig::default(),
    )
    .unwrap();

    let heic_ro = wrap_hevc_with_nclx(&pic_neutral, 10, 1, 13, 17, true);
    assert_eq!(heifer::decode(&heic_ro).unwrap().bit_depth, 9);

    let heic_ydzdx = wrap_hevc_with_nclx(&pic_neutral, 10, 10, 16, 11, true);
    assert_eq!(heifer::decode(&heic_ydzdx).unwrap().bit_depth, 10);

    // ICtCp (14) paired with PQ (16) and HLG (18) on BT.2020 (9), including HDR & tone-map paths.
    for transfer in [16u16, 18u16] {
        let heic_ictcp = wrap_hevc_with_nclx(&pic_neutral, 10, 9, transfer, 14, true);
        let raw = heifer::decode(&heic_ictcp).unwrap();
        assert_eq!((raw.width, raw.height, raw.bit_depth), (w, h, 10));
        let hdr = heifer::decode_hdr(&heic_ictcp).unwrap();
        assert_eq!((hdr.width, hdr.height), (w, h));
        let srgb = heifer::decode_srgb(&heic_ictcp).unwrap();
        assert_eq!((srgb.width, srgb.height), (w, h));
    }

    // 3. Matrix 15 (IPT-C2) stays refused because it requires Dolby Vision RPU reshaping metadata.
    let heic_ipt = wrap_hevc_with_nclx(&pic_neutral, 10, 9, 16, 15, true);
    assert!(matches!(
        heifer::decode(&heic_ipt),
        Err(heifer::Error::Unsupported(msg)) if msg.contains("colour matrix 15")
    ));
}

#[test]
fn smpte_428_xyz_nclx_decodes_to_srgb() {
    use heifer_hevc_enc::encoder::{
        ChromaFormat, CodingOptions, EncoderConfig, Planes16, encode_picture16_with,
    };

    // D65 white [0.950456, 1.0, 1.089058] encoded with ST 428-1 transfer V = (48 * L / 52.37)^(1/2.6)
    // in 10-bit GBR (matrix 0: planes are G=Y, B=Z, R=X).
    let enc = |l: f64| ((48.0 * l / 52.37).powf(1.0 / 2.6) * 1023.0).round() as u16;
    let (w, h) = (8u32, 8u32);
    let n = (w * h) as usize;
    let pic = encode_picture16_with(
        w,
        h,
        Planes16 {
            y: &vec![enc(1.0); n],
            chroma: Some((&vec![enc(1.089_058); n], &vec![enc(0.950_456); n])),
            bit_depth: 10,
        },
        &CodingOptions::new(ChromaFormat::Chroma444, true),
        &EncoderConfig::default(),
    )
    .unwrap();
    let heic = wrap_hevc_with_nclx(&pic, 10, 10, 17, 0, true);
    let srgb = heifer::decode_srgb(&heic).unwrap();
    assert_eq!((srgb.width, srgb.height, srgb.bit_depth), (w, h, 10));
    for c in 0..3 {
        assert!(
            srgb.data[c] >= 1015,
            "expected D65 XYZ white -> sRGB white, got {:?}",
            &srgb.data[..3]
        );
    }
}

/// `read_info` must give the depth of the decoded pixels, wherever a file says that its pictures
/// are YCgCo-Re (16) or -Ro (17), which are coded 2 or 1 bits deeper.
#[test]
fn info_gives_the_decoded_depth_of_ycgco_r() {
    use heifer_hevc_enc::encoder::{
        ChromaFormat, CodingOptions, EncoderConfig, Planes16, encode_picture16_with,
    };
    use heifer_isobmff::boxes::HevcConfig;
    use heifer_isobmff::writer::{HeifWriter, ImageSpec, SequenceTrack};

    fn check(name: &str, file: &[u8], depth: u8) {
        let info = heifer::read_info(file).unwrap();
        assert_eq!(info.bit_depth, depth, "{name}");
        let reader = heifer::read_info_reader(std::io::Cursor::new(file)).unwrap();
        assert_eq!(info, reader, "{name}");
        if !info.has_primary_image {
            let frame = heifer::decode_sequence_frame(file, 0).unwrap();
            assert_eq!(frame.bit_depth, depth, "{name}");
            return;
        }
        let image = heifer::decode(file).unwrap();
        assert_eq!(image.bit_depth, depth, "{name}");
        let region = heifer::decode_region(file, heifer::Region::new(8, 8, 8, 8)).unwrap();
        assert_eq!(region, image.crop(8, 8, 8, 8), "{name}");
        let preview = heifer::PreviewOptions::new(16, 16);
        assert!(
            heifer::decode_preview_rgba8(file, &preview).is_ok(),
            "{name}"
        );
    }

    let samples: Vec<u16> = (0..64 * 64).map(|i| 400 + i % 128).collect();
    for (matrix, depth) in [(16, 8), (17, 9)] {
        // The matrix is only in the stream, not in an `nclx` property.
        let picture = encode_picture16_with(
            64,
            64,
            Planes16 {
                y: &samples,
                chroma: Some((&samples, &samples)),
                bit_depth: 10,
            },
            &CodingOptions::new(ChromaFormat::Chroma444, false),
            &EncoderConfig::default().with_colour((1, 13, matrix)),
        )
        .unwrap();
        let config = HevcConfig::new(
            picture.profile_idc,
            picture.level_idc,
            picture.chroma_format,
            10,
            picture.parameter_sets.clone(),
        );
        let spec = ImageSpec::new(64, 64, config.clone(), &picture.slices);
        let mut writer = HeifWriter::new();
        let image = writer.add_image(&spec);
        check("hvc1", &writer.finish(), depth);

        let mut writer = HeifWriter::new();
        let tiles = [writer.add_image(&spec), writer.add_image(&spec)];
        let grid = writer.add_grid(1, 2, 128, 64, &tiles, None, None);
        writer.set_primary(grid);
        check("grid", &writer.finish(), depth);

        let mut writer = HeifWriter::new();
        writer.add_image(&spec);
        let overlay = writer.add_overlay(64, 64, [0, 0, 0, 65535], &[(image, 0, 0)], None);
        writer.set_primary(overlay);
        check("iovl", &writer.finish(), depth);

        // Parameter sets in the data, where `hvc1` allows none, that contradict `hvcC`.
        let other = encode_picture16_with(
            64,
            64,
            Planes16 {
                y: &samples,
                chroma: Some((&samples, &samples)),
                bit_depth: 10,
            },
            &CodingOptions::new(ChromaFormat::Chroma444, false),
            &EncoderConfig::default().with_colour((1, 13, 1)),
        )
        .unwrap();
        let data = [other.parameter_sets, other.slices].concat();
        let mut writer = HeifWriter::new();
        writer.add_image(&ImageSpec::new(64, 64, config.clone(), &data));
        assert!(heifer::decode(&writer.finish()).is_err());

        let mut track = SequenceTrack::new(64, 64, 10, config);
        track.add_sample(&picture.slices, 1, true);
        let mut writer = HeifWriter::new();
        writer.set_sequence(track);
        check("sequence", &writer.finish(), depth);
    }

    #[cfg(all(feature = "avif", feature = "avif-encoder"))]
    for (matrix, depth) in [(16, 8), (17, 9)] {
        use heifer_av1_enc::encoder as av1;
        let planes = av1::Planes {
            y: &samples,
            chroma: Some((&samples, &samples)),
            bit_depth: 10,
        };
        let config = av1::EncoderConfig::default()
            .with_chroma_format(av1::ChromaFormat::Yuv444)
            .with_colour((1, 13, matrix));
        let picture = av1::encode_image(64, 64, planes, &config).unwrap();
        // The sequence header is optional in `av1C`.
        for header in [picture.sequence_header.clone(), Vec::new()] {
            let config = heifer_isobmff::boxes::Av1Config::new(
                picture.profile,
                picture.level_idx,
                10,
                false,
                false,
                false,
                header,
            );
            let mut track = SequenceTrack::new_av1(64, 64, 10, config.clone());
            track.add_av1_sample(&picture.data, 1, true);
            let mut writer = HeifWriter::new();
            writer.set_sequence(track);
            check("av01 sequence", &writer.finish(), depth);

            let spec = heifer_isobmff::writer::Av1ImageSpec::new(64, 64, config, &picture.data);
            for grid in [false, true] {
                let mut writer = HeifWriter::new();
                let tiles = [writer.add_av1_image(&spec), writer.add_av1_image(&spec)];
                if grid {
                    let id = writer.add_grid(1, 2, 128, 64, &tiles, None, None);
                    writer.set_primary(id);
                }
                check("av01", &writer.finish(), depth);
            }
        }
    }
}
