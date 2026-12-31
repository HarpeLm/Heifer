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
    // Pictures decoded at once are the same.
    let mut ahead = SequenceDecoder::new(options.with_max_threads(3));
    let units = access_units(data);
    for (at, unit) in units.iter().take(16).enumerate() {
        while let Some(next) = units.get(at + ahead.pictures_ahead()) {
            if !ahead.decode_ahead(next) {
                break;
            }
        }
        assert!(
            decoder.decode(unit) == ahead.decode(unit),
            "a picture decoded ahead differs"
        );
        let _ = display_decoder.decode_in_display_order(unit);
        let _ = layer_decoder.decode_layers_in_display_order(unit);
    }
    let _ = layer_decoder.flush_layers();
    let _ = display_decoder.flush();
});
