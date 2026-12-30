//! Streams of random settings and random data decode to the samples of the reference software.

use heifer_hevc_dec::decoder::{
    DecodeOptions, DecodeWorkspace, decode_picture, decode_picture_view_into,
};
use heifer_hevc_dec::nal::access_units;
use heifer_hevc_dec::recon::{DecodedFrameView, Frame};
use heifer_hevc_dec::sequence::SequenceDecoder;

/// 214 streams of a few small pictures, together with nearly every pair of the options of HEVC
/// version 1 and the Range Extensions: formats, 8 to 16 bits, tiles, wavefronts, slices, tools.
/// 37 were chosen because they notice errors put into the decoder that the others miss. The last 47
/// have the tools for screen content, and 14 of these colour planes coded apart.
/// Each comes after its length (4 bytes) and the hash of its samples (FNV-1a, 8 bytes), which are
/// the same with HM 20 built with `HIGH_BITDEPTH`, and those of the last 47 with the version of
/// `scripts/random-hevc.sh`, which gets the colour planes coded apart one by one.
const STREAMS: &[u8] = include_bytes!("data/generated.bin");

#[test]
fn generated_streams_match_the_reference_software() {
    let (mut rest, mut count) = (STREAMS, 0);
    while let Some((length, tail)) = rest.split_first_chunk() {
        let (hash, tail) = tail.split_first_chunk().unwrap();
        let (stream, tail) = tail.split_at(u32::from_be_bytes(*length) as usize);
        rest = tail;
        for threads in [1, 4] {
            let options = DecodeOptions::new().with_max_threads(threads);
            let mut decoder = SequenceDecoder::new(options);
            let mut frames = Vec::new();
            for unit in access_units(stream) {
                frames.extend(decoder.decode_in_display_order(unit).unwrap());
            }
            frames.extend(decoder.flush());
            let expected = u64::from_be_bytes(*hash);
            assert_eq!(
                hash_of(&frames),
                expected,
                "stream {count}, {threads} threads"
            );
            // The function for several layers gives the same pictures of a stream with only one.
            if threads == 1 {
                let mut decoder = SequenceDecoder::new(options);
                let mut layers = Vec::new();
                for unit in access_units(stream) {
                    layers.extend(decoder.decode_layers_in_display_order(unit).unwrap());
                }
                layers.extend(decoder.flush_layers());
                let layers: Vec<_> = layers.into_iter().flatten().map(|l| l.frame).collect();
                assert_eq!(layers, frames, "stream {count}");
            }
            // A picture alone is decoded another way, into 8-bit samples when that is enough.
            if frames.len() == 1 && access_units(stream).len() == 1 {
                let picture = decode_picture(stream, options).unwrap();
                assert_eq!(picture, frames[0], "stream {count}, {threads} threads");
                let mut workspace = DecodeWorkspace::default();
                let (view, _) = decode_picture_view_into(stream, options, &mut workspace).unwrap();
                match view {
                    DecodedFrameView::U8(frame, crop) => {
                        assert_eq!(frame.to_frame_cropped(crop), picture, "stream {count}");
                    }
                    // Streams from the 200th on: colour planes coded apart.
                    _ => assert!(picture.bit_depth.iter().any(|&bits| bits > 8) || count >= 200),
                }
            }
        }
        count += 1;
    }
    assert_eq!(count, 214);
}

/// The hash of the samples (FNV-1a).
fn hash_of(frames: &[Frame]) -> u64 {
    let samples = frames.iter().flat_map(|f| {
        let planes = if f.chroma_format == 0 { 1 } else { 3 };
        f.planes[..planes].iter().flatten()
    });
    samples.fold(0xcbf2_9ce4_8422_2325, |h, &v| {
        (h ^ u64::from(v)).wrapping_mul(0x0100_0000_01b3)
    })
}
