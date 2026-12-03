//! Robustness against malformed files: structural inconsistencies in the container must be
//! reported as errors, never as panics (see `SECURITY.md`).

use heifer_hevc_enc::encoder::{EncodedPicture, EncoderConfig, Planes, encode_picture};
use heifer_isobmff::boxes::HevcConfig;
use heifer_isobmff::writer::{ALPHA_URN, HeifWriter, ImageSpec};

/// An 8-bit 4:2:0 picture filled with mid-grey.
fn grey(w: u32, h: u32) -> EncodedPicture {
    let y = vec![128u8; (w * h) as usize];
    let c = vec![128u8; (w / 2 * h / 2) as usize];
    encode_picture(
        w,
        h,
        Planes {
            y: &y,
            chroma: Some((&c, &c)),
        },
        &EncoderConfig::default(),
    )
    .unwrap()
}

/// An `ImageSpec` with its own size, which may disagree with the coded picture.
fn spec<'a>(
    width: u32,
    height: u32,
    picture: &'a EncodedPicture,
    auxiliary_type: Option<&'a str>,
) -> ImageSpec<'a> {
    ImageSpec {
        width,
        height,
        config: HevcConfig {
            profile_idc: picture.profile_idc,
            level_idc: picture.level_idc,
            chroma_format: picture.chroma_format,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            nal_length_size: 4,
            nal_units: picture.parameter_sets.clone(),
        },
        slices: &picture.slices,
        color: None,
        auxiliary_type,
        hidden: auxiliary_type.is_some(),
        crop: None,
    }
}

/// A `grid` whose tile `ispe` is 0×0 used to divide by zero when placing tiles.
#[test]
fn grid_tile_with_zero_size_is_rejected() {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&spec(0, 0, &picture, None));
    let grid = writer.add_grid(1, 1, 64, 32, &[tile], None, None);
    writer.set_primary(grid);

    let error = heifer::decode(&writer.finish()).expect_err("a 0×0 tile must be rejected");
    assert!(
        matches!(error, heifer::Error::Invalid(_)),
        "unexpected error: {error}"
    );
}

/// An alpha plane with the right width but a smaller height used to be read out of bounds.
#[test]
fn alpha_plane_shorter_than_the_image_is_rejected() {
    let image = grey(64, 32);
    let alpha = grey(64, 16);
    let mut writer = HeifWriter::new();
    let id = writer.add_image(&spec(64, 32, &image, None));
    writer.add_alpha(id, &spec(64, 16, &alpha, Some(ALPHA_URN)));
    writer.set_primary(id);

    let error =
        heifer::decode(&writer.finish()).expect_err("a smaller alpha plane must be rejected");
    assert!(
        matches!(error, heifer::Error::Unsupported(_)),
        "unexpected error: {error}"
    );
}

/// The same width and height as the image: the alpha plane is applied.
#[test]
fn exact_size_alpha_plane_is_accepted() {
    let image = grey(64, 32);
    let alpha = grey(64, 32);
    let mut writer = HeifWriter::new();
    let id = writer.add_image(&spec(64, 32, &image, None));
    writer.add_alpha(id, &spec(64, 32, &alpha, Some(ALPHA_URN)));
    writer.set_primary(id);

    let decoded = heifer::decode(&writer.finish()).expect("valid file");
    assert!(decoded.has_alpha);
}

/// A tile `ispe` larger than any picture the decoder would accept is rejected before placing it.
#[test]
fn absurd_tile_size_is_rejected() {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&spec(1, 300_000_000, &picture, None));
    let grid = writer.add_grid(1, 1, 1, 1, &[tile], None, None);
    writer.set_primary(grid);

    let error = heifer::decode(&writer.finish()).expect_err("an absurd tile size must be rejected");
    assert!(
        matches!(error, heifer::Error::Invalid(_)),
        "unexpected error: {error}"
    );
}

#[test]
fn oversized_lossless_levels_do_not_overflow() {
    // Found by fuzzing: a transquant-bypass block codes coefficient levels near 2^31, which
    // reached the residual unchanged and overflowed when added to the prediction. Levels are
    // now limited to the range the spec allows (CoeffMinY..=CoeffMaxY).
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/bypass_level_overflow.heic");
    let data = std::fs::read(path).unwrap();
    let options = heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(1 << 17);
    let _ = heifer::decode_with_options(&data, &options);
    let _ = heifer::decode_reader_with_options(std::io::Cursor::new(&data), &options);
}

#[test]
fn slice_and_reader_agree_on_a_short_junk_tail() {
    // A few bytes after the last box (padding, a truncated copy) are ignored by both paths:
    // the slice path used to reject the whole file while the reader decoded it.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4");
    let mut data = std::fs::read(path).unwrap();
    assert!(heifer::read_sequence(&data).unwrap().is_some());
    data.extend_from_slice(&[0xAB; 7]);
    let seq = heifer::read_sequence(&data)
        .unwrap()
        .expect("sequence still found");
    assert_eq!(seq.frames.len(), 24);
    assert!(heifer::decode_sequence_frame(&data, 3).is_ok());
    if let Ok(still) = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/single_image.heic"),
    ) {
        let mut padded = still.clone();
        padded.extend_from_slice(&[0xAB; 7]);
        let from_slice = heifer::decode(&padded).unwrap();
        let from_reader = heifer::decode_reader(std::io::Cursor::new(&padded)).unwrap();
        assert_eq!(from_slice, from_reader);
        assert_eq!(from_slice, heifer::decode(&still).unwrap());
    }
}

#[test]
fn option_constructors_match_the_defaults() {
    let (o, d) = (heifer::Options::new(), heifer::Options::default());
    assert_eq!((o.max_threads, o.max_pixels), (d.max_threads, d.max_pixels));
    let (o, d) = (
        heifer::EncodeOptions::new(),
        heifer::EncodeOptions::default(),
    );
    assert_eq!(
        (
            o.quality,
            o.max_threads,
            o.keyframe_interval,
            o.b_frames,
            o.speed
        ),
        (
            d.quality,
            d.max_threads,
            d.keyframe_interval,
            d.b_frames,
            d.speed
        )
    );
    let o = heifer::EncodeOptions::new()
        .with_keyframe_interval(12)
        .with_b_frames(0)
        .with_speed(heifer::EncodeSpeed::Fast);
    assert_eq!(
        (o.keyframe_interval, o.b_frames, o.speed),
        (12, 0, heifer::EncodeSpeed::Fast)
    );
    let (o, d) = (
        heifer_hevc_dec::decoder::DecodeOptions::new(),
        heifer_hevc_dec::decoder::DecodeOptions::default(),
    );
    assert_eq!(
        (o.skip_loop_filters, o.verify_hash, o.max_pixels),
        (d.skip_loop_filters, d.verify_hash, d.max_pixels)
    );
    let o = heifer::Options::new()
        .with_max_threads(3)
        .with_max_pixels(7);
    assert_eq!((o.max_threads, o.max_pixels), (3, 7));
}

/// Found by review: `MAX_DEPTH` bounds only the depth of derived images. Three levels of grids
/// that each repeat one item 256 times made 16 million visits for `read_info` and as many tile
/// decodes for `decode`, from a file of a few hundred kilobytes.
#[test]
fn repeated_derived_inputs_are_rejected() {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&spec(1, 1, &picture, None));
    let level1 = writer.add_hidden_grid(16, 16, 16, 16, &[tile; 256], None);
    let level2 = writer.add_hidden_grid(16, 16, 256, 256, &[level1; 256], None);
    let level3 = writer.add_grid(16, 16, 4096, 4096, &[level2; 256], None, None);
    writer.set_primary(level3);
    let data = writer.finish();

    for error in [
        heifer::read_info(&data).map(|_| ()).unwrap_err(),
        heifer::decode(&data).map(|_| ()).unwrap_err(),
    ] {
        assert!(error.to_string().contains("repeats its inputs"), "{error}");
    }
}

/// A 64×32 `iovl` over `layers` full-size pictures. The writer has no overlay, so an Exif item is
/// relabelled: its 4-byte zero prefix is a valid start of the overlay header.
fn overlay(layers: usize) -> Vec<u8> {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let ids: Vec<_> = (0..layers)
        .map(|_| writer.add_image(&spec(64, 32, &picture, None)))
        .collect();
    let mut header = vec![0, 0, 0, 0, 255, 255, 0, 64, 0, 32];
    header.extend(vec![0; layers * 4]);
    let id = writer.add_exif(ids[0], &header);
    writer.add_reference(*b"dimg", id, &ids);
    writer.set_primary(id);
    let mut bytes = writer.finish();
    let at = bytes.windows(4).position(|t| t == b"Exif").unwrap();
    bytes[at..at + 4].copy_from_slice(b"iovl");
    bytes
}

/// An overlay holds its canvas and every layer at once: they stay within three 8-bit images of
/// `max_pixels`, and 16-bit samples count double.
#[test]
fn overlay_memory_follows_max_pixels() {
    let options = heifer::Options::new().with_max_pixels(64 * 32);
    assert!(heifer::decode_rgba8(&overlay(2), &options).is_ok());
    assert!(heifer::decode_rgba8(&overlay(3), &options).is_err());
    assert!(heifer::decode_with_options(&overlay(1), &options).is_err());
    assert!(heifer::decode(&overlay(3)).is_ok());

    // A byte budget counts 16-bit samples once: the canvas and two layers take 24 bytes a pixel.
    let options = heifer::Options::new().with_max_memory_bytes(64 * 32 * 24);
    assert!(heifer::decode_with_options(&overlay(2), &options).is_ok());
    assert!(heifer::decode_with_options(&overlay(3), &options).is_err());
}

#[test]
fn max_memory_bytes_limits_pixel_buffers_and_distinguishes_sample_width() {
    let (w, h) = (64u32, 32u32);
    let picture = grey(w, h);
    let mut writer = HeifWriter::new();
    let id = writer.add_image(&spec(w, h, &picture, None));
    writer.set_primary(id);
    let bytes = writer.finish();

    let pixels = u64::from(w) * u64::from(h);
    let cap_u8 = pixels * 12;
    let cap_u16 = pixels * 24;

    // 8-bit budget fits `decode_rgba8`, rejects `decode_with_options` (`u16`), and accepts `u16` at `cap_u16`.
    assert!(
        heifer::decode_rgba8(
            &bytes,
            &heifer::Options::new().with_max_memory_bytes(cap_u8)
        )
        .is_ok()
    );
    assert!(
        heifer::decode_with_options(
            &bytes,
            &heifer::Options::new().with_max_memory_bytes(cap_u8)
        )
        .is_err()
    );
    assert!(
        heifer::decode_with_options(
            &bytes,
            &heifer::Options::new().with_max_memory_bytes(cap_u16 - 1),
        )
        .is_err()
    );
    assert!(
        heifer::decode_with_options(
            &bytes,
            &heifer::Options::new().with_max_memory_bytes(cap_u16),
        )
        .is_ok()
    );
    assert!(
        heifer::decode_rgba8(
            &bytes,
            &heifer::Options::new().with_max_memory_bytes(cap_u8 - 1),
        )
        .is_err()
    );
    // Tiny budgets reject before decoding and are never treated as unbounded.
    assert!(
        heifer::decode_rgba8(&bytes, &heifer::Options::new().with_max_memory_bytes(1)).is_err()
    );
    assert!(
        heifer::decode_with_options(&bytes, &heifer::Options::new().with_max_memory_bytes(1))
            .is_err()
    );
    // The stricter of `max_pixels` and `max_memory_bytes` wins.
    let combined = heifer::Options::new()
        .with_max_pixels(pixels)
        .with_max_memory_bytes(cap_u8 - 1);
    assert!(heifer::decode_rgba8(&bytes, &combined).is_err());
    let combined_pixels_tighter = heifer::Options::new()
        .with_max_pixels(pixels - 1)
        .with_max_memory_bytes(cap_u8 * 2);
    assert!(heifer::decode_rgba8(&bytes, &combined_pixels_tighter).is_err());
}

#[test]
fn decode_thumbnail_with_options_honors_limits() {
    let picture = grey(64, 32);
    let thumb = grey(32, 16);

    let mut without_thumb = HeifWriter::new();
    let main_id = without_thumb.add_image(&spec(64, 32, &picture, None));
    without_thumb.set_primary(main_id);
    assert!(
        heifer::decode_thumbnail_with_options(
            &without_thumb.finish(),
            &heifer::Options::new().with_max_threads(1),
        )
        .unwrap()
        .is_none()
    );

    let mut with_thumb = HeifWriter::new();
    let primary = with_thumb.add_image(&spec(64, 32, &picture, None));
    let mut thumb_spec = spec(32, 16, &thumb, None);
    thumb_spec.hidden = true;
    let thmb = with_thumb.add_image(&thumb_spec);
    with_thumb.add_reference(*b"thmb", thmb, &[primary]);
    with_thumb.set_primary(primary);
    let bytes = with_thumb.finish();

    let ok_opts = heifer::Options::new()
        .with_max_threads(1)
        .with_max_memory_bytes(32 * 16 * 24);
    let decoded = heifer::decode_thumbnail_with_options(&bytes, &ok_opts)
        .unwrap()
        .expect("thumbnail should be present");
    assert_eq!((decoded.width, decoded.height), (32, 16));

    assert!(
        heifer::decode_thumbnail_with_options(
            &bytes,
            &heifer::Options::new().with_max_memory_bytes(1),
        )
        .is_err()
    );
}
