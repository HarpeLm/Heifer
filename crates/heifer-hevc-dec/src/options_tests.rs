//! What the options and the state of the decoders change: checked hashes, size limit,
//! cancellation, reset, damaged data.

use crate::Error;
use crate::bitreader::BitReader;
use crate::decoder::{
    DecodeOptions, DecodeWorkspace, HashCheck, decode_picture_checked, decode_picture_view_into,
    decode_units_by_rows, decode_units_view_into, decode_units_with_sets_view_into,
    parse_base_parameter_sets,
};
use crate::nal::{NalUnit, access_units, split_annex_b};
use crate::recon::{DecodedFrameView, Frame};
use crate::sei::PictureHash;
use crate::sequence::SequenceDecoder;
use crate::slice::SliceHeader;
use crate::testutil::BitWriter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// 24 pictures of 8 bits without a conformance window: see `display_order.rs`.
const STREAM: &[u8] = include_bytes!("../tests/data/bframes.hevc");

/// The first picture by each of the four ways to decode it.
fn decode_all(stream: &[u8], options: DecodeOptions) -> [Result<HashCheck, Error>; 4] {
    let mut workspace = DecodeWorkspace::default();
    let mut sequence = SequenceDecoder::new(options);
    let mut layers = SequenceDecoder::new(options);
    [
        decode_picture_checked(stream, options).map(|(_, check)| check),
        decode_picture_view_into(stream, options, &mut workspace).map(|(_, check)| check),
        sequence.decode(stream).map(|_| sequence.last_hash_check()),
        layers
            .decode_layers(stream)
            .map(|_| layers.last_hash_check()),
    ]
}

fn all(result: Result<HashCheck, Error>) -> [Result<HashCheck, Error>; 4] {
    std::array::from_fn(|_| result.clone())
}

/// A suffix SEI NAL unit with `hash`.
fn hash_message(hash: &PictureHash) -> Vec<u8> {
    let (kind, bytes): (u8, Vec<u8>) = match hash {
        PictureHash::Md5(v) => (0, v.concat()),
        PictureHash::Crc(v) => (1, v.iter().flat_map(|h| h.to_be_bytes()).collect()),
        PictureHash::Checksum(v) => (2, v.iter().flat_map(|h| h.to_be_bytes()).collect()),
    };
    let start = [132, 1 + bytes.len() as u8, kind];
    unit(40, start.into_iter().chain(bytes).chain([0x80]))
}

/// A NAL unit of the base layer, after a start code.
fn unit(unit_type: u8, rbsp: impl IntoIterator<Item = u8>) -> Vec<u8> {
    let mut nal = vec![0, 0, 1, unit_type << 1, 1];
    for b in rbsp {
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
fn units_and_a_stream_give_the_same_picture() {
    let picture = access_units(STREAM)[0];
    let units: Vec<_> = split_annex_b(picture).collect();
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    let expected = decoder.decode(picture).unwrap();
    assert_eq!(decoder.decode_units(None, units).unwrap(), expected);
}

/// The samples of `rows` rows of a view, from the top, without those that the window leaves out.
fn shown(view: &DecodedFrameView<'_>, rows: u32) -> [Vec<u16>; 3] {
    fn part<T: Copy + Into<u16>>(plane: &[T], stride: u32, at: [u32; 4]) -> Vec<u16> {
        let [x, y, width, rows] = at.map(|v| v as usize);
        let lines = plane.chunks_exact((stride as usize).max(1)).skip(y);
        let lines = lines.take(rows).map(|line| &line[x..x + width]);
        lines.flatten().map(|&sample| sample.into()).collect()
    }
    let crop = view.crop();
    std::array::from_fn(|c| {
        // Nothing may be left for the last call.
        let rows = rows * crop.heights[c] / crop.heights[0].max(1);
        let at = [crop.x[c], crop.y[c], crop.widths[c], rows];
        match view {
            DecodedFrameView::U8(frame, _) => part(&frame.planes[c], frame.widths[c], at),
            DecodedFrameView::U16(frame, _) => part(&frame.planes[c], frame.widths[c], at),
        }
    })
}

/// Decodes by rows: the samples of all of them, and how many times some were given.
fn by_rows(
    stream: &[u8],
    options: DecodeOptions,
    workspace: &mut DecodeWorkspace,
) -> Result<([Vec<u16>; 3], usize), Error> {
    let (mut planes, mut calls): ([Vec<u16>; 3], _) = Default::default();
    let mut take = |view: &DecodedFrameView<'_>, rows: u32| {
        assert!(rows <= view.height());
        for (plane, more) in planes.iter_mut().zip(shown(view, rows)) {
            plane.extend(more);
        }
        calls += 1;
        true
    };
    decode_units_by_rows(None, split_annex_b(stream), options, workspace, &mut take)?;
    Ok((planes, calls))
}

/// The random pictures of `generated.rs`, of all formats and depths, given by rows or whole.
#[test]
fn rows_given_early_are_those_of_the_picture() {
    let mut rest: &[u8] = include_bytes!("../tests/data/generated.bin");
    let mut early = [0; 4];
    // Used again: what a picture leaves there does not show in the next.
    let mut workspace = DecodeWorkspace::default();
    while let Some((length, tail)) = rest.split_first_chunk() {
        let (stream, tail) = tail[8..].split_at(u32::from_be_bytes(*length) as usize);
        rest = tail;
        let picture = access_units(stream)[0];
        for threads in [1, 4] {
            let options = DecodeOptions::new().with_max_threads(threads);
            let mut whole = DecodeWorkspace::default();
            let units = split_annex_b(picture);
            let (view, _) = decode_units_view_into(units, options, &mut whole).unwrap();
            let (planes, calls) = by_rows(picture, options, &mut workspace).unwrap();
            assert_eq!(planes, shown(&view, view.height()));
            early[usize::from(view.chroma_format())] += usize::from(calls > 1);
        }
        // Damaged data ends in the same way.
        for at in (0..picture.len()).step_by(picture.len() / 5 + 1) {
            let mut damaged = picture.to_vec();
            damaged[at] ^= 0x24;
            let options = DecodeOptions::new().with_max_threads(1);
            let mut whole = DecodeWorkspace::default();
            let expected = decode_units_view_into(split_annex_b(&damaged), options, &mut whole)
                .map(|(view, _)| shown(&view, view.height()));
            let rows = by_rows(&damaged, options, &mut workspace).map(|(planes, _)| planes);
            assert!(rows == expected, "byte {at}");
        }
    }
    assert!(early.iter().all(|&count| count > 3), "{early:?}");
}

/// The first picture of `wavefront.hevc`, 1024×512 in 4:2:0, with a conformance window: its offsets
/// count for two luma samples.
#[test]
fn rows_given_early_stay_in_the_window() {
    let mut data = Vec::new();
    for nal in split_annex_b(access_units(include_bytes!("../tests/data/wavefront.hevc"))[0]) {
        if nal[0] >> 1 != 33 {
            data.extend([0, 0, 1]);
            data.extend(nal);
            continue;
        }
        let nal = NalUnit::parse(nal).unwrap();
        let mut old = BitReader::new(&nal.rbsp);
        let mut new = BitWriter::default();
        for _ in 0..13 {
            new.bits(old.bits(8).unwrap(), 8); // Up to profile_tier_level(), one sub-layer.
        }
        for _ in 0..4 {
            new.ue(old.ue().unwrap()); // ID, chroma format, width, height
        }
        assert!(!old.flag().unwrap());
        new.bit(true).ue(3).ue(5).ue(21).ue(9);
        while old.more_rbsp_data() {
            new.bit(old.flag().unwrap());
        }
        data.extend(unit(33, new.finish()));
    }
    let options = DecodeOptions::new().with_max_threads(1);
    let mut whole = DecodeWorkspace::default();
    let (view, _) = decode_units_view_into(split_annex_b(&data), options, &mut whole).unwrap();
    assert_eq!((view.width(), view.height()), (1024 - 16, 512 - 60));
    assert_eq!(view.crop().y, [42, 21, 21]);
    let (planes, calls) = by_rows(&data, options, &mut DecodeWorkspace::default()).unwrap();
    assert!(calls > 3 && planes == shown(&view, view.height()));
}

#[test]
fn refused_rows_stop_the_decoding() {
    let picture = access_units(STREAM)[0];
    for refused in [1, 2] {
        let mut calls = 0;
        let result = decode_units_by_rows(
            None,
            split_annex_b(picture),
            DecodeOptions::new().with_max_threads(1),
            &mut DecodeWorkspace::default(),
            &mut |_, _| {
                calls += 1;
                calls < refused
            },
        );
        assert_eq!((result, calls), (Err(Error::Cancelled), refused));
    }
}

/// The parameter sets of `STREAM`, then its first slice, an IDR one, as a NAL unit of another type.
fn first_slice_as(unit_type: u8) -> [Vec<u8>; 2] {
    let picture = access_units(STREAM)[0];
    let (slice, sets): (Vec<_>, Vec<_>) = split_annex_b(picture).partition(|nal| nal[0] >> 1 < 32);
    let slice = NalUnit::parse(slice[0]).unwrap();
    let owned: Vec<_> = sets.iter().map(|nal| nal.to_vec()).collect();
    let parsed = parse_base_parameter_sets(&owned).unwrap();
    let (_, sps) = parsed.get(0).unwrap();
    let header = SliceHeader::parse(&slice.rbsp, &slice.header, &parsed, None).unwrap();

    // The fields that an IDR picture does not have go after the first six bits, less the second
    // one.
    let mut old = BitReader::new(&slice.rbsp[..header.header_size]);
    assert_eq!(old.bits(6), Ok(0b101011));
    let mut new = BitWriter::default();
    let irap = unit_type >= 16;
    new.bit(true);
    if irap {
        new.bit(false);
    }
    new.bits(0b1011, 4);
    new.bits(0, sps.log2_max_pic_order_cnt_lsb.into())
        .bit(false);
    if !sps.st_rps.is_empty() {
        new.bit(false);
    }
    new.ue(0).ue(0); // no reference picture
    if sps.long_term_ref_pics_present_flag {
        new.ue(0);
    }
    if sps.sps_temporal_mvp_enabled_flag {
        new.bit(false);
    }
    while old.more_rbsp_data() {
        new.bit(old.flag().unwrap());
    }
    let data = slice.rbsp[header.header_size..].iter().copied();
    let slice = unit(unit_type, new.finish().into_iter().chain(data));
    let sets = sets.iter().flat_map(|set| [&[0, 0, 1], *set].concat());
    [sets.collect(), slice]
}

/// Some files start with an intra picture that is not marked as a random access point.
#[test]
fn a_sequence_may_start_with_any_intra_picture() {
    let expected = SequenceDecoder::new(DecodeOptions::new())
        .decode(access_units(STREAM)[0])
        .unwrap();
    let [sets, trailing] = first_slice_as(1);
    let new_decoder = || {
        let mut decoder = SequenceDecoder::new(DecodeOptions::new());
        decoder.add_parameter_sets(&sets).unwrap();
        decoder
    };
    let frame = new_decoder().decode(&trailing).unwrap();
    assert_eq!(frame.planes, expected.planes);
    let views = new_decoder().decode_layers(&trailing).unwrap();
    assert_eq!(views[0].frame.planes, expected.planes);

    // An inter picture cannot start a sequence.
    let inter = access_units(STREAM)[1];
    assert!(new_decoder().decode(inter).is_err());
    assert!(new_decoder().decode_layers(inter).is_err());
}

/// The display index of the pictures that come out after each one of `STREAM`, whose NAL units go
/// through `change`. The pictures get lighter from one to the next.
fn shown_after_each(change: impl Fn(usize, &[u8]) -> Vec<u8>) -> Vec<Vec<usize>> {
    let light = |frame: &Frame| frame.planes[0].iter().map(|&v| u64::from(v)).sum::<u64>();
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    let units = access_units(STREAM);
    let decoded = units.iter().map(|unit| decoder.decode(unit).unwrap());
    let mut lights: Vec<_> = decoded.map(|frame| light(&frame)).collect();
    lights.sort_unstable();
    decoder.reset();
    let mut layers = SequenceDecoder::new(DecodeOptions::new());
    let mut shown = Vec::new();
    for (i, picture) in units.into_iter().enumerate() {
        let nals = split_annex_b(picture).flat_map(|nal| change(i, nal));
        let nals: Vec<_> = nals.collect();
        let frames = decoder.decode_in_display_order(&nals).unwrap();
        // The function for several layers gives the same pictures of a stream with only one.
        let views = layers.decode_layers_in_display_order(&nals).unwrap();
        let views: Vec<_> = views.iter().flatten().map(|view| &view.frame).collect();
        assert_eq!(views, frames.iter().collect::<Vec<_>>());
        let index = |frame| lights.binary_search(&light(frame)).unwrap();
        shown.push(frames.iter().map(index).collect());
    }
    shown
}

/// `sps` with other values for its last sub-layer: pictures in the buffer, minus 1, pictures that
/// wait for output and `sps_max_latency_increase_plus1`.
fn with_ordering(sps: &[u8], values: [u32; 3]) -> Vec<u8> {
    let nal = NalUnit::parse(sps).unwrap();
    let mut old = BitReader::new(&nal.rbsp);
    let mut new = BitWriter::default();
    new.bits(old.bits(8).unwrap(), 8); // A single sub-layer.
    for _ in 0..12 {
        new.bits(old.bits(8).unwrap(), 8); // profile_tier_level()
    }
    for _ in 0..4 {
        new.ue(old.ue().unwrap()); // ID, chroma format, width, height
    }
    let window = old.flag().unwrap();
    new.bit(window);
    for _ in 0..if window { 7 } else { 3 } {
        new.ue(old.ue().unwrap()); // conformance window, bit depths, POC bits
    }
    new.bit(old.flag().unwrap());
    for value in values {
        old.ue().unwrap();
        new.ue(value);
    }
    while old.more_rbsp_data() {
        new.bit(old.flag().unwrap());
    }
    unit(33, new.finish())
}

/// §C.5.2.3: a picture leaves once `SpsMaxLatencyPictures` others came after it, with those that
/// go before it.
#[test]
fn a_picture_does_not_wait_longer_than_the_latency() {
    let shown = |latency_plus1| {
        shown_after_each(|_, nal| match nal[0] >> 1 {
            33 => with_ordering(nal, [15, 4, latency_plus1]),
            _ => [&[0, 0, 1], nal].concat(),
        })
    };
    // Decoded as 0, 3, 2, 1, 7, 5, 4, 6, 9, 8, 10, 11, then a new sequence.
    let none = Vec::<usize>::new;
    let limited = shown(1);
    assert_eq!(limited[..4], [none(), none(), none(), none()]);
    assert_eq!(limited[4..8], [vec![0], vec![1, 2, 3], none(), none()]);
    assert_eq!(limited[8..12], [vec![4, 5, 6, 7], none(), none(), none()]);
    assert_eq!(limited[12], [8, 9, 10, 11]);
    let unlimited = shown(0);
    assert_eq!(unlimited[4..8], [vec![0], vec![1], vec![2], vec![3]]);
}

#[test]
fn a_new_sequence_may_drop_the_waiting_pictures() {
    let shown = shown_after_each(|i, nal| {
        let mut nal = [&[0, 0, 1], nal].concat();
        if i == 12 && nal[3] >> 1 < 32 {
            nal[5] |= 0x40; // no_output_of_prior_pics_flag
        }
        nal
    });
    let shown: Vec<_> = shown.concat();
    assert_eq!(shown[..12], [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 13]);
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

/// RASL pictures refer to pictures before their random access point: they are skipped when the
/// sequence starts there, and only then (§8.1.3).
#[test]
fn leading_pictures_are_skipped_at_the_start_only() {
    let [sets, cra] = first_slice_as(21);
    let trailing = &first_slice_as(1)[1];
    for rasl in [8, 9] {
        // The second picture only needs an intra one with the POC of the first.
        let mut leading = access_units(STREAM)[1].to_vec();
        let header = leading.windows(3).position(|w| w == [0, 0, 1]).unwrap() + 3;
        leading[header] = rasl << 1;
        let idr = access_units(STREAM)[0];
        for (pictures, decoded) in [
            (vec![&cra[..], &leading], vec![true, false]),
            (vec![idr, &leading], vec![true, false]),
            (vec![idr, &cra, &leading], vec![true, true, true]),
            (vec![idr, &cra, trailing, &leading], vec![true; 4]),
        ] {
            let mut decoder = SequenceDecoder::new(DecodeOptions::new());
            let mut layers = SequenceDecoder::new(DecodeOptions::new());
            decoder.add_parameter_sets(&sets).unwrap();
            layers.add_parameter_sets(&sets).unwrap();
            for (picture, decoded) in pictures.into_iter().zip(decoded) {
                let frame = decoder.decode_or_skip(picture).unwrap();
                assert_eq!(frame.is_some(), decoded, "type {rasl}");
                let views = layers.decode_layers(picture).unwrap();
                assert_eq!(views.first().map(|view| &view.frame), frame.as_ref());
            }
        }
    }
}
