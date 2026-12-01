//! PQ and HLG transfer characteristics, in `decode_hdr` and tone-mapped by `decode_srgb`.

use heifer::heifer_hevc_enc::encoder::{EncoderConfig, Planes, encode_picture};
use heifer::heifer_isobmff::boxes::{ColorInfo, HevcConfig};
use heifer::heifer_isobmff::writer::{HeifWriter, ImageSpec};
use heifer::{EncodeOptions, HdrImage, Image, decode_hdr, decode_srgb, encode, encode_hdr};

/// Sets the transfer characteristics of every `nclx` box: the primaries are two bytes after the
/// box type, the transfer the next two.
fn patch_transfer(bytes: &mut [u8], transfer: u16) {
    let mut patched = false;
    for at in 0..bytes.len().saturating_sub(8) {
        if &bytes[at..at + 4] == b"nclx" {
            bytes[at + 6..at + 8].copy_from_slice(&transfer.to_be_bytes());
            patched = true;
        }
    }
    assert!(patched, "the encoded file has no nclx box");
}

fn grey(value: u16) -> Image {
    Image::filled(32, 32, 8, [value, value, value, 255])
}

fn encode_grey(value: u16, transfer: u16) -> Vec<u8> {
    let mut bytes = encode(&grey(value), &EncodeOptions::default()).unwrap();
    patch_transfer(&mut bytes, transfer);
    bytes
}

/// Encodes a uniform 32×32 grey picture whose colour information is written only in the HEVC
/// VUI (as some HDR encoders do), with an optional `nclx` property.
fn encode_grey_vui(value: u8, colour: (u8, u8, u8), nclx: Option<(u16, u16)>) -> Vec<u8> {
    const SIZE: u32 = 32;
    let luma = [value; (SIZE * SIZE) as usize];
    let chroma = [128u8; (SIZE / 2 * SIZE / 2) as usize];
    let planes = Planes {
        y: &luma,
        chroma: Some((&chroma, &chroma)),
    };
    let config = EncoderConfig {
        colour,
        ..EncoderConfig::default()
    };
    let picture = encode_picture(SIZE, SIZE, planes, &config).unwrap();
    let config = HevcConfig {
        profile_idc: picture.profile_idc,
        level_idc: picture.level_idc,
        chroma_format: picture.chroma_format,
        bit_depth_luma: 8,
        bit_depth_chroma: 8,
        nal_length_size: 4,
        nal_units: picture.parameter_sets,
    };
    let mut writer = HeifWriter::new();
    let mut spec = ImageSpec::new(picture.width, picture.height, config, &picture.slices);
    spec.color = nclx.map(|(primaries, transfer)| ColorInfo::Nclx {
        primaries,
        transfer,
        matrix: 6,
        full_range: true,
    });
    let id = writer.add_image(&spec);
    writer.set_primary(id);
    writer.finish()
}

/// Four vertical bands of grey codes, 8 pixels wide each.
fn encode_bands(codes: [u16; 4], transfer: u16) -> Vec<u8> {
    let mut image = grey(0);
    for (i, px) in image.data.chunks_exact_mut(4).enumerate() {
        px[..3].fill(codes[i % 32 / 8]);
    }
    let mut bytes = encode(&image, &EncodeOptions::default().with_quality(100)).unwrap();
    patch_transfer(&mut bytes, transfer);
    bytes
}

/// The red sample at the centre of each band.
fn band_values<S: Copy + Into<u16>>(image: &Image<S>) -> [u16; 4] {
    std::array::from_fn(|band| image.data[(16 * 32 + band * 8 + 4) * 4].into())
}

#[test]
fn pq_is_tone_mapped_to_srgb() {
    // Black, a dark grey (about 35 cd/m²), the reference white and the brightest code.
    let bytes = encode_bands([0, 100, 148, 255], 16);
    let [black, dark, white, peak] = band_values(&decode_srgb(&bytes).unwrap());
    assert!(black <= 2, "{black}");
    // Below the knee the signal is only converted: PQ to linear, then sRGB.
    let expected = (linear_to_srgb(pq_to_linear(100.0 / 255.0)) * 255.0).round() as u16;
    assert!(dark.abs_diff(expected) <= 4, "{dark} vs {expected}");
    // The reference white stays bright without clipping, and the peak reaches SDR white.
    assert!((190..250).contains(&white), "{white}");
    assert!(peak >= 250, "{peak}");
    // The 8-bit API agrees.
    let narrow = band_values(&heifer::decode_srgb_rgba8(&bytes, &Default::default()).unwrap());
    assert_eq!(narrow, [black, dark, white, peak]);
}

#[test]
fn ten_bit_pq_is_tone_mapped_before_narrowing() {
    let mut image = Image::filled(64, 8, 10, [0, 0, 0, 1023]);
    for (i, px) in image.data.chunks_exact_mut(4).enumerate() {
        px[..3].fill((i % 64 * 16) as u16);
    }
    let mut bytes = encode(&image, &EncodeOptions::default().with_quality(100)).unwrap();
    patch_transfer(&mut bytes, 16);
    let wide = decode_srgb(&bytes).unwrap();
    assert_eq!(wide.bit_depth, 10);
    let narrow = heifer::decode_srgb_rgba8(&bytes, &Default::default()).unwrap();
    assert_eq!(narrow.data, wide.to_rgba8());
}

#[test]
fn hlg_is_tone_mapped_to_srgb() {
    let bytes = encode_bands([0, 100, 192, 255], 18);
    let [black, dark, white, peak] = band_values(&decode_srgb(&bytes).unwrap());
    assert!(black <= 2, "{black}");
    assert!(
        dark < white && white < peak,
        "{black} {dark} {white} {peak}"
    );
    assert!((170..250).contains(&white), "{white}");
    assert!(peak >= 250, "{peak}");
}

#[test]
fn dim_pq_is_only_converted() {
    // Nothing above the reference white: no highlight compression.
    let bytes = encode_bands([0, 60, 100, 140], 16);
    let [_, _, dark, _] = band_values(&decode_srgb(&bytes).unwrap());
    let expected = (linear_to_srgb(pq_to_linear(100.0 / 255.0)) * 255.0).round() as u16;
    assert!(dark.abs_diff(expected) <= 4, "{dark} vs {expected}");
}

/// SMPTE ST 2084 to linear light, 1.0 being 203 cd/m².
fn pq_to_linear(v: f32) -> f32 {
    let p = v.powf(32.0 / 2523.0);
    let linear = ((p - 0.835_937_5).max(0.0) / (18.851_562 - 18.6875 * p)).powf(8192.0 / 1305.0);
    linear * 10_000.0 / 203.0
}

fn linear_to_srgb(v: f32) -> f32 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

#[test]
fn pq_transfer_is_linearised_to_reference_white() {
    // 148/255 is the PQ code 0.58, the BT.2408 reference white of 203 cd/m².
    let bytes = encode_grey(148, 16);
    let hdr = decode_hdr(&bytes).unwrap();
    assert_eq!((hdr.width, hdr.height), (32, 32));
    assert!((hdr.headroom - 10_000.0 / 203.0).abs() < 1e-3);
    for &value in &hdr.data {
        assert!((value - 1.0).abs() < 0.05, "{value}");
    }
    assert!(decode_srgb(&bytes).is_ok());
}

#[test]
fn hlg_transfer_is_linearised_to_reference_white() {
    // 192/255 is close to the HLG signal 0.75, the BT.2408 reference white.
    let bytes = encode_grey(192, 18);
    let hdr = decode_hdr(&bytes).unwrap();
    assert_eq!((hdr.width, hdr.height), (32, 32));
    assert!((hdr.headroom - 1_000.0 / 203.0).abs() < 1e-3);
    for &value in &hdr.data {
        assert!((value - 1.0).abs() < 0.05, "{value}");
    }
    assert!(decode_srgb(&bytes).is_ok());
}

#[test]
fn gain_map_is_applied_in_the_base_transfer() {
    let base = grey(128);
    let linear = srgb_to_linear(128.0 / 255.0);
    let hdr = HdrImage {
        width: 32,
        height: 32,
        headroom: 4.0,
        data: vec![linear * 4.0; 32 * 32 * 3],
    };
    let mut with_gain = encode_hdr(&base, &hdr, &EncodeOptions::default()).unwrap();
    patch_transfer(&mut with_gain, 16);
    let mut plain = encode(&base, &EncodeOptions::default()).unwrap();
    patch_transfer(&mut plain, 16);

    let with_gain = decode_hdr(&with_gain).unwrap();
    let plain = decode_hdr(&plain).unwrap();
    assert!((with_gain.headroom - 4.0 * 10_000.0 / 203.0).abs() < 0.01);
    for (i, (&gain, &base)) in with_gain.data.iter().zip(&plain.data).enumerate() {
        let expected = 4.0 * base;
        assert!(
            (gain - expected).abs() <= 0.02 * expected + 1e-3,
            "sample {i}: expected {expected}, got {gain}"
        );
    }
}

#[test]
fn vui_transfer_is_used_when_there_is_no_nclx() {
    // PQ primaries and transfer declared by the HEVC VUI only, as some HDR encoders do.
    let bytes = encode_grey_vui(148, (9, 16, 9), None);
    let hdr = decode_hdr(&bytes).unwrap();
    assert!((hdr.headroom - 10_000.0 / 203.0).abs() < 1e-3);
    for &value in &hdr.data {
        assert!((value - 1.0).abs() < 0.05, "{value}");
    }
    assert!(decode_srgb(&bytes).is_ok());
}

#[test]
fn nclx_transfer_wins_over_the_vui() {
    // The VUI says HLG, the nclx property says sRGB: the container is authoritative.
    let bytes = encode_grey_vui(148, (9, 18, 9), Some((1, 13)));
    let hdr = decode_hdr(&bytes).unwrap();
    assert!((hdr.headroom - 1.0).abs() < 1e-6);
    let expected = srgb_to_linear(148.0 / 255.0);
    for &value in &hdr.data {
        assert!((value - expected).abs() < 1e-4, "{value} != {expected}");
    }
    assert!(decode_srgb(&bytes).is_ok());
}
