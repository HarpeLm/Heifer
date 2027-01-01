//! Decodes the small AV1 streams of `tests/streams` and compares every sample with the picture
//! aomdec made from the same stream (`scripts/make-av1-streams.sh`).

use heifer_av1_dec::{CodedFrame, Decoder, Error, NativePicture, Picture, frames};
use std::path::Path;

fn read(name: &str) -> (Vec<u8>, Vec<u8>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/streams");
    let data = std::fs::read(dir.join(format!("{name}.obu"))).unwrap();
    let expected = std::fs::read(dir.join(format!("{name}.yuv"))).unwrap();
    (data, expected)
}

/// Threads to decode with besides one: as many as there are 64-row bands, so that the filters
/// split even these small pictures.
const MANY_THREADS: usize = 64;

/// A stream of one intra frame, decoded on one thread and on many.
fn check(name: &str) {
    let (data, expected) = read(name);
    let frames = heifer_av1_dec::frames(&data, &[]).unwrap();
    assert_eq!(frames.len(), 1, "{name}");
    let picture = heifer_av1_dec::decode_frame(&frames[0]).unwrap();
    let mut offset = 0;
    compare(name, &picture, &expected, &mut offset);
    assert_eq!(offset, expected.len(), "{name}: size");
    let mut decoder = heifer_av1_dec::Decoder::new().with_threads(MANY_THREADS);
    let picture = decoder.decode(&frames[0]).unwrap().unwrap();
    let mut offset = 0;
    compare(
        &format!("{name} on threads"),
        &picture,
        &expected,
        &mut offset,
    );
}

/// A stream of several frames, every shown one compared in order, on one thread and on many.
fn check_sequence(name: &str) {
    let (data, expected) = read(name);
    for threads in [1, MANY_THREADS] {
        let mut decoder = heifer_av1_dec::Decoder::new().with_threads(threads);
        let (mut offset, mut shown) = (0, 0);
        for frame in heifer_av1_dec::frames(&data, &[]).unwrap() {
            if let Some(picture) = decoder.decode(&frame).unwrap() {
                compare(
                    &format!("{name} frame {shown}, {threads} threads"),
                    &picture,
                    &expected,
                    &mut offset,
                );
                shown += 1;
            }
        }
        assert!(shown > 1, "{name}: {shown} frames shown");
        assert_eq!(offset, expected.len(), "{name}: size");
    }
    let frames = heifer_av1_dec::frames(&data, &[]).unwrap();
    for threads in [1, 2, 4, 16] {
        for batch in [2, 5, frames.len()] {
            let case = format!("{name}, {threads} threads, batches of {batch}");
            same(&case, &ahead(&frames, threads, batch), &in_order(&frames));
        }
    }
}

/// The streams to damage: one per tool that changes how frames wait for each other.
const SEQUENCES: [&str; 7] = [
    "inter",
    "inter_obmc",
    "inter_segmentation",
    "inter_tiles_delta_lf",
    "inter_threads",
    "inter_resize",
    "grain_inter",
];

/// What decoding gives: the pictures shown, and whether an error ended it. Which one of a frame
/// with several depends on the threads.
type Decoded = (Vec<NativePicture>, bool);

/// Checks that decoding gave `want`, without printing the pictures.
fn same(case: &str, got: &Decoded, want: &Decoded) {
    assert_eq!(got.1, want.1, "{case}");
    assert_eq!(got.0.len(), want.0.len(), "{case}: pictures");
    for (i, (got, want)) in got.0.iter().zip(&want.0).enumerate() {
        assert!(got == want, "{case}: picture {i} differs");
    }
}

/// `frames` decoded one after the other, on one thread, up to the first error.
fn in_order(frames: &[CodedFrame]) -> Decoded {
    let mut decoder = Decoder::new();
    let mut shown = Vec::new();
    for frame in frames {
        match decoder.decode_native(frame) {
            Ok(picture) => shown.extend(picture),
            Err(_) => return (shown, true),
        }
    }
    (shown, false)
}

/// `frames` decoded several at once, `batch` in each call, up to the first error.
fn ahead(frames: &[CodedFrame], threads: usize, batch: usize) -> Decoded {
    let mut decoder = Decoder::new().with_threads(threads);
    let mut shown = Vec::new();
    for frames in frames.chunks(batch) {
        if decoder
            .decode_ahead(frames, |picture| shown.extend(picture))
            .is_err()
        {
            return (shown, true);
        }
    }
    (shown, false)
}

/// Damaged streams give the same pictures and an error at the same frame in both ways, and the
/// decoder goes on in the same way after it.
#[test]
fn damaged_streams_decode_the_same_ahead() {
    let mut errors = 0;
    for name in SEQUENCES {
        let (data, _) = read(name);
        for round in 0..24usize {
            let mut data = data.clone();
            // Past the headers of the first frame, which would refuse the whole stream.
            let at = data.len() / 8 + data.len() * 7 / 8 * round / 24;
            if round % 2 == 0 {
                data[at] ^= 1 << (round / 2 % 8);
            } else {
                data[at..][..8].fill(0xff);
            }
            let Ok(frames) = heifer_av1_dec::frames(&data, &[]) else {
                continue;
            };
            let want = in_order(&frames);
            errors += usize::from(want.1);
            for threads in [2, 6] {
                let got = ahead(&frames, threads, frames.len());
                let case = format!("{name}, round {round}, {threads} threads");
                same(&case, &got, &want);
            }
            // After the error, the later frames find the same references.
            let (mut a, mut b) = (Decoder::new(), Decoder::new().with_threads(4));
            for frames in frames.chunks(3) {
                let mut want = Vec::new();
                let error = frames
                    .iter()
                    .any(|f| a.decode_native(f).map(|p| want.extend(p)).is_err());
                let mut got = Vec::new();
                let result = b.decode_ahead(frames, |picture| got.extend(picture));
                let case = format!("{name}, round {round}, after an error");
                same(&case, &(got, result.is_err()), &(want, error));
            }
        }
    }
    assert!(errors > 0, "no damage was found");
}

/// Compares `picture` with aomdec's samples at `offset` of `expected`, and moves past them.
fn compare(name: &str, picture: &Picture, expected: &[u8], offset: &mut usize) {
    for (p, plane) in picture.planes.iter().enumerate() {
        let sx = if p == 0 {
            0
        } else {
            u32::from(picture.subsampling_x)
        };
        let width = ((picture.width + sx) >> sx) as usize;
        // aomdec writes 8-bit samples as bytes, deeper ones as 16-bit little endian.
        let offset_now = *offset;
        let reference: Vec<u16> = if picture.bit_depth == 8 {
            expected[offset_now..offset_now + plane.len()]
                .iter()
                .map(|&b| u16::from(b))
                .collect()
        } else {
            expected[offset_now..offset_now + 2 * plane.len()]
                .chunks(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect()
        };
        *offset += if picture.bit_depth == 8 {
            plane.len()
        } else {
            2 * plane.len()
        };
        if let Some(i) = plane.iter().zip(&reference).position(|(a, b)| a != b) {
            panic!(
                "{name}: plane {p} differs first at ({}, {}): {} instead of {}",
                i % width,
                i / width,
                plane[i],
                reference[i]
            );
        }
    }
}

#[test]
fn basic_q30() {
    check("basic_q30");
}

#[test]
fn directional() {
    check("directional");
}

#[test]
fn smooth_paeth() {
    check("smooth_paeth");
}

#[test]
fn cfl() {
    check("cfl");
}

#[test]
fn filter_intra() {
    check("filter_intra");
}

#[test]
fn tx_types() {
    check("tx_types");
}

#[test]
fn rect() {
    check("rect");
}

#[test]
fn segmentation() {
    check("segmentation");
}

#[test]
fn lossless() {
    check("lossless");
}

#[test]
fn all_tools() {
    check("all_tools");
}

#[test]
fn tiles_sb128() {
    check("tiles_sb128");
}

#[test]
fn big_blocks() {
    check("big_blocks");
}

#[test]
fn palette() {
    check("palette");
}

#[test]
fn delta_q() {
    check("delta_q");
}

#[test]
fn monochrome() {
    check("monochrome");
}

#[test]
fn yuv444() {
    check("yuv444");
}

#[test]
fn yuv422() {
    check("yuv422");
}

#[test]
fn bit_depth_10() {
    check("bit_depth_10");
}

#[test]
fn deblock() {
    check("deblock");
}

#[test]
fn deblock_sharpness() {
    check("deblock_sharpness");
}

#[test]
fn deblock_tools() {
    check("deblock_tools");
}

#[test]
fn delta_lf() {
    check("delta_lf");
}

#[test]
fn cdef() {
    check("cdef");
}

#[test]
fn cdef_sb128() {
    check("cdef_sb128");
}

#[test]
fn restoration() {
    check("restoration");
}

#[test]
fn restoration_large() {
    check("restoration_large");
}

#[test]
fn filters() {
    check("filters");
}

#[test]
fn filters_tiles() {
    check("filters_tiles");
}

#[test]
fn tiles_many() {
    check("tiles_many");
}

#[test]
fn filters_segmentation() {
    check("filters_segmentation");
}

#[test]
fn filters_monochrome() {
    check("filters_monochrome");
}

#[test]
fn filters_yuv444() {
    check("filters_yuv444");
}

#[test]
fn filters_yuv422() {
    check("filters_yuv422");
}

#[test]
fn filters_10() {
    check("filters_10");
}

#[test]
fn filters_12() {
    check("filters_12");
}

#[test]
fn intrabc() {
    check("intrabc");
}

#[test]
fn intrabc_tiled() {
    check("intrabc_tiled");
}

#[test]
fn intrabc_yuv444() {
    check("intrabc_yuv444");
}

#[test]
fn intrabc_yuv422() {
    check("intrabc_yuv422");
}

#[test]
fn intrabc_monochrome() {
    check("intrabc_monochrome");
}

#[test]
fn intrabc_10() {
    check("intrabc_10");
}

#[test]
fn intrabc_12() {
    check("intrabc_12");
}

#[test]
fn intrabc_sb128() {
    check("intrabc_sb128");
}

#[test]
fn intrabc_tile_columns() {
    check("intrabc_tile_columns");
}

#[test]
fn intrabc_lossless() {
    check("intrabc_lossless");
}

#[test]
fn intrabc_noise() {
    check("intrabc_noise");
}

#[test]
fn intra_block_copy_from_what_is_not_decoded() {
    // A damaged block vector: the samples would be those of an earlier picture.
    let (mut data, _) = read("intrabc_noise");
    data[440] ^= 1;
    let mut decoder = Decoder::new();
    let result = frames(&data, &[])
        .unwrap()
        .iter()
        .try_for_each(|frame| decoder.decode(frame).map(drop));
    let error = Error::Invalid("intra block copy from what is not decoded");
    assert_eq!(result, Err(error));
}

#[test]
fn inter() {
    check_sequence("inter");
}

#[test]
fn inter_no_lag() {
    check_sequence("inter_no_lag");
}

#[test]
fn inter_obmc() {
    check_sequence("inter_obmc");
}

#[test]
fn inter_wedge() {
    check_sequence("inter_wedge");
}

#[test]
fn inter_segmentation() {
    check_sequence("inter_segmentation");
}

/// Inter frames in 2×2 tiles, with segmentation predicted from the previous frame: on many
/// threads, what each tile leaves for the loop filters and the next frame goes through the merge.
#[test]
fn inter_tiles() {
    check_sequence("inter_tiles");
}

/// The same with delta loop filter levels.
#[test]
fn inter_tiles_delta_lf() {
    check_sequence("inter_tiles_delta_lf");
}

/// One tile large enough for several threads to make its predictions while it is read.
#[test]
fn inter_threads() {
    check_sequence("inter_threads");
}

#[test]
fn inter_resize() {
    check_sequence("inter_resize");
}

#[test]
fn inter_10() {
    check_sequence("inter_10");
}

#[test]
fn inter_yuv444() {
    check_sequence("inter_yuv444");
}

#[test]
fn grain_restricted() {
    check("grain_restricted");
}

#[test]
fn grain_shift_10() {
    check("grain_shift_10");
}

#[test]
fn grain_shift_yuv444() {
    check("grain_shift_yuv444");
}

#[test]
fn grain_chroma_from_luma() {
    check("grain_chroma_from_luma");
}

#[test]
fn grain_monochrome() {
    check("grain_monochrome");
}

#[test]
fn grain_yuv422() {
    check("grain_yuv422");
}

#[test]
fn grain_12() {
    check("grain_12");
}

#[test]
fn grain_lag0() {
    check("grain_lag0");
}

#[test]
fn grain_lag1_yuv444() {
    check("grain_lag1_yuv444");
}

#[test]
fn grain_inter() {
    check_sequence("grain_inter");
}

#[test]
fn qm() {
    check("qm");
}

#[test]
fn qm_tx_types() {
    check("qm_tx_types");
}

#[test]
fn qm_all_tools() {
    check("qm_all_tools");
}

#[test]
fn qm_segmentation() {
    check("qm_segmentation");
}

#[test]
fn qm_monochrome() {
    check("qm_monochrome");
}

#[test]
fn qm_yuv444() {
    check("qm_yuv444");
}

#[test]
fn qm_plane_levels() {
    check("qm_plane_levels");
}

#[test]
fn qm_flat_luma() {
    check("qm_flat_luma");
}

#[test]
fn qm_lossless() {
    check("qm_lossless");
}

#[test]
fn qm_10() {
    check("qm_10");
}

#[test]
fn qm_inter() {
    check_sequence("qm_inter");
}

/// Found by review: an inter frame under a new sequence header predicted from pictures decoded
/// under the old one, read their smaller chroma planes out of bounds. A new sequence header
/// empties the reference slots, so the frame is rejected.
#[test]
fn new_sequence_header_drops_references() {
    let (data, _) = read("inter");
    let (data_444, _) = read("inter_yuv444");
    let frames = heifer_av1_dec::frames(&data, &[]).unwrap();
    let sequence_444 = heifer_av1_dec::frames(&data_444, &[]).unwrap()[0]
        .sequence
        .clone();
    assert_ne!(frames[0].sequence, sequence_444);
    let mut decoder = heifer_av1_dec::Decoder::new();
    decoder.decode(&frames[0]).unwrap();
    let mut inter = frames[1].clone();
    assert!(!inter.header.is_intra());
    inter.sequence = sequence_444;
    assert!(decoder.decode(&inter).is_err());
}
