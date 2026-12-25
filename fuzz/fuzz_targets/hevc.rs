//! HEVC decoding of an arbitrary Annex B bitstream: must never panic.
#![no_main]
use heifer_hevc_dec::decoder::{DecodeOptions, decode_picture};
use heifer_hevc_dec::nal::access_units;
use heifer_hevc_dec::sequence::SequenceDecoder;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Small size limit so that each run is fast; larger pictures are rejected early.
    let options = DecodeOptions::new()
        .with_verify_hash(true)
        .with_max_pixels(1 << 17);
    // Rows of blocks decoded on several threads give the same picture, or fail too.
    let picture = decode_picture(data, options).ok();
    let threaded = decode_picture(data, options.with_max_threads(4)).ok();
    assert!(picture == threaded, "the picture depends on the threads");
    // The same bytes as a sequence: inter prediction, reference pictures, POC, TMVP and bumping.
    let mut decoder = SequenceDecoder::new(options);
    let mut display_decoder = SequenceDecoder::new(options);
    // And with every layer, for multi-view streams.
    let mut layer_decoder = SequenceDecoder::new(options);
    for unit in access_units(data).into_iter().take(16) {
        let _ = decoder.decode(unit);
        let _ = display_decoder.decode_in_display_order(unit);
        let _ = layer_decoder.decode_layers_in_display_order(unit);
    }
    let _ = layer_decoder.flush_layers();
    let _ = display_decoder.flush();
});
