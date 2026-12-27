//! Streams that aomenc, SVT-AV1 and rav1e made of synthetic clips, with random settings, decode to
//! the samples of dav1d or libaom.

use heifer_av1_dec::{Decoder, NativePicture, SamplePlanes, frames};
use std::path::Path;

/// 160 streams of a few small pictures, which reach together every line and branch of the decoder
/// that the 1237 they were chosen from reach: 8 to 12 bits, every format, tiles,
/// super-resolution, resized references, film grain, screen content. Each comes after its length
/// (4 bytes) and the hash of its samples (8 bytes).
const COUNT: usize = 160;

#[test]
fn random_streams_match_the_reference_decoders() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/streams/random.bin");
    let data = std::fs::read(path).unwrap();
    let (mut rest, mut count) = (&data[..], 0);
    while let Some((length, tail)) = rest.split_first_chunk() {
        let (hash, tail) = tail.split_first_chunk().unwrap();
        let (stream, tail) = tail.split_at(u32::from_be_bytes(*length) as usize);
        rest = tail;
        let frames = frames(stream, &[]).unwrap();
        for (threads, ahead) in [(1, 1), (4, 1), (4, 5)] {
            let mut decoder = Decoder::new().with_threads(threads);
            let mut pictures = Vec::new();
            for frames in frames.chunks(ahead) {
                if ahead == 1 {
                    pictures.extend(decoder.decode_native(&frames[0]).unwrap());
                } else {
                    let show = |picture| pictures.extend(picture);
                    decoder.decode_ahead(frames, show).unwrap();
                }
            }
            assert_eq!(
                hash_of(&pictures),
                u64::from_be_bytes(*hash),
                "stream {count}, {threads} threads, {ahead} frames at once"
            );
        }
        count += 1;
    }
    assert_eq!(count, COUNT);
}

/// The hash of the bytes of the samples (FNV-1a).
fn hash_of(pictures: &[NativePicture]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    let mut add = |byte: u8| {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    };
    for picture in pictures {
        match &picture.planes {
            SamplePlanes::U8(planes) => planes.iter().flatten().for_each(|&v| add(v)),
            SamplePlanes::U16(planes) => {
                let samples = planes.iter().flatten();
                samples.for_each(|v| v.to_le_bytes().into_iter().for_each(&mut add));
            }
        }
    }
    hash
}
