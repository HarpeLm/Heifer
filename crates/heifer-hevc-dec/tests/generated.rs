//! Streams of random settings and random data decode to the samples of the reference software.

use heifer_hevc_dec::decoder::DecodeOptions;
use heifer_hevc_dec::nal::access_units;
use heifer_hevc_dec::sequence::SequenceDecoder;

/// 130 streams of a few small pictures, together with nearly every pair of the options of HEVC
/// version 1 and the Range Extensions: formats, 8 to 16 bits, tiles, wavefronts, slices, tools.
/// Each comes after its length (4 bytes) and the hash of its samples (FNV-1a, 8 bytes), which are
/// the same with HM 20 built with `HIGH_BITDEPTH`.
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
            let samples = frames.iter().flat_map(|f| {
                let planes = if f.chroma_format == 0 { 1 } else { 3 };
                f.planes[..planes].iter().flatten()
            });
            let found = samples.fold(0xcbf2_9ce4_8422_2325, |h: u64, &v| {
                (h ^ u64::from(v)).wrapping_mul(0x0100_0000_01b3)
            });
            let expected = u64::from_be_bytes(*hash);
            assert_eq!(found, expected, "stream {count}, {threads} threads");
        }
        count += 1;
    }
    assert_eq!(count, 130);
}
