//! Inputs that once crashed, hung or exhausted memory in the `container`, `decode`, `gain_map`,
//! `info`, `parallel` and `preview` fuzz targets go through the same calls, without a panic.
//! Before this test they only seeded fuzzing, so a regression did not fail CI. (`hevc` has its
//! own.)

use heifer_isobmff::{HeifFile, track};
use std::io::Cursor;

fn inputs(target: &str) -> Vec<Vec<u8>> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/regressions")
        .join(target);
    let inputs: Vec<Vec<u8>> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| std::fs::read(e.unwrap().path()).unwrap())
        .collect();
    assert!(!inputs.is_empty(), "no {target} regression");
    inputs
}

fn options() -> heifer::Options {
    heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(1 << 17)
}

#[test]
fn container_regressions_do_not_panic() {
    for data in inputs("container") {
        if let Ok(file) = HeifFile::parse(&data) {
            for item in &file.items {
                let _ = file.item_data(item.id);
                let _ = file.hevc_bitstream(item.id);
                let _ = file.grid(item.id);
                let _ = file.image_size(item.id);
            }
        }
        if let Ok(tracks) = track::parse_tracks(&data) {
            for t in &tracks {
                let _ = t.presentation();
                for i in 0..t.samples.len().min(64) {
                    let _ = t.sample_data(&data, i);
                }
            }
        }
    }
}

#[test]
fn decode_regressions_do_not_panic() {
    let options = options();
    for data in inputs("decode") {
        let _ = heifer::decode_with_options(&data, &options);
        let _ = heifer::decode_reader_with_options(Cursor::new(&data), &options);
        if let Ok(frames) = heifer::decode_sequence_with_options(&data, &options) {
            frames.take(8).for_each(drop);
        }
    }
}

#[test]
fn gain_map_regressions_do_not_panic() {
    let options = options();
    for data in inputs("gain_map") {
        let _ = heifer::read_gain_map_with_options(&data, &options);
        let _ = heifer::read_gain_map_reader(Cursor::new(&data), &options);
        let _ = heifer::decode_hdr_with_options(&data, &options, 4.0);
    }
}

/// With the assertions of the `info` target: most of its findings are functions that disagree.
#[test]
fn info_regressions_agree_with_decoding() {
    let options = options();
    for data in inputs("info") {
        let info = heifer::read_info(&data);
        if let (Ok(a), Ok(b)) = (&info, heifer::read_info_reader(Cursor::new(&data))) {
            assert_eq!(a, &b, "read_info and read_info_reader differ");
        }
        let decoded = heifer::decode_with_options(&data, &options);
        let rgba8 = heifer::decode_reader_rgba8(Cursor::new(&data), &options);
        let Ok(image) = decoded else { continue };
        let info = info.expect("read_info must succeed when decode succeeds");
        assert_eq!(
            (info.width, info.height, info.bit_depth),
            (image.width, image.height, image.bit_depth)
        );
        if info.item_type.0 != *b"iovl" {
            assert_eq!(info.has_alpha, image.has_alpha);
        }
        if let (8, Ok(rgba8)) = (image.bit_depth, rgba8) {
            assert_eq!(image.to_rgba8(), rgba8.data);
        }
    }
}

#[test]
fn parallel_regressions_decode_the_same_on_several_threads() {
    for data in inputs("parallel") {
        let decode =
            |threads| heifer::decode_with_options(&data, &options().with_max_threads(threads)).ok();
        assert!(decode(1) == decode(4), "parallel decoding differs");
    }
}

#[test]
fn preview_regressions_do_not_panic() {
    let options = heifer::PreviewOptions::new(128, 128).with_decode_options(options());
    for data in inputs("preview") {
        let _ = heifer::decode_preview_rgba8(&data, &options);
        let _ = heifer::decode_reader_preview_rgba8(Cursor::new(&data), &options);
    }
}
