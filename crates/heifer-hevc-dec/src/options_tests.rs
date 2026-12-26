//! What the options and the state of the decoders change: checked hashes, size limit,
//! cancellation, reset, damaged data.

use crate::Error;
use crate::decoder::{
    DecodeOptions, DecodeWorkspace, HashCheck, decode_picture_checked, decode_picture_view_into,
    decode_units_with_sets_view_into, parse_base_parameter_sets,
};
use crate::nal::{access_units, split_annex_b};
use crate::sei::PictureHash;
use crate::sequence::SequenceDecoder;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// 24 pictures of 8 bits without a conformance window: see `display_order.rs`.
const STREAM: &[u8] = include_bytes!("../tests/data/bframes.hevc");

/// The first picture by each of the three ways to decode it.
fn decode_all(stream: &[u8], options: DecodeOptions) -> [Result<HashCheck, Error>; 3] {
    let mut workspace = DecodeWorkspace::default();
    let mut sequence = SequenceDecoder::new(options);
    [
        decode_picture_checked(stream, options).map(|(_, check)| check),
        decode_picture_view_into(stream, options, &mut workspace).map(|(_, check)| check),
        sequence.decode(stream).map(|_| sequence.last_hash_check()),
    ]
}

fn all(result: Result<HashCheck, Error>) -> [Result<HashCheck, Error>; 3] {
    std::array::from_fn(|_| result.clone())
}

/// A suffix SEI NAL unit with `hash`.
fn hash_message(hash: &PictureHash) -> Vec<u8> {
    let (kind, bytes): (u8, Vec<u8>) = match hash {
        PictureHash::Md5(v) => (0, v.concat()),
        PictureHash::Crc(v) => (1, v.iter().flat_map(|h| h.to_be_bytes()).collect()),
        PictureHash::Checksum(v) => (2, v.iter().flat_map(|h| h.to_be_bytes()).collect()),
    };
    let mut nal = vec![0, 0, 1, 40 << 1, 1, 132, 1 + bytes.len() as u8, kind];
    for b in bytes.into_iter().chain([0x80]) {
        if nal.ends_with(&[0, 0]) && b <= 3 {
            nal.push(3);
        }
        nal.push(b);
    }
    nal
}

#[test]
fn hashes_are_checked_when_asked() {
    let picture = access_units(STREAM)[0];
    let (frame, _) = decode_picture_checked(picture, DecodeOptions::new()).unwrap();
    let checked = DecodeOptions::new().with_verify_hash(true);
    let unchecked = DecodeOptions::new().with_verify_hash(false);
    assert_eq!(decode_all(picture, checked), all(Ok(HashCheck::NotChecked)));
    for (kind, empty) in [
        ("MD5", PictureHash::Md5(vec![[0; 16]; 3])),
        ("CRC", PictureHash::Crc(vec![0; 3])),
        ("checksum", PictureHash::Checksum(vec![0; 3])),
    ] {
        let good = [picture, &hash_message(&empty.compute_like(&frame))].concat();
        let wrong = [picture, &hash_message(&empty)].concat();
        assert_eq!(
            decode_all(&good, checked),
            all(Ok(HashCheck::Verified(kind)))
        );
        assert_eq!(
            decode_all(&wrong, checked),
            all(Err(Error::HashMismatch(kind)))
        );
        assert_eq!(
            decode_all(&wrong, unchecked),
            all(Ok(HashCheck::NotChecked))
        );
        // The hash is that of the filtered picture.
        let unfiltered = checked.with_skip_loop_filters(true);
        assert_eq!(
            decode_all(&wrong, unfiltered),
            all(Ok(HashCheck::NotChecked))
        );
    }
}

#[test]
fn pictures_are_decoded_up_to_the_size_limit() {
    let picture = access_units(STREAM)[0];
    let (frame, _) = decode_picture_checked(picture, DecodeOptions::new()).unwrap();
    let pixels = u64::from(frame.widths[0]) * u64::from(frame.heights[0]);
    let limit = |max| decode_all(picture, DecodeOptions::new().with_max_pixels(max));
    assert_eq!(limit(pixels), all(Ok(HashCheck::NotChecked)));
    let error = Error::Unimplemented("picture larger than the configured size limit");
    assert_eq!(limit(pixels - 1), all(Err(error)));
}

#[test]
fn a_raised_flag_stops_the_decoding() {
    let picture = access_units(STREAM)[0];
    let options = DecodeOptions::new();
    let flag = Arc::new(AtomicBool::new(true));
    let mut workspace = DecodeWorkspace::default();
    workspace.set_cancel(flag.clone());
    let mut sequence = SequenceDecoder::new(options);
    sequence.set_cancel(flag.clone());
    let view = decode_picture_view_into(picture, options, &mut workspace);
    assert_eq!(view.map(|_| ()), Err(Error::Cancelled));
    assert_eq!(sequence.decode(picture), Err(Error::Cancelled));
    let sets = sequence.add_parameter_sets(picture);
    assert_eq!(sets, Err(Error::Cancelled));

    // Raised once the units are read, with the parameter sets known before.
    let units: Vec<_> = split_annex_b(picture).map(<[u8]>::to_vec).collect();
    let sets = parse_base_parameter_sets(&units).unwrap();
    flag.store(false, Ordering::Relaxed);
    let slices = units.iter().filter(|nal| nal[0] >> 1 < 32);
    let slices = slices.map(Vec::as_slice).chain(std::iter::from_fn(|| {
        flag.store(true, Ordering::Relaxed);
        None
    }));
    let view = decode_units_with_sets_view_into(&sets, slices, options, &mut workspace);
    assert_eq!(view.map(|_| ()), Err(Error::Cancelled));

    flag.store(false, Ordering::Relaxed);
    assert!(decode_picture_view_into(picture, options, &mut workspace).is_ok());
    assert!(sequence.decode(picture).is_ok());
}

#[test]
fn a_reset_decoder_needs_a_random_access_point() {
    let units = access_units(STREAM);
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    let first = decoder.decode(units[0]).unwrap();
    decoder.decode(units[1]).unwrap();
    decoder.reset();
    assert!(matches!(decoder.decode(units[1]), Err(Error::Invalid(_))));
    // The parameter sets are kept: the slices are enough.
    let slices = split_annex_b(units[0]).filter(|nal| nal[0] >> 1 < 32);
    let slices: Vec<u8> = slices.flat_map(|nal| [&[0, 0, 1], nal].concat()).collect();
    assert_eq!(decoder.decode(&slices).unwrap(), first);

    // Another decoder gets them apart, as from an `hvcC` box.
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    assert!(decoder.decode(&slices).is_err());
    decoder.add_parameter_sets(units[0]).unwrap();
    assert_eq!(decoder.decode(&slices).unwrap(), first);
    assert!(!decoder.field_seq() && !decoder.frame_field_info_present());
}

#[test]
fn a_picture_cut_short_is_an_error() {
    let picture = access_units(STREAM)[0];
    let size = split_annex_b(picture).last().unwrap().len();
    for threads in [1, 4] {
        let options = DecodeOptions::new().with_max_threads(threads);
        for left in [8, size / 2, size - 12] {
            let cut = &picture[..picture.len() - (size - left)];
            for result in decode_all(cut, options) {
                assert!(result.is_err(), "{left} of {size} bytes, {threads} threads");
            }
        }
    }
}

#[test]
fn errors_say_what_is_wrong() {
    for (error, text) in [
        (Error::UnexpectedEof, "unexpected end of bitstream"),
        (Error::Invalid("tile"), "invalid bitstream: tile"),
        (Error::Unimplemented("3D-HEVC"), "not implemented: 3D-HEVC"),
        (Error::Cancelled, "decoding cancelled"),
        (
            Error::HashMismatch("MD5"),
            "decoded picture does not match its MD5 hash",
        ),
    ] {
        assert_eq!(error.to_string(), text);
    }
}
