//! Pictures whose rows of CTBs are decoded side by side: the same as in order, even damaged.
#![cfg(all(feature = "heic", feature = "heic-encoder"))]

use heifer::{EncodeOptions, Options, decode_rgba8, encode_rgba8};
use heifer_hevc_dec::nal::{NalUnit, split_annex_b};
use heifer_hevc_dec::params::ParameterSets;

#[test]
fn threads_do_not_change_a_wavefront() {
    let (w, h) = (1000u32, 600u32);
    let pixels: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            let texture = ((x * 7) ^ (y * 13)) % 61;
            [x / 4 + texture, y / 3 + texture / 2, (x + y) / 7, 255].map(|v| v as u8)
        })
        .collect();
    let file = encode_rgba8(w, h, &pixels, &EncodeOptions::new().with_max_threads(4)).unwrap();

    // Without this, the test would not say anything.
    let container = heifer_isobmff::HeifFile::parse(&file).unwrap();
    let picture = container.primary_item().unwrap().id;
    let stream = container.hevc_bitstream(picture).unwrap();
    let mut sets = ParameterSets::default();
    for nal in split_annex_b(&stream).map(|nal| NalUnit::parse(nal).unwrap()) {
        if !nal.header.unit_type.is_slice() {
            sets.add(&nal).unwrap();
        }
    }
    let pps = sets.pps.iter().flatten().next().unwrap();
    assert!(pps.entropy_coding_sync_enabled_flag);

    let decode = |file: &[u8], threads| {
        let options = Options::new().with_max_threads(threads);
        decode_rgba8(file, &options)
            .map(|image| image.data)
            .map_err(|e| e.to_string())
    };
    let one = decode(&file, 1).unwrap();
    for threads in [2, 3, 4] {
        assert!(decode(&file, threads) == Ok(one.clone()), "{threads}");
    }

    // One damaged byte at a time, from the slice header and its entry points on.
    let slice = file.len() - container.item_data(picture).unwrap().len();
    let mut errors = 0;
    for i in 0..60 {
        let mut damaged = file.clone();
        let at = slice
            + if i < 40 {
                i
            } else {
                i * i * 7 % (file.len() - slice)
            };
        damaged[at] ^= 0x15 << (i % 3);
        let expected = decode(&damaged, 1);
        errors += u32::from(expected.is_err());
        assert!(decode(&damaged, 4) == expected, "byte {i}");
    }
    assert!(errors > 0);
}
