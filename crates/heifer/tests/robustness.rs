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
    let config = HevcConfig::new(
        picture.profile_idc,
        picture.level_idc,
        picture.chroma_format,
        8,
        picture.parameter_sets.clone(),
    );
    let mut spec = ImageSpec::new(width, height, config, &picture.slices);
    spec.auxiliary_type = auxiliary_type;
    spec.hidden = auxiliary_type.is_some();
    spec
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
fn alpha_plane_shorter_than_the_image_is_scaled() {
    let image = grey(64, 32);
    let alpha = grey(64, 16);
    let mut writer = HeifWriter::new();
    let id = writer.add_image(&spec(64, 32, &image, None));
    writer.add_alpha(id, &spec(64, 16, &alpha, Some(ALPHA_URN)));
    writer.set_primary(id);

    let decoded = heifer::decode(&writer.finish()).expect("valid file");
    assert!(decoded.data.chunks_exact(4).all(|pixel| pixel[3] == 128));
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
fn slice_and_reader_end_at_the_same_box() {
    // Found by fuzzing: boxes too short for their header, which end the file for a slice, were
    // skipped by the reader, which took the brand of the next `ftyp`.
    let image = heifer::Image::new(16, 16, 8, false, vec![128; 16 * 16 * 4]);
    let file = heifer::encode(&image, &Default::default()).unwrap();
    let info = heifer::read_info(&file).unwrap();
    for short in [
        &b"\0\0\0\x0euuid\0\0\0\0\0\0"[..],
        b"\0\0\0\x01free\0\0\0\0\0\0\0\x0c",
    ] {
        let data = [&file, short, b"\0\0\0\x10ftypavif\0\0\0\0"].concat();
        assert_eq!(heifer::read_info(&data).unwrap(), info);
        let reader = std::io::Cursor::new(&data);
        assert_eq!(heifer::read_info_reader(reader).unwrap(), info);
    }
}

#[test]
fn a_truncated_copy_is_read_when_the_image_is_complete() {
    // The metadata comes last: the image does not need it.
    let samples = (0..64 * 64 * 4).map(|i| i % 251).collect();
    let image = heifer::Image::new(64, 64, 8, true, samples);
    let mut metadata = heifer::Metadata::new();
    metadata.xmp = Some(vec![b' '; 200]);
    let file = heifer::encode_with_metadata(&image, &metadata, &Default::default()).unwrap();
    let whole = heifer::decode(&file).unwrap();
    let mut read = 0;
    for len in 0..file.len() {
        let cut = &file[..len];
        let from_slice = heifer::decode(cut);
        let from_reader = heifer::decode_reader(std::io::Cursor::new(cut));
        assert_eq!(from_slice.is_ok(), from_reader.is_ok(), "{len} bytes");
        // The whole image or an error, never a part of it.
        for image in [from_slice.ok(), from_reader.ok()].into_iter().flatten() {
            assert_eq!(image, whole, "{len} bytes");
            read += 1;
        }
    }
    assert!((300..500).contains(&read), "{read}");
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

/// The canvas and the layers of an overlay stay within three 8-bit images of `max_pixels`
/// together, and 16-bit samples count double.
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
    let cap_u8 = pixels * 4;
    let cap_u16 = pixels * 8;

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
        .with_max_memory_bytes(32 * 32 * 24); // coded in whole blocks of 32×32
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

/// Found by review: a grid wider than its tiles panicked with several threads.
#[test]
fn a_grid_wider_than_its_tiles_is_the_same_with_threads() {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&spec(64, 32, &picture, None));
    let grid = writer.add_grid(2, 2, 200, 100, &[tile; 4], None, None);
    writer.set_primary(grid);
    let data = writer.finish();
    let decode = |threads| {
        let options = heifer::Options::new().with_max_threads(threads);
        heifer::decode_with_options(&data, &options).map_err(|e| e.to_string())
    };
    assert_eq!(decode(1), decode(4));
}

/// Reported by Lockbook: a tile outside the image panicked when it had an alpha plane.
#[test]
fn tiles_outside_of_a_grid_are_skipped() {
    let picture = grey(64, 32);
    // As large as its first tile, and one of three columns that is wider than the first.
    for (columns, width) in [(2, 64), (2, 10), (3, 70)] {
        for (rows, height) in [(1, 32), (3, 32), (3, 40)] {
            let mut writer = HeifWriter::new();
            let tile = writer.add_image(&spec(64, 32, &picture, None));
            writer.add_alpha(tile, &spec(64, 32, &picture, None));
            let count = usize::from(rows * columns);
            let grid =
                writer.add_grid(rows, columns, width, height, &vec![tile; count], None, None);
            writer.set_primary(grid);
            let data = writer.finish();
            for threads in [1, 4] {
                let options = heifer::Options::new().with_max_threads(threads);
                let image = heifer::decode_with_options(&data, &options).unwrap();
                assert_eq!((image.width, image.height), (width, height));
                assert!(image.data.chunks_exact(4).all(|p| p == &image.data[..4]));
            }
        }
    }
}

/// Reported by Lockbook: each of the turns that an image asks for, up to 255, copied it.
#[test]
fn stacked_turns_are_those_of_their_sum() {
    let picture = grey(64, 32);
    let turned = |orientations: &[u16]| {
        let mut writer = HeifWriter::new();
        let id = writer.add_image(&spec(64, 32, &picture, None));
        for &orientation in orientations {
            writer.add_orientation(id, orientation);
        }
        writer.set_primary(id);
        heifer::decode(&writer.finish()).unwrap()
    };
    assert_eq!(turned(&[6; 81]), turned(&[6]));
    assert_eq!(turned(&[6; 80]), turned(&[]));
}

/// Found by review: a large tile repeated many times was copied each time, without any limit.
#[test]
fn repeated_coded_bytes_are_limited() {
    let grid = |padding: usize| {
        let mut picture = grey(64, 32);
        // A NAL unit of a reserved type, which decoders ignore.
        let mut nal = vec![1u8; padding];
        nal[0] = 48 << 1;
        picture.slices.push(nal);
        let mut writer = HeifWriter::new();
        let tile = writer.add_image(&spec(64, 32, &picture, None));
        let grid = writer.add_grid(10, 10, 640, 320, &[tile; 100], None, None);
        writer.set_primary(grid);
        heifer::decode(&writer.finish())
    };
    assert!(grid(1000).is_ok());
    let error = grid(1 << 20).unwrap_err().to_string();
    assert!(error.contains("repeats its inputs"), "{error}");
}

/// Found by review: tiles were charged their `ispe` size, whatever the size of their picture.
#[test]
fn tiles_cost_their_coded_size() {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&spec(1, 1, &picture, None));
    let grid = writer.add_grid(10, 10, 10, 10, &[tile; 100], None, None);
    writer.set_primary(grid);
    let data = writer.finish();
    let decode = |pixels| {
        let options = heifer::Options::new().with_max_pixels(pixels);
        heifer::decode_with_options(&data, &options)
    };
    assert!(decode(64 * 32 * 100).is_ok());
    assert!(decode(64 * 32).is_err());
}

/// Adds a grid that takes a million decodes to a writer.
fn costly_grid(writer: &mut HeifWriter, auxiliary_type: Option<&str>) -> u32 {
    let picture = grey(64, 32);
    let tile = writer.add_image(&spec(1, 1, &picture, Some(ALPHA_URN)));
    let level1 = writer.add_hidden_grid(16, 16, 16, 16, &[tile; 256], None);
    let level2 = writer.add_hidden_grid(16, 16, 256, 256, &[level1; 256], None);
    writer.add_grid(
        16,
        16,
        4096,
        4096,
        &[level2; 256],
        None,
        auxiliary_type.or(Some("other")),
    )
}

/// Found by review: the alpha planes of derived images escaped the limits on their inputs.
#[test]
fn costly_alpha_planes_are_rejected() {
    let picture = grey(64, 32);
    for of_the_tile in [false, true] {
        let mut writer = HeifWriter::new();
        let tile = writer.add_image(&spec(64, 32, &picture, None));
        let inner = writer.add_hidden_grid(1, 1, 64, 32, &[tile], None);
        let grid = writer.add_grid(1, 1, 64, 32, &[inner], None, None);
        let alpha = costly_grid(&mut writer, Some(ALPHA_URN));
        writer.add_reference(*b"auxl", alpha, &[if of_the_tile { inner } else { grid }]);
        writer.set_primary(grid);
        let error = heifer::decode(&writer.finish()).unwrap_err().to_string();
        assert!(error.contains("repeats its inputs"), "{error}");
    }
}

/// An ISO 21496-1 `tmap` payload: one channel, a headroom of 4 and gains from 1 to 4.
fn tmap_payload(base_color_space: bool) -> Vec<u8> {
    let mut data = vec![0, 0, 0, 0, 0, if base_color_space { 0x40 } else { 0 }];
    for (numerator, denominator) in [(0u32, 1u32), (2, 1), (0, 1), (2, 1), (1, 1), (0, 1), (0, 1)] {
        data.extend_from_slice(&numerator.to_be_bytes());
        data.extend_from_slice(&denominator.to_be_bytes());
    }
    data
}

/// Found by review: gain maps escaped the limits on the inputs of derived images.
#[test]
fn costly_gain_maps_are_rejected() {
    let picture = grey(64, 32);
    let mut writer = HeifWriter::new();
    let base = writer.add_image(&spec(64, 32, &picture, None));
    let map = costly_grid(&mut writer, None);
    writer.add_tmap(base, map, 64, 32, None, &tmap_payload(true));
    writer.set_primary(base);
    let data = writer.finish();
    let error = heifer::read_gain_map(&data).unwrap_err().to_string();
    assert!(error.contains("repeats its inputs"), "{error}");
    assert!(heifer::decode_hdr(&data).unwrap().gain_map_failed);
}

/// Found by review: `GainMap` documents linear gains, and held the stored logarithms. Unusable
/// metadata failed the whole call, and the primaries of the base image's tiles were ignored.
#[test]
fn iso_gain_maps_give_linear_gains_or_the_base_image() {
    let picture = grey(64, 32);
    let file = |payload: &[u8], primaries: u16| {
        let mut writer = HeifWriter::new();
        let mut tile = spec(64, 32, &picture, None);
        tile.color = Some(heifer_isobmff::boxes::ColorInfo::Nclx {
            primaries,
            transfer: 13,
            matrix: 6,
            full_range: true,
        });
        let tile = writer.add_image(&tile);
        let base = writer.add_grid(1, 1, 64, 32, &[tile], None, None);
        let map = writer.add_image(&spec(64, 32, &picture, Some("map")));
        writer.add_tmap(base, map, 64, 32, None, payload);
        writer.set_primary(base);
        writer.finish()
    };
    let good = file(&tmap_payload(true), 1);
    let map = heifer::read_gain_map(&good).unwrap().unwrap();
    let hdr = heifer::decode_hdr(&good).unwrap();
    let sdr = heifer::decode_hdr_with_options(&good, &Default::default(), 1.0).unwrap();
    assert_eq!((map.headroom, hdr.headroom, sdr.headroom), (4.0, 4.0, 1.0));
    let ratio = hdr.data[0] / sdr.data[0];
    assert!((1.0 + 3.0 * map.data[0] - ratio).abs() < 0.01, "{ratio}");

    let mut unknown_version = tmap_payload(true);
    unknown_version[0] = 1;
    let bad = file(&unknown_version, 1);
    assert_eq!(heifer::read_gain_map(&bad).unwrap(), None);
    // Primaries 5 (BT.601) are not those of any gain map heifer can apply.
    for bad in [bad, file(&tmap_payload(false), 5)] {
        assert_eq!(heifer::decode_hdr(&bad).unwrap().headroom, 1.0);
    }
}

/// Found by review: `decode_all` had no limit on all images together.
#[test]
fn decode_all_limits_the_images_together() {
    let picture = grey(64, 32);
    let decode = |count| {
        let mut writer = HeifWriter::new();
        for _ in 0..count {
            writer.add_image(&spec(64, 32, &picture, None));
        }
        let options = heifer::Options::new().with_max_pixels(64 * 32);
        heifer::decode_all_with_options(&writer.finish(), &options)
    };
    assert_eq!(decode(3).unwrap().len(), 3);
    assert!(decode(8).is_err());
}

/// Found by review: an AV1 item could hold 32 frames of the largest size.
#[cfg(feature = "avif")]
#[test]
fn av1_items_with_many_large_frames_are_rejected() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/avif/fox.profile0.8bpc.yuv420.avif"
    );
    let Ok(mut bytes) = std::fs::read(path) else {
        eprintln!("skipping: {path} not found (run scripts/fetch-fixtures.sh)");
        return;
    };
    let file = heifer_isobmff::HeifFile::parse(&bytes).unwrap();
    let (id, data) = (file.primary_id, file.item_data(file.primary_id).unwrap());
    let repeated = data.repeat(8);
    let offset = bytes.len() as u64;
    bytes.extend_from_slice(&repeated);
    let mut file = heifer_isobmff::HeifFile::parse(&bytes[..offset as usize]).unwrap();
    let items = std::mem::take(&mut file.items);
    // A last box makes the appended bytes readable by the parser.
    bytes.splice(
        offset as usize..offset as usize,
        [&(repeated.len() as u32 + 8).to_be_bytes()[..], b"free"].concat(),
    );
    let mut file = heifer_isobmff::HeifFile::parse(&bytes).unwrap();
    file.items = items;
    let item = file.items.iter_mut().find(|item| item.id == id).unwrap();
    let extent = &mut item.location.as_mut().unwrap().extents[0];
    (extent.offset, extent.length) = (offset + 8, repeated.len() as u64);
    let error = heifer::decode_item(&file, id, &Default::default()).unwrap_err();
    assert!(
        error.to_string().contains("too many large frames"),
        "{error}"
    );
}

/// Layered AVIF images can declare a smaller `ispe` than their largest layer, whose size is then
/// only in the item's own sequence header.
#[cfg(feature = "avif")]
#[test]
fn av1_sequence_header_in_the_item_gives_its_size() {
    use heifer_isobmff::boxes::Property;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/avif/fox.profile0.8bpc.yuv420.avif"
    );
    let Ok(bytes) = std::fs::read(path) else {
        eprintln!("skipping: {path} not found (run scripts/fetch-fixtures.sh)");
        return;
    };
    let mut file = heifer_isobmff::HeifFile::parse(&bytes).unwrap();
    for property in &mut file.properties {
        match property {
            Property::ImageSize { width, height } => (*width, *height) = (10, 10),
            Property::Unknown(kind, data) if &kind.0 == b"av1C" => data.truncate(4),
            _ => {}
        }
    }
    let image = heifer::decode_item(&file, file.primary_id, &Default::default()).unwrap();
    assert_eq!((image.width, image.height), (10, 10));
}

/// Found by review: an empty XMP packet was read back as the end of the file.
#[test]
fn empty_metadata_is_read_back_empty() {
    let image = heifer::Image::filled(8, 8, 8, [1, 2, 3, 255]);
    let metadata = heifer::Metadata::new()
        .with_xmp(Vec::new())
        .with_iptc(vec![7; 40]);
    let file = heifer::encode_with_metadata(&image, &metadata, &Default::default()).unwrap();
    let read = heifer::read_metadata(&file).unwrap();
    assert_eq!(read.xmp.unwrap_or_default(), []);
    assert_eq!(read.iptc, Some(vec![7; 40]));
}

/// Explicit memory budgets (`max_memory_bytes`), cancellation, and distinct error categories
/// across transparent grids, HDR (`tmap`), `decode_all`, and sequences at 1 and 4 threads.
#[test]
fn memory_budgets_cancellation_and_error_taxonomy() {
    use heifer::{DecodeControl, EncodeOptions, Error, Image, PreviewOptions, ReadError, Region};
    use std::io::Cursor;

    let make_rgba = |w: u32, h: u32, seed: u8| -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| {
                let x = (i % w) as u8;
                let y = (i / w) as u8;
                [
                    x.wrapping_add(seed),
                    y.wrapping_add(seed),
                    x ^ y,
                    128u8.wrapping_add((i % 64) as u8),
                ]
            })
            .collect()
    };

    // 1. Transparent grid (2x2 tiles of 64x64 color + 2x2 tiles of 64x64 alpha).
    let (w, h) = (128u32, 128u32);
    let tile_pic = |luma: u8, alpha: bool| {
        let y = vec![luma; 64 * 64];
        let c = vec![128u8; 32 * 32];
        let coding = heifer_hevc_enc::encoder::CodingOptions::new(
            if alpha {
                heifer_hevc_enc::encoder::ChromaFormat::Monochrome
            } else {
                heifer_hevc_enc::encoder::ChromaFormat::Chroma420
            },
            false,
        );
        heifer_hevc_enc::encoder::encode_picture_with(
            64,
            64,
            heifer_hevc_enc::encoder::Planes {
                y: &y,
                chroma: (!alpha).then_some((&c, &c)),
            },
            &coding,
            &heifer_hevc_enc::encoder::EncoderConfig::default(),
        )
        .unwrap()
    };
    let mut gw = HeifWriter::new();
    let mut c_ids = Vec::new();
    let mut a_ids = Vec::new();
    for i in 0..4u8 {
        let c = tile_pic(60 + i * 20, false);
        let a = tile_pic(120 + i * 20, true);
        let mut cs = spec(64, 64, &c, None);
        cs.hidden = true;
        let mut aspec = spec(64, 64, &a, None);
        aspec.hidden = true;
        c_ids.push(gw.add_image(&cs));
        a_ids.push(gw.add_image(&aspec));
    }
    let c_grid = gw.add_grid(2, 2, w, h, &c_ids, None, None);
    let a_grid = gw.add_grid(2, 2, w, h, &a_ids, None, Some(ALPHA_URN));
    gw.add_reference(*b"auxl", a_grid, &[c_grid]);
    gw.set_primary(c_grid);
    let alpha_grid_bytes = gw.finish();

    // 2. ISO 21496-1 `tmap` HDR image.
    let base = Image::new(
        64,
        64,
        8,
        false,
        make_rgba(64, 64, 10).into_iter().map(u16::from).collect(),
    );
    let hdr_data: Vec<f32> = (0..64 * 64 * 3)
        .map(|i| 0.2 + (i % 7) as f32 * 0.4)
        .collect();
    let hdr = heifer::HdrImage::new(64, 64, 4.0, hdr_data);
    let hdr_bytes =
        heifer::encode_hdr(&base, &hdr, &EncodeOptions::new().with_quality(75)).unwrap();

    // 3. Multi-image file for `decode_all`.
    let mut multi_w = HeifWriter::new();
    let p = grey(64, 64);
    for _ in 0..4 {
        multi_w.add_image(&spec(64, 64, &p, None));
    }
    let multi_bytes = multi_w.finish();

    // 4. Sequences with and without alpha auxiliary track.
    let f0_rgb = Image::new(
        64,
        64,
        8,
        false,
        make_rgba(64, 64, 0)
            .chunks_exact(4)
            .flat_map(|px| [u16::from(px[0]), u16::from(px[1]), u16::from(px[2]), 255])
            .collect(),
    );
    let f1_rgb = Image::new(
        64,
        64,
        8,
        false,
        make_rgba(64, 64, 40)
            .chunks_exact(4)
            .flat_map(|px| [u16::from(px[0]), u16::from(px[1]), u16::from(px[2]), 255])
            .collect(),
    );
    let f0_a = Image::new(
        64,
        64,
        8,
        true,
        make_rgba(64, 64, 0).into_iter().map(u16::from).collect(),
    );
    let f1_a = Image::new(
        64,
        64,
        8,
        true,
        make_rgba(64, 64, 40).into_iter().map(u16::from).collect(),
    );
    let seq_plain =
        heifer::encode_sequence(&[f0_rgb, f1_rgb], &[0.1, 0.1], &EncodeOptions::new()).unwrap();
    let seq_alpha =
        heifer::encode_sequence(&[f0_a, f1_a], &[0.1, 0.1], &EncodeOptions::new()).unwrap();
    let odd_frame = |seed| {
        Image::new(
            61,
            61,
            8,
            false,
            make_rgba(61, 61, seed)
                .chunks_exact(4)
                .flat_map(|px| [u16::from(px[0]), u16::from(px[1]), u16::from(px[2]), 255])
                .collect(),
        )
    };
    let odd_seq = heifer::encode_sequence(
        &[odd_frame(0), odd_frame(40)],
        &[0.1, 0.1],
        &EncodeOptions::new(),
    )
    .unwrap();

    for threads in [1, 4] {
        // Transparent grid: full decode refused below budget, while region & preview succeed.
        let tight_grid = heifer::Options::new()
            .with_max_threads(threads)
            .with_max_memory_bytes(u64::from(w * h) * 4);
        assert!(matches!(
            heifer::decode_with_options(&alpha_grid_bytes, &tight_grid),
            Err(Error::LimitExceeded(_))
        ));
        assert!(matches!(
            heifer::decode_reader_with_options(Cursor::new(&alpha_grid_bytes), &tight_grid),
            Err(ReadError::Heif(Error::LimitExceeded(_)))
        ));
        let roi = Region::new(4, 4, 24, 24);
        assert!(heifer::decode_region_rgba8(&alpha_grid_bytes, roi, &tight_grid).is_ok());
        assert!(
            heifer::decode_reader_region_rgba8(Cursor::new(&alpha_grid_bytes), roi, &tight_grid)
                .is_ok()
        );
        let preview_opts = PreviewOptions::new(32, 32).with_decode_options(tight_grid);
        assert!(heifer::decode_preview_rgba8(&alpha_grid_bytes, &preview_opts).is_ok());
        assert!(
            heifer::decode_reader_preview_rgba8(Cursor::new(&alpha_grid_bytes), &preview_opts)
                .is_ok()
        );

        let cancelled = DecodeControl::new();
        cancelled.cancel();
        let full_opts = heifer::Options::new().with_max_threads(threads);
        assert!(matches!(
            heifer::decode_region_with_control(&alpha_grid_bytes, roi, &full_opts, &cancelled),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            heifer::decode_reader_region_with_control(
                Cursor::new(&alpha_grid_bytes),
                roi,
                &full_opts,
                &cancelled
            ),
            Err(ReadError::Heif(Error::Cancelled))
        ));
        assert!(matches!(
            heifer::decode_preview_rgba8_with_control(
                &alpha_grid_bytes,
                &PreviewOptions::new(32, 32).with_decode_options(full_opts),
                &cancelled
            ),
            Err(Error::Cancelled)
        ));

        // HDR (`tmap`): tight budget -> LimitExceeded; adequate budget -> Ok; cancelled -> Cancelled.
        let tight_hdr = heifer::Options::new()
            .with_max_threads(threads)
            .with_max_memory_bytes(64 * 64 * 8);
        assert!(matches!(
            heifer::decode_hdr_with_options(&hdr_bytes, &tight_hdr, 4.0),
            Err(Error::LimitExceeded(_))
        ));
        assert!(matches!(
            heifer::decode_hdr_reader_with_options(Cursor::new(&hdr_bytes), &tight_hdr, 4.0),
            Err(ReadError::Heif(Error::LimitExceeded(_)))
        ));
        let ok_hdr = heifer::Options::new()
            .with_max_threads(threads)
            .with_max_memory_bytes(64 * 64 * 64);
        assert!(heifer::decode_hdr_with_options(&hdr_bytes, &ok_hdr, 4.0).is_ok());
        assert!(
            heifer::decode_hdr_reader_with_options(Cursor::new(&hdr_bytes), &ok_hdr, 4.0).is_ok()
        );
        assert!(matches!(
            heifer::decode_hdr_with_control(&hdr_bytes, &ok_hdr, 4.0, &cancelled),
            Err(Error::Cancelled)
        ));

        // `decode_all`: cumulative budget across 4 images of 64x64.
        let tight_all = heifer::Options::new()
            .with_max_threads(threads)
            .with_max_memory_bytes(3 * 64 * 64 * 8);
        assert!(matches!(
            heifer::decode_all_with_options(&multi_bytes, &tight_all),
            Err(Error::LimitExceeded(_))
        ));
        let ok_all = heifer::Options::new()
            .with_max_threads(threads)
            .with_max_memory_bytes(5 * 64 * 64 * 8);
        assert_eq!(
            heifer::decode_all_with_options(&multi_bytes, &ok_all)
                .unwrap()
                .len(),
            4
        );

        // Sequences (plain and with alpha auxiliary track).
        for seq in [&seq_plain, &seq_alpha] {
            let tight_seq = heifer::Options::new()
                .with_max_threads(threads)
                .with_max_memory_bytes(1024);
            assert!(matches!(
                heifer::decode_sequence_with_options(seq, &tight_seq),
                Err(Error::LimitExceeded(_))
            ));
            assert!(matches!(
                heifer::decode_sequence_reader_with_options(Cursor::new(seq), &tight_seq),
                Err(ReadError::Heif(Error::LimitExceeded(_)))
            ));
            assert!(matches!(
                heifer::decode_sequence_frame_with_options(seq, 0, &tight_seq),
                Err(Error::LimitExceeded(_))
            ));
            assert!(matches!(
                heifer::decode_sequence_reader_frame_with_options(Cursor::new(seq), 0, &tight_seq),
                Err(ReadError::Heif(Error::LimitExceeded(_)))
            ));
            let ok_seq = heifer::Options::new()
                .with_max_threads(threads)
                .with_max_memory_bytes(64 * 64 * 256);
            assert_eq!(
                heifer::decode_sequence_with_options(seq, &ok_seq)
                    .unwrap()
                    .count(),
                2
            );
            assert_eq!(
                heifer::decode_sequence_reader_with_options(Cursor::new(seq), &ok_seq)
                    .unwrap()
                    .count(),
                2
            );
            assert!(heifer::decode_sequence_frame_with_options(seq, 1, &ok_seq).is_ok());
            assert!(
                heifer::decode_sequence_reader_frame_with_options(Cursor::new(seq), 1, &ok_seq)
                    .is_ok()
            );
            assert!(matches!(
                heifer::decode_sequence_with_control(seq, &ok_seq, &cancelled),
                Err(Error::Cancelled)
            ));
            assert!(matches!(
                heifer::decode_sequence_reader_with_control(Cursor::new(seq), &ok_seq, &cancelled),
                Err(ReadError::Heif(Error::Cancelled))
            ));
        }

        // Track display size fits `max_pixels` (61x61), but coded HEVC picture is 64x64:
        // decode-time size error maps to `Error::LimitExceeded`.
        let odd_limit = heifer::Options::new()
            .with_max_threads(threads)
            .with_max_pixels(61 * 61);
        assert!(matches!(
            heifer::decode_sequence_with_options(&odd_seq, &odd_limit)
                .unwrap()
                .next(),
            Some(Err(Error::LimitExceeded(_)))
        ));
        assert!(matches!(
            heifer::decode_sequence_reader_with_options(Cursor::new(&odd_seq), &odd_limit)
                .unwrap()
                .next(),
            Some(Err(ReadError::Heif(Error::LimitExceeded(_))))
        ));
    }

    // Distinct error taxonomy: sequence-only -> Unsupported, malformed -> Invalid,
    // over-budget valid file -> LimitExceeded, cancelled -> Cancelled.
    let seq_only = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4"),
    )
    .unwrap();
    assert!(matches!(
        heifer::decode(&seq_only),
        Err(Error::Unsupported(_))
    ));
    let mut zw = HeifWriter::new();
    let zt = zw.add_image(&spec(0, 0, &grey(64, 32), None));
    let zg = zw.add_grid(1, 1, 64, 32, &[zt], None, None);
    zw.set_primary(zg);
    assert!(matches!(
        heifer::decode(&zw.finish()),
        Err(Error::Invalid(_))
    ));
}

/// Regression for pathological many-tile grids: a 64×64 grid (4,096 distinct tile items) sharing
/// a large `hvcC` alongside thousands of `iref` entries must not degrade quadratically in
/// `read_info`, full decoding, or cancellation.
#[test]
fn many_tile_grid_with_many_references_and_large_hvcc_stays_fast() {
    use heifer::{DecodeControl, Error, Options, PreviewOptions};
    use std::io::Cursor;
    use std::time::Instant;

    let picture = grey(16, 16);
    let mut bloated_nals = Vec::with_capacity(picture.parameter_sets.len() * 40);
    for _ in 0..40 {
        bloated_nals.extend(picture.parameter_sets.iter().cloned());
    }
    let config = HevcConfig::new(
        picture.profile_idc,
        picture.level_idc,
        picture.chroma_format,
        8,
        bloated_nals,
    );

    let mut writer = HeifWriter::new();
    let mut tiles = Vec::with_capacity(4096);
    for _ in 0..4096 {
        let mut s = ImageSpec::new(16, 16, config.clone(), &picture.slices);
        s.hidden = true;
        let id = writer.add_image(&s);
        tiles.push(id);
    }
    let grid = writer.add_grid(64, 64, 1024, 1024, &tiles, None, None);
    // Add 4,096 extra `iref` entries to exercise indexed reference lookups (`O(1)` vs `O(N*R)`).
    for &tile in &tiles {
        writer.add_reference(*b"cdsc", tile, &[grid]);
    }
    writer.set_primary(grid);
    let bytes = writer.finish();

    let t_info = Instant::now();
    let info = heifer::read_info(&bytes).unwrap();
    let info_elapsed = t_info.elapsed();
    assert_eq!((info.width, info.height, info.bit_depth), (1024, 1024, 8));
    assert_eq!(heifer::read_info_reader(Cursor::new(&bytes)).unwrap(), info);
    assert!(
        info_elapsed.as_secs() < 5,
        "read_info on 4096-tile grid took {info_elapsed:?}"
    );

    let cancelled = DecodeControl::new();
    cancelled.cancel();
    let opts = Options::new().with_max_threads(2);
    assert!(matches!(
        heifer::decode_with_control(&bytes, &opts, &cancelled),
        Err(Error::Cancelled)
    ));

    let t_dec = Instant::now();
    let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
    let dec_elapsed = t_dec.elapsed();
    assert_eq!((img.width, img.height), (1024, 1024));
    assert!(
        dec_elapsed.as_secs() < 15,
        "decode_rgba8 on 4096-tile grid took {dec_elapsed:?}"
    );

    let preview = heifer::decode_preview_rgba8(
        &bytes,
        &PreviewOptions::new(64, 64).with_decode_options(opts),
    )
    .unwrap();
    assert_eq!((preview.width, preview.height), (64, 64));
}

/// Regression for the remaining `hvcC` / `auxl` / `iovl` quadratic paths found in pre-1.11 review:
/// 1. 4,096-tile grid with VUI `matrix_coeffs = 12` (no `nclx`) and a bloated shared `hvcC`.
/// 2. 4,096-tile grid with per-tile HEVC alpha (`direct_alpha_item`) and a bloated shared `hvcC`.
/// 3. `iovl` repeating the same item 65,535 times in `read_info` and cancelled preview.
/// 4. Repeated tile (4,096×) with 20,000 non-alpha `auxl` references.
/// 5. 3-level nested grid with `max_threads = 6` (must not multiply threads).
/// 6. Cancelled `DecodeControl` during PQ (`transfer = 16`) tone mapping and preview.
#[test]
fn adversarial_hvcc_vui_alpha_iovl_nested_and_pq_cancel() {
    use heifer::{DecodeControl, Error, Options, PreviewOptions};
    use std::time::Instant;

    let bloat_config = |pic: &EncodedPicture| {
        let mut nals = Vec::with_capacity(pic.parameter_sets.len() * 40);
        for _ in 0..40 {
            nals.extend(pic.parameter_sets.iter().cloned());
        }
        HevcConfig::new(pic.profile_idc, pic.level_idc, pic.chroma_format, 8, nals)
    };

    let opts = Options::new().with_max_threads(2);

    // 1. VUI matrix_coeffs = 12 (chromaticity-derived), no `nclx`, 4,096 tiles, bloated `hvcC`.
    {
        let y = vec![128u8; 16 * 16];
        let c = vec![128u8; 8 * 8];
        let mut enc_cfg = EncoderConfig::default();
        enc_cfg.colour = (1, 13, 12);
        let pic = encode_picture(
            16,
            16,
            Planes {
                y: &y,
                chroma: Some((&c, &c)),
            },
            &enc_cfg,
        )
        .unwrap();
        let cfg = bloat_config(&pic);
        let mut w = HeifWriter::new();
        let mut tiles = Vec::with_capacity(4096);
        for _ in 0..4096 {
            let mut s = ImageSpec::new(16, 16, cfg.clone(), &pic.slices);
            s.hidden = true;
            tiles.push(w.add_image(&s));
        }
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(
            t.elapsed().as_secs() < 15,
            "VUI matrix 12 4096-tile decode took {:?}",
            t.elapsed()
        );
    }

    // 2. Per-tile HEVC alpha (`direct_alpha_item`) on 4,096 tiles with bloated shared `hvcC`.
    {
        let pic = grey(16, 16);
        let cfg = bloat_config(&pic);
        let mut w = HeifWriter::new();
        let mut tile_spec = ImageSpec::new(16, 16, cfg.clone(), &pic.slices);
        tile_spec.hidden = true;
        let tile = w.add_image(&tile_spec);
        let mut alpha_spec = ImageSpec::new(16, 16, cfg, &pic.slices);
        alpha_spec.auxiliary_type = Some(ALPHA_URN);
        alpha_spec.hidden = true;
        w.add_alpha(tile, &alpha_spec);
        let tiles = vec![tile; 4096];
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(img.has_alpha);
        assert!(
            t.elapsed().as_secs() < 15,
            "per-tile alpha 4096-tile decode took {:?}",
            t.elapsed()
        );
    }

    // 3. `iovl` naming the same item 65,535 times: `read_info` fast, preview honours cancel.
    {
        let pic = grey(16, 16);
        let cfg = bloat_config(&pic);
        let mut w = HeifWriter::new();
        let mut s = ImageSpec::new(16, 16, cfg, &pic.slices);
        s.hidden = true;
        let tile = w.add_image(&s);
        let layers = vec![(tile, 0, 0); 65_535];
        let _iovl = w.add_overlay(16, 16, [0, 0, 0, 65535], &layers, None);
        let bytes = w.finish();

        let t = Instant::now();
        let info = heifer::read_info(&bytes).unwrap();
        assert_eq!((info.width, info.height, info.bit_depth), (16, 16, 8));
        assert!(
            t.elapsed().as_secs() < 5,
            "read_info on 65535-input iovl took {:?}",
            t.elapsed()
        );

        let cancelled = DecodeControl::new();
        cancelled.cancel();
        let t_cancel = Instant::now();
        let res = heifer::decode_preview_rgba8_with_control(
            &bytes,
            &PreviewOptions::new(16, 16).with_decode_options(opts),
            &cancelled,
        );
        assert!(matches!(res, Err(Error::Cancelled)));
        assert!(
            t_cancel.elapsed().as_secs() < 2,
            "cancelled preview on iovl took {:?}",
            t_cancel.elapsed()
        );
    }

    // 4. Repeated tile (4,096×) + 20,000 non-alpha `auxl` references: `alpha_item` cached.
    {
        let pic = grey(16, 16);
        let cfg = HevcConfig::new(
            pic.profile_idc,
            pic.level_idc,
            pic.chroma_format,
            8,
            pic.parameter_sets.clone(),
        );
        let mut w = HeifWriter::new();
        let mut tile_spec = ImageSpec::new(16, 16, cfg.clone(), &pic.slices);
        tile_spec.hidden = true;
        let tile = w.add_image(&tile_spec);
        let mut dummy_aux = ImageSpec::new(16, 16, cfg, &pic.slices);
        dummy_aux.auxiliary_type = Some("urn:example:not-alpha");
        dummy_aux.hidden = true;
        let aux_id = w.add_image(&dummy_aux);
        for _ in 0..20_000 {
            w.add_reference(*b"auxl", aux_id, &[tile]);
        }
        let tiles = vec![tile; 4096];
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(!img.has_alpha);
        assert!(
            t.elapsed().as_secs() < 15,
            "4096-tile + 20000 non-alpha auxl took {:?}",
            t.elapsed()
        );
    }

    // 5. 3-level nested grid with `max_threads = 6` must decode cleanly without thread explosion.
    {
        let pic = grey(16, 16);
        let mut w = HeifWriter::new();
        let mut s = spec(16, 16, &pic, None);
        s.hidden = true;
        let tile = w.add_image(&s);
        let g1 = w.add_hidden_grid(2, 2, 32, 32, &[tile; 4], None);
        let g2 = w.add_hidden_grid(2, 2, 64, 64, &[g1; 4], None);
        let g3 = w.add_grid(2, 2, 128, 128, &[g2; 4], None, None);
        w.set_primary(g3);
        let bytes = w.finish();

        let img = heifer::decode_rgba8(&bytes, &Options::new().with_max_threads(6)).unwrap();
        assert_eq!((img.width, img.height), (128, 128));
        let preview = heifer::decode_preview_rgba8(
            &bytes,
            &PreviewOptions::new(64, 64).with_decode_options(Options::new().with_max_threads(6)),
        )
        .unwrap();
        assert_eq!((preview.width, preview.height), (64, 64));
    }

    // 6. Cancelled `DecodeControl` during PQ (`transfer = 16`) `decode_srgb_rgba8_with_control`.
    {
        let y = vec![128u8; 64 * 64];
        let c = vec![128u8; 32 * 32];
        let mut enc_cfg = EncoderConfig::default();
        enc_cfg.colour = (9, 16, 9); // Rec.2020 + PQ
        let pic = encode_picture(
            64,
            64,
            Planes {
                y: &y,
                chroma: Some((&c, &c)),
            },
            &enc_cfg,
        )
        .unwrap();
        let mut w = HeifWriter::new();
        let id = w.add_image(&spec(64, 64, &pic, None));
        w.set_primary(id);
        let bytes = w.finish();

        // Cancel once decode finishes, right before/during PQ tone mapping via progress callback
        // or pre-cancelled control.
        let cancelled = DecodeControl::new();
        cancelled.cancel();
        assert!(matches!(
            heifer::decode_srgb_rgba8_with_control(&bytes, &opts, &cancelled),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            heifer::decode_preview_rgba8_with_control(
                &bytes,
                &PreviewOptions::new(32, 32).with_decode_options(opts),
                &cancelled,
            ),
            Err(Error::Cancelled)
        ));
    }
}

/// The parameter sets (VPS, SPS, PPS) with 63 more PPS, each with explicit scaling lists.
fn with_63_more_pps(sets: &[Vec<u8>]) -> Vec<Vec<u8>> {
    assert_eq!(sets.len(), 3);
    let mut all = sets.to_vec();
    for id in 1u32..64 {
        let c = id + 1;
        let l = 32 - c.leading_zeros();
        let mut b = vec![0u8; (l - 1) as usize];
        b.extend((0..l).rev().map(|i| ((c >> i) & 1) as u8));
        b.extend([
            1, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ]);
        for size in 0..4 {
            for _ in 0..(if size == 3 { 2 } else { 6 }) {
                b.push(1);
                if size > 1 {
                    b.push(1);
                }
                b.extend(vec![1u8; if size == 0 { 16 } else { 64 }]);
            }
        }
        b.extend([0, 1, 0, 0, 1]);
        while b.len() % 8 != 0 {
            b.push(0);
        }
        let mut o = sets[2][..2].to_vec();
        o.extend(
            b.chunks(8)
                .map(|ch| ch.iter().fold(0u8, |a, &x| (a << 1) | x)),
        );
        all.push(o);
    }
    all
}

/// Regression for the 6 adversarial edge cases from the pre-1.11.0 re-review:
/// 1. `badsps`: 4,096-tile grid sharing a bloated `hvcC` whose last SPS is invalid.
/// 2. `slots`: 64 small shared `hvcC` boxes followed by one large `hvcC` used by 3,968 tiles.
/// 3. `nested1`: 65 unused `hvcC` boxes + 1×1 inner grid repeated 4,096×.
/// 4. `alpha1`: 65 unused `hvcC` boxes + tile repeated 4,096× with bloated `hvcC` on its alpha.
/// 5. `pred`: predicted tile (`pred`) repeated 4,096× with bloated `hvcC`.
/// 6. `lists`: single 16×16 image with 63 explicit-scaling-list PPSs followed by 2,000 SPS copies.
#[test]
fn adversarial_badsps_slots_nested_alpha_pred_and_scaling_lists() {
    use heifer::{Error, Options};
    use std::time::Instant;

    let pic = grey(16, 16);
    let rep_nals = |times: usize| {
        let mut nals = Vec::with_capacity(pic.parameter_sets.len() * times);
        for _ in 0..times {
            nals.extend(pic.parameter_sets.iter().cloned());
        }
        nals
    };
    let big_nals = rep_nals(400);
    let cfg_with = |nals: Vec<Vec<u8>>| {
        HevcConfig::new(pic.profile_idc, pic.level_idc, pic.chroma_format, 8, nals)
    };
    let small_nals = |i: usize| {
        let mut n = pic.parameter_sets.clone();
        n.push(vec![
            0x4e,
            1,
            ((i >> 8) as u8) | 1,
            (i & 255) as u8,
            (i % 251) as u8 + 1,
        ]);
        n
    };
    let opts = Options::new().with_max_threads(2);

    // 1. `badsps`: shared bloated `hvcC` whose last SPS is truncated/invalid.
    {
        let mut nals = big_nals.clone();
        nals.push(vec![0x42, 1, 1]);
        let cfg = cfg_with(nals);
        let mut w = HeifWriter::new();
        let mut tiles = Vec::with_capacity(4096);
        for _ in 0..4096 {
            let mut s = ImageSpec::new(16, 16, cfg.clone(), &pic.slices);
            s.hidden = true;
            tiles.push(w.add_image(&s));
        }
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        assert!(heifer::read_info(&bytes).is_err());
        assert!(
            t.elapsed().as_secs() < 2,
            "badsps read_info took {:?}",
            t.elapsed()
        );
    }

    // 2. `slots`: 64 small shared `hvcC` boxes before a large one used by 3,968 tiles.
    {
        let mut w = HeifWriter::new();
        let mut tiles = Vec::with_capacity(4096);
        for i in 0..64 {
            let cfg = cfg_with(small_nals(i));
            for _ in 0..2 {
                let mut s = ImageSpec::new(16, 16, cfg.clone(), &pic.slices);
                s.hidden = true;
                tiles.push(w.add_image(&s));
            }
        }
        let big_cfg = cfg_with(big_nals.clone());
        while tiles.len() < 4096 {
            let mut s = ImageSpec::new(16, 16, big_cfg.clone(), &pic.slices);
            s.hidden = true;
            tiles.push(w.add_image(&s));
        }
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(
            t.elapsed().as_secs() < 5,
            "slots decode took {:?}",
            t.elapsed()
        );
    }

    // 3. `nested1`: 65 unused `hvcC` boxes + 1×1 inner grid repeated 4,096×.
    {
        let mut w = HeifWriter::new();
        for i in 0..65 {
            let mut s = ImageSpec::new(16, 16, cfg_with(small_nals(i)), &pic.slices);
            s.hidden = true;
            w.add_image(&s);
        }
        let mut s = ImageSpec::new(16, 16, cfg_with(big_nals.clone()), &pic.slices);
        s.hidden = true;
        let id = w.add_image(&s);
        let inner = w.add_hidden_grid(1, 1, 16, 16, &[id], None);
        let tiles = vec![inner; 4096];
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(
            t.elapsed().as_secs() < 5,
            "nested1 decode took {:?}",
            t.elapsed()
        );
    }

    // 4. `alpha1`: 65 unused `hvcC` boxes + repeated tile whose alpha holds the bloated `hvcC`.
    {
        let mut w = HeifWriter::new();
        for i in 0..65 {
            let mut s = ImageSpec::new(16, 16, cfg_with(small_nals(i)), &pic.slices);
            s.hidden = true;
            w.add_image(&s);
        }
        let mut s = ImageSpec::new(16, 16, cfg_with(pic.parameter_sets.clone()), &pic.slices);
        s.hidden = true;
        let id = w.add_image(&s);
        let mut a = ImageSpec::new(16, 16, cfg_with(big_nals.clone()), &pic.slices);
        a.auxiliary_type = Some(ALPHA_URN);
        a.hidden = true;
        w.add_alpha(id, &a);
        let tiles = vec![id; 4096];
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(img.has_alpha);
        assert!(
            t.elapsed().as_secs() < 5,
            "alpha1 decode took {:?}",
            t.elapsed()
        );
    }

    // 5. `pred`: predicted tile (`pred`) repeated 4,096× with bloated `hvcC`.
    {
        let big_cfg = cfg_with(big_nals);
        let mut w = HeifWriter::new();
        let mut bs = ImageSpec::new(16, 16, big_cfg.clone(), &pic.slices);
        bs.hidden = true;
        let base = w.add_image(&bs);
        let mut is = ImageSpec::new(16, 16, big_cfg, &pic.slices);
        is.hidden = true;
        let id = w.add_image(&is);
        w.add_reference(*b"pred", id, &[base]);
        let tiles = vec![id; 4096];
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (1024, 1024));
        assert!(
            t.elapsed().as_secs() < 5,
            "pred decode took {:?}",
            t.elapsed()
        );
    }

    // 6. `lists`: single 16×16 image with 63 explicit-scaling-list PPSs then 2,000 SPS copies.
    {
        let mut v = with_63_more_pps(&pic.parameter_sets);
        let sps = v[1].clone();
        for _ in 0..2000 {
            v.push(sps.clone());
        }
        let mut w = HeifWriter::new();
        let id = w.add_image(&ImageSpec::new(16, 16, cfg_with(v), &pic.slices));
        w.set_primary(id);
        let bytes = w.finish();

        let t = Instant::now();
        let info = heifer::read_info(&bytes).unwrap();
        assert_eq!((info.width, info.height), (16, 16));
        let img = heifer::decode_rgba8(&bytes, &opts).unwrap();
        assert_eq!((img.width, img.height), (16, 16));
        assert!(
            t.elapsed().as_secs() < 2,
            "lists read_info + decode took {:?}",
            t.elapsed()
        );
    }

    // 7. Budget check: 75 distinct large `hvcC` boxes (>64 cap) repeated across 4,096 tiles
    // exceeds the uncached `hvcC` byte budget (~90 MB > 64 MB) and must fail fast.
    {
        let mut w = HeifWriter::new();
        let mut tiles = Vec::with_capacity(4096);
        let big75: Vec<_> = (0..75)
            .map(|i| {
                let mut n = rep_nals(2000);
                n.push(vec![0x4e, 1, 1, i as u8, 1]);
                let mut s = ImageSpec::new(16, 16, cfg_with(n), &pic.slices);
                s.hidden = true;
                w.add_image(&s)
            })
            .collect();
        for i in 0..4096 {
            tiles.push(big75[i % 75]);
        }
        let g = w.add_grid(64, 64, 1024, 1024, &tiles, None, None);
        w.set_primary(g);
        let bytes = w.finish();

        let t = Instant::now();
        let res = heifer::decode_rgba8(&bytes, &opts);
        assert!(
            matches!(res, Err(Error::Invalid(_))),
            "expected Invalid, got {:?}",
            res.as_ref().map(|img| (img.width, img.height))
        );
        assert!(
            t.elapsed().as_secs() < 2,
            "over-cap uncached hvcC rejection took {:?}",
            t.elapsed()
        );
    }
}

/// A tile repeated in a grid costs what its own picture needs, whatever parameter sets come with
/// it, and what its predicted images read counts in the budget.
#[test]
fn repeated_tiles_only_read_the_parameter_sets_they_use() {
    use heifer::{Error, Options};
    use std::time::Instant;

    let pic = grey(16, 16);
    let cfg = |nals: &[Vec<u8>]| {
        HevcConfig::new(
            pic.profile_idc,
            pic.level_idc,
            pic.chroma_format,
            8,
            nals.to_vec(),
        )
    };
    let opts = Options::new().with_max_threads(2);
    let hidden = |w: &mut HeifWriter, nals: &[Vec<u8>], data: &[Vec<u8>]| {
        let mut s = ImageSpec::new(16, 16, cfg(nals), data);
        s.hidden = true;
        w.add_image(&s)
    };
    let grid = |mut w: HeifWriter, tile: u32| {
        let g = w.add_grid(128, 128, 2048, 2048, &vec![tile; 128 * 128], None, None);
        w.set_primary(g);
        w.finish()
    };
    let decode = |name: &str, bytes: &[u8]| {
        let t = Instant::now();
        let image = heifer::decode_rgba8(bytes, &opts);
        let elapsed = t.elapsed();
        assert!(elapsed.as_secs() < 5, "{name} took {elapsed:?}");
        image
    };

    let mut w = HeifWriter::new();
    let tile = hidden(&mut w, &pic.parameter_sets, &pic.slices);
    let expected = decode("plain", &grid(w, tile)).unwrap();

    let many = with_63_more_pps(&pic.parameter_sets);
    // The SPS again, with other trailing bytes: the PPSs of `hvcC` would all be read again.
    let mut sps = pic.parameter_sets[1].clone();
    sps.push(1);
    let in_band = [vec![sps], pic.slices.clone()].concat();
    let mut w = HeifWriter::new();
    let tile = hidden(&mut w, &many, &in_band);
    let image = decode("SPS in the tile", &grid(w, tile)).unwrap();
    assert!(image.data == expected.data);

    // A tile with no slice, then one with its own PPSs.
    let in_band = [&many[..], &pic.slices[..]].concat();
    let mut w = HeifWriter::new();
    let tile = hidden(&mut w, &pic.parameter_sets, &in_band[..20]);
    assert!(decode("cut tile", &grid(w, tile)).is_err());
    let mut w = HeifWriter::new();
    let tile = hidden(&mut w, &pic.parameter_sets, &in_band[60..]);
    let image = decode("sets in the tile", &grid(w, tile)).unwrap();
    assert!(image.data == expected.data);

    // References that change `hvcC` at every picture.
    let other = [&many[..], &[vec![0x4e, 1, 1, 1, 1]]].concat();
    let mut w = HeifWriter::new();
    let refs = [
        hidden(&mut w, &other, &pic.slices),
        hidden(&mut w, &many, &pic.slices),
        hidden(&mut w, &other, &pic.slices),
    ];
    let tile = hidden(&mut w, &many, &pic.slices);
    w.add_reference(*b"pred", tile, &refs);
    let image = decode("predicted tile", &grid(w, tile)).unwrap();
    assert!(image.data == expected.data);

    // 16,384 times 64 KiB of SEI, in the picture that the tile is predicted from.
    let long = [vec![vec![0x4e, 1, 5, 1, 2, 3, 4]; 6000], pic.slices.clone()].concat();
    let mut w = HeifWriter::new();
    let base = hidden(&mut w, &pic.parameter_sets, &long);
    let tile = hidden(&mut w, &pic.parameter_sets, &pic.slices);
    w.add_reference(*b"pred", tile, &[base]);
    let refused = decode("long reference", &grid(w, tile));
    assert!(matches!(refused, Err(Error::Invalid(_))));

    // 16,384 × 8 pictures, over the number that a derived image may visit.
    let mut w = HeifWriter::new();
    let base = hidden(&mut w, &pic.parameter_sets, &pic.slices);
    let tile = hidden(&mut w, &pic.parameter_sets, &pic.slices);
    w.add_reference(*b"pred", tile, &[base; 8]);
    let refused = decode("many references", &grid(w, tile));
    assert!(matches!(refused, Err(Error::Invalid(_))));
}

/// Found by fuzzing: images that cover the transparent background of an overlay make it opaque,
/// which its headers do not tell. A `Viewer` tells the same as the whole image, first and again.
#[test]
fn viewers_tell_whether_overlays_are_opaque() {
    let picture = grey(512, 64);
    for (x, transparent) in [(0, false), (8, true)] {
        for in_grid in [false, true] {
            let mut writer = HeifWriter::new();
            let mut layer = spec(512, 64, &picture, None);
            layer.hidden = true;
            let layer = writer.add_image(&layer);
            let overlay = writer.add_overlay(512, 64, [0; 4], &[(layer, x, 0)], None);
            if in_grid {
                writer.add_grid(1, 2, 1024, 64, &[overlay; 2], None, None);
            }
            let bytes = writer.finish();
            let whole = heifer::decode_srgb_rgba8(&bytes, &heifer::Options::new()).unwrap();
            assert_eq!(whole.has_alpha, transparent);
            let mut viewer = heifer::Viewer::open(bytes).unwrap();
            for _ in 0..2 {
                let all = heifer::Region::new(0, 0, whole.width, whole.height);
                let control = heifer::DecodeControl::new();
                assert!(viewer.view(all, (0, 0), &control).unwrap() == whole);
                let part = viewer.view(heifer::Region::new(20, 3, 30, 40), (0, 0), &control);
                assert!(part.unwrap() == whole.crop(20, 3, 30, 40));
            }
        }
    }
}
