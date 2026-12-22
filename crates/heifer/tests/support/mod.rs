//! What each public function does with a file that is not HEIF, for the tests of these formats.

use std::io::Cursor;

use heifer::{
    DecodeControl, Error, MetadataPatch, Options, OutputColorSpace, PreviewOptions, Region,
    RenderingIntent,
};

/// Calls each function on `file` and gives its name and result.
macro_rules! call {
    ($file:expr, $($name:ident($($arg:expr),*)),* $(,)?) => {
        vec![$((stringify!($name), heifer::$name($file, $($arg),*).map(|_| ()).map_err(|e| e.to_string()))),*]
    };
}

/// Calls every public function that takes a whole file, on one that is not HEIF: those that read
/// its `format` must succeed if its feature is `enabled`, those about sequences if the file has one
/// too, and the other ones must refuse it clearly.
pub fn check(file: &[u8], icc: &[u8], format: &str, enabled: bool, sequence: bool) {
    let options = &Options::default();
    let preview = &PreviewOptions::default();
    let control = &DecodeControl::default();
    let region = Region::new(0, 0, 8, 8);
    let p3 = OutputColorSpace::DisplayP3;
    let intent = RenderingIntent::Perceptual;
    let id = 1;
    let patch = &MetadataPatch::default();

    let mut reads = call!(
        file,
        read_info(),
        decode(),
        decode_with_options(options),
        decode_with_control(options, control),
        decode_rgba8(options),
        decode_rgba8_with_control(options, control),
        decode_srgb(),
        decode_srgb_with_options(options),
        decode_srgb_with_control(options, control),
        decode_srgb_rgba8(options),
        decode_srgb_rgba8_with_control(options, control),
        decode_display_p3(),
        decode_display_p3_with_options(options),
        decode_display_p3_rgba8(options),
        decode_color_space(p3),
        decode_color_space_with_options(p3, options),
        decode_color_space_rgba8(p3, options),
        decode_to_icc(icc, intent, false, options),
        decode_to_icc_rgba8(icc, intent, false, options),
        decode_all(),
        decode_all_with_options(options),
        decode_all_srgb_rgba8(options),
        decode_preview_rgba8(preview),
        decode_preview_rgba8_with_control(preview, control),
        read_metadata(),
        read_iptc(),
        read_sequence(),
    );
    reads.extend(call!(
        Cursor::new(file),
        read_info_reader(),
        decode_reader(),
        decode_reader_with_options(options),
        decode_reader_with_control(options, control),
        decode_reader_rgba8(options),
        decode_reader_rgba8_with_control(options, control),
        decode_reader_srgb_rgba8(options),
        decode_reader_srgb_with_control(options, control),
        decode_reader_srgb_rgba8_with_control(options, control),
        decode_reader_preview_rgba8(preview),
        decode_reader_preview_rgba8_with_control(preview, control),
        read_metadata_reader(),
        read_sequence_reader(),
    ));

    let mut sequences = call!(
        file,
        decode_sequence(),
        decode_sequence_with_options(options),
        decode_sequence_with_control(options, control),
        decode_sequence_frame(1),
        decode_sequence_frame_with_options(1, options),
        decode_sequence_frame_with_control(1, options, control),
    );
    sequences.extend(call!(
        Cursor::new(file),
        decode_sequence_reader(),
        decode_sequence_reader_with_options(options),
        decode_sequence_reader_with_control(options, control),
        decode_sequence_reader_frame(1),
        decode_sequence_reader_frame_with_options(1, options),
        decode_sequence_reader_frame_with_control(1, options, control),
    ));

    let mut refuses = call!(
        file,
        decode_region(region),
        decode_region_with_options(region, options),
        decode_region_with_control(region, options, control),
        decode_region_rgba8(region, options),
        decode_region_rgba8_with_control(region, options, control),
        decode_region_srgb(region),
        decode_region_srgb_with_options(region, options),
        decode_region_srgb_rgba8(region, options),
        decode_region_srgb_rgba8_with_control(region, options, control),
        auxiliary_images(),
        decode_auxiliary(id),
        decode_auxiliary_with_options(id, options),
        decode_auxiliary_urn(heifer::DEPTH_URN),
        decode_auxiliary_urn_with_options(heifer::DEPTH_URN, options),
        decode_thumbnail(),
        decode_thumbnail_with_options(options),
        decode_thumbnail_srgb_rgba8(options),
        read_regions(),
        remux_metadata(patch),
        remux_item_metadata(id, patch),
        read_gain_map(),
        read_gain_map_with_options(options),
        decode_hdr(),
        decode_hdr_with_options(options, 8.0),
        decode_hdr_with_control(options, 8.0, control),
        decode_hdr_region(region),
        decode_hdr_region_with_options(region, options, 8.0),
        decode_hdr_region_with_control(region, options, 8.0, control),
    );
    refuses.extend(call!(
        Cursor::new(file),
        decode_reader_region(region),
        decode_reader_region_with_options(region, options),
        decode_reader_region_with_control(region, options, control),
        decode_reader_region_rgba8(region, options),
        decode_reader_region_rgba8_with_control(region, options, control),
        decode_reader_region_srgb(region),
        decode_reader_region_srgb_with_options(region, options),
        decode_reader_region_srgb_rgba8(region, options),
        decode_reader_region_srgb_rgba8_with_control(region, options, control),
        decode_thumbnail_reader(),
        decode_thumbnail_reader_with_options(options),
        decode_thumbnail_reader_srgb_rgba8(options),
        read_gain_map_reader(options),
        decode_hdr_reader(),
        decode_hdr_reader_with_options(options, 8.0),
        decode_hdr_reader_with_control(options, 8.0, control),
        decode_hdr_reader_region(region),
        decode_hdr_reader_region_with_options(region, options, 8.0),
        decode_hdr_reader_region_with_control(region, options, 8.0, control),
        remux_metadata_reader(std::io::sink(), patch),
    ));
    let depth = heifer::DepthInfo::read(file, id);
    refuses.push((
        "DepthInfo::read",
        depth.map(|_| ()).map_err(|e| e.to_string()),
    ));

    if sequence {
        reads.extend(sequences);
    } else {
        refuses.extend(sequences);
    }

    for (name, result) in refuses {
        let error = result.expect_err(name);
        assert!(error.contains(format), "{name}: {error}");
    }
    let feature = format!("requires the `{}` feature", format.to_lowercase());
    for (name, result) in reads {
        if enabled {
            assert_eq!(result, Ok(()), "{name}");
        } else {
            let error = result.expect_err(name);
            assert!(error.contains(&feature), "{name}: {error}");
        }
    }
    assert!(matches!(
        heifer::decode_region(file, region),
        Err(Error::Unsupported(_))
    ));
}

/// An ICC profile with the primaries of Display P3 and a gamma curve.
pub fn profile(gamma: f32) -> Vec<u8> {
    let xyz = |v: [i32; 3]| {
        let mut out = b"XYZ \0\0\0\0".to_vec();
        v.iter()
            .for_each(|c| out.extend_from_slice(&c.to_be_bytes()));
        out
    };
    let mut curve = b"curv\0\0\0\0\0\0\0\x01".to_vec();
    curve.extend_from_slice(&((gamma * 256.0) as u16).to_be_bytes());
    curve.extend_from_slice(&[0, 0]);
    let tags = [
        (b"rXYZ", xyz([33756, 15805, -69])),
        (b"gXYZ", xyz([19133, 45366, 2745])),
        (b"bXYZ", xyz([10301, 4364, 51416])),
        (b"rTRC", curve.clone()),
        (b"gTRC", curve.clone()),
        (b"bTRC", curve),
    ];
    let mut out = vec![0; 128];
    out[8..10].copy_from_slice(&[2, 0x10]);
    out[12..24].copy_from_slice(b"mntrRGB XYZ ");
    out[36..40].copy_from_slice(b"acsp");
    out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
    let mut offset = 132 + 12 * tags.len();
    for (tag, data) in &tags {
        out.extend_from_slice(*tag);
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len();
    }
    tags.iter()
        .for_each(|(_, data)| out.extend_from_slice(data));
    let size = (out.len() as u32).to_be_bytes();
    out[..4].copy_from_slice(&size);
    out
}
