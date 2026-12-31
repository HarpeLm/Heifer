//! Pictures decoded ahead are those decoded one by one, whatever the stream and the threads.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::decoder::DecodedFrameView;
use crate::nal::access_units;
use crate::{DecodeOptions, Error, Frame, SequenceDecoder};

/// What decoding each access unit returns, and what the decoder then tells of it. `ahead` pictures
/// at most are decoded ahead: tells how many were.
fn decode(units: &[&[u8]], options: DecodeOptions, ahead: usize) -> (Vec<String>, usize) {
    let mut decoder = SequenceDecoder::new(options);
    let mut taken = 0;
    let results = units.iter().enumerate().map(|(at, unit)| {
        while decoder.pictures_ahead() < ahead
            && let Some(next) = units.get(at + decoder.pictures_ahead())
            && decoder.decode_ahead(next)
        {
            taken += 1;
        }
        let frame = decoder.decode_or_skip(unit);
        let told = (
            decoder.last_hash_check(),
            decoder.last_pic_timing(),
            decoder.timing_info(),
        );
        format!("{frame:?} {told:?}")
    });
    (results.collect(), taken)
}

/// Checks a stream with several numbers of threads and of pictures ahead, and returns the most that
/// were.
fn check(units: &[&[u8]], options: DecodeOptions) -> usize {
    let (expected, _) = decode(units, options, 0);
    let mut most = 0;
    for (threads, ahead) in [(2, 9), (3, 2), (4, 9), (10, 32)] {
        let (found, taken) = decode(units, options.with_max_threads(threads), ahead);
        for (at, (found, expected)) in found.iter().zip(&expected).enumerate() {
            assert!(found == expected, "picture {at}, {threads} threads");
        }
        most = most.max(taken);
    }
    most
}

const HASHED: DecodeOptions = DecodeOptions::new().with_verify_hash(true);

#[test]
fn pictures_are_the_same_ahead() {
    for data in [
        &include_bytes!("../tests/data/wavefront.hevc")[..],
        include_bytes!("../tests/data/bframes.hevc"),
        include_bytes!("../tests/data/small-dpb.hevc"),
    ] {
        let units = access_units(data);
        assert!(units.len() > 1);
        assert_eq!(check(&units, HASHED), units.len());
        check(&units, HASHED.with_skip_loop_filters(true));
    }
}

/// The random streams of `tests/generated.rs`: tiles, slices, long-term pictures, and other sizes
/// and formats from one to the next.
#[test]
fn generated_streams_are_the_same_ahead() {
    let mut rest: &[u8] = include_bytes!("../tests/data/generated.bin");
    let (mut all, mut taken) = (Vec::new(), 0);
    while let Some((length, tail)) = rest.split_first_chunk() {
        let (stream, tail) = tail[8..].split_at(u32::from_be_bytes(*length) as usize);
        rest = tail;
        let units = access_units(stream);
        taken += check(&units, HASHED);
        all.extend(units);
    }
    assert!(taken > all.len() / 2, "{taken} of {}", all.len());
    // One after the other.
    check(&all, HASHED);
}

#[test]
fn damaged_streams_end_the_same_way_ahead() {
    for data in [
        &include_bytes!("../tests/data/wavefront.hevc")[..],
        include_bytes!("../tests/data/bframes.hevc"),
    ] {
        for at in (60..data.len()).step_by(97) {
            let mut damaged = data.to_vec();
            damaged[at] ^= 0x55;
            let units = access_units(&damaged);
            let (expected, _) = decode(&units, HASHED, 0);
            let (found, _) = decode(&units, HASHED.with_max_threads(4), 9);
            assert!(found == expected, "byte {at}");
        }
    }
}

/// Another stream than the one expected forgets the pictures ahead, as do the calls that change what
/// they were decoded from.
#[test]
fn pictures_ahead_may_be_forgotten() {
    let units = access_units(include_bytes!("../tests/data/bframes.hevc"));
    let mut expected = SequenceDecoder::new(HASHED);
    let expected: Vec<Frame> = units.iter().map(|u| expected.decode(u).unwrap()).collect();
    let start = || {
        let mut decoder = SequenceDecoder::new(HASHED.with_max_threads(3));
        assert!(units[..4].iter().all(|unit| decoder.decode_ahead(unit)));
        assert_eq!(decoder.pictures_ahead(), 4);
        assert_eq!(decoder.decode(units[0]).as_ref(), Ok(&expected[0]));
        assert_eq!(decoder.pictures_ahead(), 3);
        decoder
    };
    // The first one again, a random access point, then its next ones.
    let mut decoder = start();
    for (unit, expected) in units.iter().zip(&expected) {
        assert_eq!(decoder.decode(unit).as_ref(), Ok(expected));
        assert_eq!(decoder.pictures_ahead(), 0);
    }
    let mut decoder = start();
    decoder.reset();
    assert_eq!(decoder.pictures_ahead(), 0);
    assert!(decoder.decode(units[1]).is_err());
    let mut decoder = start();
    decoder.add_parameter_sets(units[0]).unwrap();
    assert_eq!(decoder.pictures_ahead(), 0);
    assert_eq!(decoder.decode(units[1]).as_ref(), Ok(&expected[1]));
    let mut decoder = start();
    let layers = decoder.decode_layers(units[1]).unwrap();
    assert_eq!((layers.len(), &layers[0].frame), (1, &expected[1]));
    assert_eq!(decoder.decode(units[2]).as_ref(), Ok(&expected[2]));
}

#[test]
fn one_thread_takes_no_picture_ahead() {
    let units = access_units(include_bytes!("../tests/data/bframes.hevc"));
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    assert!(!decoder.decode_ahead(units[0]));
}

/// A picture that cannot be read stops those after it until the next random access point.
#[test]
fn nothing_is_decoded_ahead_after_an_error() {
    let units = access_units(include_bytes!("../tests/data/wavefront.hevc"));
    let mut damaged = units[1].to_vec();
    let end = damaged.len() - 40;
    damaged[end] ^= 0x55;
    let mut decoder = SequenceDecoder::new(HASHED.with_max_threads(3));
    for unit in [units[0], &damaged, units[2]] {
        assert!(decoder.decode_ahead(unit));
    }
    assert!(decoder.decode(units[0]).is_ok());
    assert!(decoder.decode(&damaged).is_err());
    assert_eq!(decoder.pictures_ahead(), 0);
    assert!(!decoder.decode_ahead(units[2]));
    assert!(decoder.decode(units[0]).is_ok());
    assert!(decoder.decode_ahead(units[1]));
}

#[test]
fn pictures_ahead_are_cancelled() {
    let units = access_units(include_bytes!("../tests/data/wavefront.hevc"));
    let flag = Arc::new(AtomicBool::new(false));
    let mut decoder = SequenceDecoder::new(DecodeOptions::new().with_max_threads(4));
    decoder.set_cancel(Arc::clone(&flag));
    for unit in &units {
        assert!(decoder.decode_ahead(unit) || decoder.pictures_ahead() > 4);
    }
    assert!(decoder.decode(units[0]).is_ok());
    flag.store(true, Ordering::Relaxed);
    // Those that were over before the flag was raised may still be given.
    let ended = units[1..]
        .iter()
        .find_map(|unit| decoder.decode(unit).err());
    assert!(ended.is_none_or(|error| error == Error::Cancelled));
    assert_eq!(decoder.decode(units[0]), Err(Error::Cancelled));
}

#[test]
fn pictures_of_8_bits_come_in_8_bits() {
    let units = access_units(include_bytes!("../tests/data/bframes.hevc"));
    for threads in [1, 4] {
        let options = HASHED.with_max_threads(threads);
        let (mut native, mut wide) = (SequenceDecoder::new(options), SequenceDecoder::new(options));
        for unit in &units {
            native.decode_ahead(unit);
            let frame = native.decode_native_or_skip(unit).unwrap().unwrap();
            assert!(
                matches!(frame.view(), DecodedFrameView::U8(frame, _) if frame.bit_depth == [8; 2])
            );
            assert_eq!(frame.into_frame(), wide.decode(unit).unwrap());
        }
    }
}

/// The lines around each row, and the row below, are those of the whole picture.
#[test]
fn lines_are_lent_where_they_were_decoded() {
    let line = |view: &DecodedFrameView<'_>, c: usize, y: u32| -> Vec<u16> {
        fn cut<T: Copy + Into<u16>>(plane: &[T], stride: u32, x: u32, y: u32, w: u32) -> Vec<u16> {
            let line = &plane[(y * stride + x) as usize..][..w as usize];
            line.iter().map(|&v| v.into()).collect()
        }
        let crop = view.crop();
        let (x, y, w) = (crop.x[c], crop.y[c] + y, crop.widths[c]);
        match view {
            DecodedFrameView::U8(frame, _) => cut(&frame.planes[c], frame.widths[c], x, y, w),
            DecodedFrameView::U16(frame, _) => cut(&frame.planes[c], frame.widths[c], x, y, w),
        }
    };
    let mut rest: &[u8] = include_bytes!("../tests/data/generated.bin");
    let (mut lent, mut wide, mut cropped) = (0, 0, 0);
    while let Some((length, tail)) = rest.split_first_chunk() {
        let (stream, tail) = tail[8..].split_at(u32::from_be_bytes(*length) as usize);
        rest = tail;
        let mut decoder = SequenceDecoder::new(HASHED.with_max_threads(4));
        for unit in access_units(stream) {
            decoder.decode_ahead(unit);
            let Ok(Some(picture)) = decoder.decode_native_or_skip(unit) else {
                continue;
            };
            let (crop, whole) = (picture.crop(), picture.view());
            cropped += usize::from(crop.y[0] > 0);
            wide += usize::from(matches!(whole, DecodedFrameView::U16(..)));
            for row in 0..crop.heights[0] {
                let (view, first, end) = picture.view_at(row);
                assert!(first <= row && row < end);
                assert_eq!(view.height(), crop.heights[0] - first);
                lent += usize::from(first > 0);
                for c in (0..3).filter(|&c| crop.widths[c] > 0) {
                    let sub = crop.heights[0].div_ceil(crop.heights[c]);
                    assert_eq!(first % sub, 0);
                    for y in [row / sub, row / sub + 1] {
                        if y < crop.heights[c] {
                            assert_eq!(line(&view, c, y - first / sub), line(&whole, c, y));
                        }
                    }
                }
            }
        }
    }
    assert!(
        lent > 0 && wide > 0 && cropped > 0,
        "{lent} {wide} {cropped}"
    );
}
