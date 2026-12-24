//! AV1 OBUs, headers, tiles and frame decoding on arbitrary bytes, raw and inside AVIF items:
//! must never panic.
#![no_main]
use heifer_av1_dec::{Decoder, ObuType, SequenceHeader, SymbolDecoder, frames, obus};
use libfuzzer_sys::fuzz_target;

fn read(data: &[u8], config_obus: &[u8]) {
    for obu in obus(data).flatten() {
        if obu.obu_type == ObuType::SequenceHeader {
            let _ = SequenceHeader::parse(obu.payload);
        }
    }
    // On one thread most of the time, to maximise exec/s under -fork. The length decides: the
    // first bytes are those of the same few OBU headers.
    let threads = if data.len() % 8 == 0 { 3 } else { 1 };
    let mut decoder = Decoder::new().with_threads(threads);
    let mut frames = frames(data, config_obus).unwrap_or_default();
    for frame in &frames {
        for tile in &frame.tiles {
            if let Ok(mut symbols) = SymbolDecoder::new(tile.data, frame.header.disable_cdf_update)
            {
                let mut cdf = [4096, 12288, 32768, 0];
                for _ in 0..64 {
                    let _ = symbols.read_symbol(&mut cdf);
                    let _ = symbols.read_literal(3);
                }
                let _ = symbols.finish();
            }
        }
    }
    // Keeps the planes small (256K px): the size limit is the caller's job.
    frames.retain(|f| {
        u64::from(f.header.upscaled_width) * u64::from(f.header.frame_height) <= 1 << 18
    });
    if threads == 1 {
        for frame in &frames {
            let _ = decoder.decode(frame);
        }
        return;
    }
    // All the pictures are kept.
    frames.truncate(64);
    // Several frames at once give what they give one after the other, up to the first error.
    let mut ahead = Vec::new();
    let error = decoder
        .decode_ahead(&frames, |picture| ahead.push(picture))
        .err();
    let mut decoder = Decoder::new().with_threads(1 + data.len() / 8 % 2);
    let mut ahead = ahead.into_iter();
    for frame in &frames {
        match decoder.decode_native(frame) {
            Ok(picture) => assert!(ahead.next() == Some(picture)),
            Err(_) => {
                // Which error of a frame with several is found first may change.
                assert!(error.is_some() && ahead.next().is_none());
                return;
            }
        }
    }
    assert!(error.is_none() && ahead.next().is_none());
}

fuzz_target!(|data: &[u8]| {
    read(data, &[]);
    if let Ok(file) = heifer_isobmff::HeifFile::parse(data) {
        for item in &file.items {
            let config = file.av1_config(item.id).ok().flatten();
            let config_obus = config.as_ref().map_or(&[][..], |c| &c.config_obus);
            read(config_obus, &[]);
            if item.item_type.0 == *b"av01"
                && let Ok(bytes) = file.item_data(item.id)
            {
                read(&bytes, config_obus);
            }
        }
    }
});
