//! Metadata: what the encoder writes comes back, in segments of the right form, and what other
//! programs write is read. Damaged metadata are left out, and never make a file unreadable.

mod libjpeg_support;

use std::slice;

use heifer_jpeg::{
    Density, DensityUnit, EncodeOptions, Error, Metadata, decode_samples, encode_samples,
    read_info, read_metadata,
};
use libjpeg_support::builder::{Picture, adobe, jfif, segment};
use libjpeg_support::{Content, Temp, cjpeg, has, picture, run, strict};

const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const EXTENSION: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const PHOTOSHOP: &[u8] = b"Photoshop 3.0\0";

/// The most data in a segment.
const MOST: usize = 65533;

/// A gray file of one block with these segments after `SOI`.
fn file(segments: &[Vec<u8>]) -> Vec<u8> {
    let mut picture = Picture::new((8, 8), &[(1, 1, 1)], |_, _, _| [0; 64]);
    picture.head = segments.concat();
    picture.file(&[&[0]])
}

fn read(segments: &[Vec<u8>]) -> Metadata {
    let file = file(segments);
    assert!(decode_samples(&file).is_ok());
    let metadata = read_metadata(&file).expect("the file is valid");
    let info = read_info(&file).expect("the file is valid");
    assert_eq!(info.orientation, metadata.orientation);
    metadata
}

/// Bytes that do not repeat soon.
fn bytes(count: usize) -> Vec<u8> {
    (0..count)
        .map(|index| ((index * index) >> 3) as u8 ^ index as u8)
        .collect()
}

/// A profile of RGB images, whose space is in its header, or of gray ones. The encoder refuses the
/// others.
fn profile(size: usize, space: &[u8; 4]) -> Vec<u8> {
    let mut profile = bytes(size);
    profile[16..20].copy_from_slice(space);
    profile
}

/// Printable characters; their MD5 is known for 100000 of them.
fn text(count: usize) -> Vec<u8> {
    (0..count)
        .map(|index| (((index * index) >> 3) % 95 + 32) as u8)
        .collect()
}

/// EXIF data with an orientation, in one byte order or the other.
fn exif(orientation: u16, big: bool) -> Vec<u8> {
    let short = |value: u16| {
        if big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        }
    };
    let long = |value: u32| {
        if big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        }
    };
    let mut out = if big { b"MM".to_vec() } else { b"II".to_vec() };
    out.extend(short(42));
    out.extend(long(8));
    out.extend(short(2));
    // The maker, then the orientation.
    for (tag, kind, count) in [(0x010F, 2, 4), (0x0112, 3, 1)] {
        out.extend(short(tag));
        out.extend(short(kind));
        out.extend(long(count));
        if kind == 2 {
            out.extend(b"abc\0");
        } else {
            out.extend(short(orientation));
            out.extend(short(0));
        }
    }
    out.extend(long(0));
    out
}

/// Encodes a picture with metadata, and checks the file.
fn write(metadata: Metadata) -> Result<Vec<u8>, Error> {
    let mut files = Vec::new();
    // A profile is for one kind of image.
    let gray = if metadata.icc.is_none() { 1 } else { 3 };
    for (channels, progressive) in [(3, false), (gray, true)] {
        let mut options = EncodeOptions::default();
        options.metadata = metadata.clone();
        options.progressive = progressive;
        let file = encode_samples(&picture(20, 12, channels, Content::Photo), &options)?;
        assert_eq!(strict::read(&file).map(|_| ()), Ok(()));
        assert!(decode_samples(&file).is_ok());
        files.push(file);
    }
    assert_eq!(read_metadata(&files[0]), read_metadata(&files[1]));
    Ok(files.swap_remove(0))
}

#[test]
fn icc_round_trip() {
    // One segment has 14 bytes of its own before the profile.
    let part = MOST - 14;
    for size in [129, 500, part - 1, part, part + 1, 2 * part, 3 * part + 7] {
        let mut metadata = Metadata::default();
        metadata.icc = Some(profile(size, b"RGB "));
        let file = write(metadata.clone()).unwrap();
        assert!(
            read_metadata(&file).unwrap().icc == metadata.icc,
            "{size} bytes"
        );
        if has("djpeg") {
            let out = Temp::new(b"");
            run("djpeg", &["-strict", "-icc", out.path()], &file).unwrap();
            let profile = std::fs::read(&out.0).unwrap();
            assert!(Some(profile) == metadata.icc, "{size} bytes in djpeg");
        }
    }
    // 255 parts at most.
    let mut metadata = Metadata::default();
    metadata.icc = Some(profile(255 * part, b"RGB "));
    let file = write(metadata.clone()).unwrap();
    assert!(read_metadata(&file).unwrap().icc == metadata.icc);
    metadata.icc = Some(profile(255 * part + 1, b"RGB "));
    let result = write(metadata).map(|_| ());
    assert!(matches!(result, Err(Error::InvalidInput(_))), "{result:?}");
}

/// A decoder that applies the profile needs one with as many channels as the image.
#[test]
fn icc_of_another_kind_of_image() {
    for (channels, space, expected) in [
        (3, b"RGB ", true),
        (1, b"GRAY", true),
        (3, b"GRAY", false),
        (1, b"RGB ", false),
        (3, b"CMYK", false),
    ] {
        let mut options = EncodeOptions::default();
        options.metadata.icc = Some(profile(200, space));
        let result = encode_samples(&picture(9, 9, channels, Content::Photo), &options);
        match result {
            Ok(file) if expected => assert_eq!(strict::read(&file).map(|_| ()), Ok(())),
            Err(Error::InvalidInput(_)) if !expected => {}
            other => panic!("{channels} channels: {:?}", other.map(|_| ())),
        }
    }
}

#[test]
fn icc_of_cjpeg() {
    if !has("cjpeg") {
        return;
    }
    for size in [300, 200_000] {
        let profile = Temp::new(&bytes(size));
        let source = picture(20, 12, 3, Content::Photo);
        let file = cjpeg(&["-icc", profile.path()], &source).unwrap();
        assert!(read_metadata(&file).unwrap().icc == Some(bytes(size)));
    }
}

fn icc_part(number: u8, count: u8, data: &[u8]) -> Vec<u8> {
    let head = [b"ICC_PROFILE\0".as_slice(), &[number, count]].concat();
    segment(0xE2, &[&head, data].concat())
}

#[test]
fn icc_parts() {
    let icc = |segments: &[Vec<u8>]| read(segments).icc;
    let [a, b, c] =
        [(1, b"one,"), (2, b"two,"), (3, b"end.")].map(|(number, data)| icc_part(number, 3, data));
    let whole = Some(b"one,two,end.".to_vec());
    assert_eq!(icc(&[a.clone(), b.clone(), c.clone()]), whole);
    // ICC.1 B.4: they may be in any order, and among other segments.
    let mixed = [c.clone(), jfif(), a.clone(), adobe(0), b.clone()];
    assert_eq!(icc(&mixed), whole);
    // A part that is missing, comes twice or has a wrong number.
    assert_eq!(icc(&[a.clone(), c.clone()]), None);
    assert_eq!(icc(&[a.clone(), b.clone()]), None);
    assert_eq!(icc(&[a.clone(), b.clone(), icc_part(4, 3, b"x")]), None);
    assert_eq!(icc(&[a.clone(), b, icc_part(3, 4, b"x")]), None);
    assert_eq!(icc(&[icc_part(0, 1, b"x")]), None);
    assert_eq!(icc(&[icc_part(1, 0, b"x")]), None);
    assert_eq!(icc(&[segment(0xE2, b"ICC_PROFILE\0\x01")]), None);
    // Another use of the marker.
    assert_eq!(icc(&[segment(0xE2, b"MPF\0abcdef")]), None);
}

#[test]
fn exif_round_trip() {
    for big in [false, true] {
        for orientation in 1..=8 {
            let data = exif(orientation, big);
            for prefix in [&b""[..], b"Exif\0\0"] {
                let mut metadata = Metadata::default();
                metadata.exif = Some([prefix, &data].concat());
                let file = write(metadata).unwrap();
                let read = read_metadata(&file).unwrap();
                assert_eq!(read.exif.as_ref(), Some(&data));
                assert_eq!(read.orientation, Some(orientation as u8));
                let info = read_info(&file).unwrap();
                assert_eq!(info.orientation, Some(orientation as u8));
            }
        }
    }
    let with = |size: usize| {
        let mut metadata = Metadata::default();
        let mut data = exif(6, false);
        data.resize(size, 1);
        metadata.exif = Some(data);
        write(metadata)
    };
    let file = with(MOST - 6).unwrap();
    assert_eq!(read_metadata(&file).unwrap().exif.unwrap().len(), MOST - 6);
    let result = with(MOST - 5).map(|_| ());
    assert!(matches!(result, Err(Error::InvalidInput(_))), "{result:?}");
}

#[test]
fn exif_of_others() {
    let app1 = |data: &[u8]| segment(0xE1, &[b"Exif\0\0", data].concat());
    let orientation = |data: &[u8]| read(&[jfif(), app1(data)]).orientation;
    // Not a value of the tag.
    assert_eq!(orientation(&exif(0, false)), None);
    assert_eq!(orientation(&exif(9, true)), None);
    // Cut anywhere, or with an offset to nowhere: no panic, and an orientation only if it is there.
    let whole = exif(5, false);
    for length in 0..whole.len() {
        let found = orientation(&whole[..length]);
        assert!(found.is_none() || length >= 32, "{length} bytes");
    }
    for offset in [0u32, 1, 7, 37, 0x7FFF_FFFF, 0xFFFF_FFFF] {
        let mut data = whole.clone();
        data[4..8].copy_from_slice(&offset.to_le_bytes());
        assert_eq!(orientation(&data), None, "{offset}");
    }
    // The first of two.
    let two = read(&[app1(&exif(3, false)), app1(&exif(8, true))]);
    assert_eq!(two.orientation, Some(3));
    // XMP uses the same marker.
    let packet = segment(0xE1, &[XMP, b"<x/>"].concat());
    let both = read(&[packet, app1(&whole)]);
    assert_eq!(both.xmp.as_deref(), Some(&b"<x/>"[..]));
    assert_eq!(both.exif, Some(whole));
}

/// The MD5 of `text(100_000)`, in capitals as the XMP specification says (part 3, 1.1.3.1).
const GUID: &str = "4831A777F04016F12CDC16470AC22EFB";

fn main_packet() -> Vec<u8> {
    format!(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF \
         xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description \
         rdf:about=\"\" xmlns:xmpNote=\"http://ns.adobe.com/xmp/note/\" \
         xmpNote:HasExtendedXMP=\"{GUID}\"/></rdf:RDF></x:xmpmeta>"
    )
    .into_bytes()
}

fn extended_part(guid: &str, whole: &[u8], offset: usize, length: usize) -> Vec<u8> {
    let sizes = [whole.len() as u32, offset as u32].map(u32::to_be_bytes);
    let data = &whole[offset..offset + length];
    segment(
        0xE1,
        &[EXTENSION, guid.as_bytes(), &sizes.concat(), data].concat(),
    )
}

#[test]
fn xmp_round_trip() {
    let most = MOST - XMP.len();
    for size in [1, 1000, most] {
        let mut metadata = Metadata::default();
        metadata.xmp = Some(text(size));
        let file = write(metadata.clone()).unwrap();
        assert!(read_metadata(&file).unwrap().xmp == metadata.xmp, "{size}");
    }
    // A longer one goes in the extended part, whole.
    let mut long = text(most + 1);
    long[0] = b'<';
    long[most] = b'>';
    let mut metadata = Metadata::default();
    metadata.xmp = Some(long.clone());
    let read = read_metadata(&write(metadata).unwrap()).unwrap();
    assert!(read.extended_xmp == Some(long));
    assert!(read.xmp.is_some_and(|packet| packet.len() < 1000));
}

#[test]
fn extended_xmp_round_trip() {
    let mut metadata = Metadata::default();
    metadata.xmp = Some(main_packet());
    metadata.extended_xmp = Some(text(100_000));
    let file = write(metadata.clone()).unwrap();
    let read = read_metadata(&file).unwrap();
    assert!(read.xmp == metadata.xmp, "the first packet changed");
    assert!(read.extended_xmp == metadata.extended_xmp);
    // The parts as other readers need them.
    let mut found = Vec::new();
    for (marker, data) in strict::read(&file).unwrap().segments {
        if marker == 0xE1 && data.starts_with(EXTENSION) {
            let (guid, rest) = data[EXTENSION.len()..].split_at(32);
            assert_eq!(guid, GUID.as_bytes());
            assert_eq!(rest[..4], 100_000u32.to_be_bytes());
            assert_eq!(rest[4..8], (found.len() as u32).to_be_bytes());
            found.extend(&rest[8..]);
        }
    }
    assert!(Some(found) == metadata.extended_xmp);
}

/// Readers look for the name in one place: a file with it elsewhere would lose the extended part.
#[test]
fn extended_xmp_named_elsewhere() {
    let main = String::from_utf8(main_packet()).unwrap();
    let elsewhere = main.replace(GUID, &"0".repeat(32)) + GUID;
    for packet in [elsewhere, main.replace("HasExtendedXMP", "Other")] {
        let mut metadata = Metadata::default();
        metadata.xmp = Some(packet.into_bytes());
        metadata.extended_xmp = Some(text(100_000));
        let result = write(metadata).map(|_| ());
        assert!(matches!(result, Err(Error::InvalidInput(_))), "{result:?}");
    }
}

#[test]
fn extended_xmp_of_others() {
    let whole = text(100_000);
    let main = segment(0xE1, &[XMP, &main_packet()].concat());
    let part = |offset, length| extended_part(GUID, &whole, offset, length);
    let parts = [part(0, 40_000), part(40_000, 50_000), part(90_000, 10_000)];
    let [a, b, c] = parts;
    let extended = |segments: &[Vec<u8>]| read(segments).extended_xmp;
    let expected = Some(whole.clone());
    assert!(extended(&[main.clone(), a.clone(), b.clone(), c.clone()]) == expected);
    // Part 3, 1.1.3.1: in any order, and those of another packet do not count.
    assert!(extended(&[main.clone(), c.clone(), a.clone(), b.clone()]) == expected);
    let other = extended_part(&"0".repeat(32), &text(50), 0, 50);
    assert!(extended(&[main.clone(), other.clone(), a.clone(), b, c.clone()]) == expected);
    assert_eq!(extended(&[main.clone(), other]), None);
    // Not whole.
    assert_eq!(extended(&[main.clone(), a, c]), None);
    let mut long = part(0, 10);
    // A part that goes past the size it gives.
    let at = 4 + EXTENSION.len() + 32;
    long[at..at + 4].copy_from_slice(&5u32.to_be_bytes());
    assert_eq!(extended(&[main, long]), None);
}

fn resource(id: u16, name: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = [&b"8BIM"[..], &id.to_be_bytes(), &[name.len() as u8], name].concat();
    if name.len() % 2 == 0 {
        out.push(0);
    }
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
    out
}

const RECORDS: &[u8] = b"\x1C\x02\x05\0\x05title";

#[test]
fn iptc_round_trip() {
    for size in [1, 2, 11, 5000, 60_000] {
        let mut metadata = Metadata::default();
        metadata.iptc = Some(bytes(size));
        let file = write(metadata.clone()).unwrap();
        assert!(
            read_metadata(&file).unwrap().iptc == metadata.iptc,
            "{size}"
        );
    }
    // Too long for a segment: in several ones, or an error, but not a file without them.
    let mut metadata = Metadata::default();
    metadata.iptc = Some(bytes(100_000));
    match write(metadata.clone()) {
        Ok(file) => assert!(read_metadata(&file).unwrap().iptc == metadata.iptc),
        Err(error) => assert!(matches!(error, Error::InvalidInput(_)), "{error}"),
    }
}

#[test]
fn iptc_of_others() {
    let app13 = |resources: &[Vec<u8>]| segment(0xED, &[PHOTOSHOP, &resources.concat()].concat());
    let iptc = |segments: &[Vec<u8>]| read(segments).iptc;
    let records = resource(0x0404, b"", RECORDS);
    let expected = Some(RECORDS.to_vec());
    assert_eq!(iptc(&[app13(slice::from_ref(&records))]), expected);
    // After others, with names and data of odd and even lengths.
    let others = [
        resource(0x03ED, b"", &[1; 16]),
        resource(0x0421, b"name", &[2; 7]),
        resource(0x0425, b"odd", &[]),
    ];
    let all = [&others[..], &[records.clone(), others[0].clone()]].concat();
    assert_eq!(iptc(&[jfif(), app13(&all)]), expected);
    // The last byte that makes the length even may be missing.
    let odd = &RECORDS[..9];
    let mut cut = app13(&[resource(0x0404, b"", odd)]);
    assert_eq!(cut.pop(), Some(0));
    let length = cut.len() as u16 - 2;
    cut[2..4].copy_from_slice(&length.to_be_bytes());
    assert_eq!(iptc(&[cut]).as_deref(), Some(odd));
    assert_eq!(iptc(&[app13(&others)]), None);
    assert_eq!(iptc(&[segment(0xED, PHOTOSHOP)]), None);
    // A size past the end.
    let mut long = resource(0x0404, b"", RECORDS);
    long[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(iptc(&[app13(&[long])]), None);
}

#[test]
fn density_round_trip() {
    for unit in [
        DensityUnit::Aspect,
        DensityUnit::Inch,
        DensityUnit::Centimetre,
    ] {
        for (x, y) in [(1, 1), (300, 300), (72, 65535), (2, 1)] {
            let mut metadata = Metadata::default();
            metadata.density = Some(Density { x, y, unit });
            let file = write(metadata.clone()).unwrap();
            assert_eq!(read_metadata(&file).unwrap().density, metadata.density);
            // As the segment has them (T.871 10.1).
            let segments = strict::read(&file).unwrap().segments;
            assert_eq!(segments[0].1[7], unit as u8);
            let [a, b] = [x, y].map(u16::to_be_bytes);
            assert_eq!(segments[0].1[8..12], [a, b].concat());
        }
    }
    // A density of 0 is none: an error, or not written.
    let mut metadata = Metadata::default();
    let (x, y, unit) = (0, 72, DensityUnit::Inch);
    metadata.density = Some(Density { x, y, unit });
    match write(metadata) {
        Ok(_) | Err(Error::InvalidInput(_)) => {}
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn density_of_others() {
    let with = |unit: u8, x: u8| {
        segment(
            0xE0,
            &[b"JFIF\0\x01\x02", &[unit, 0, x, 0, 96, 0, 0][..]].concat(),
        )
    };
    let density = read(&[with(1, 72)]).density.unwrap();
    assert_eq!((density.x, density.y), (72, 96));
    assert_eq!(density.unit, DensityUnit::Inch);
    // Neither has a meaning.
    assert_eq!(read(&[with(9, 72)]).density, None);
    assert_eq!(read(&[with(1, 0)]).density, None);
    assert_eq!(read(&[]).density, None);
}

/// Everything together, and written again from what was read.
#[test]
fn all_metadata() {
    let mut metadata = Metadata::default();
    metadata.icc = Some(profile(150_000, b"RGB "));
    metadata.exif = Some(exif(8, true));
    metadata.xmp = Some(main_packet());
    metadata.extended_xmp = Some(text(100_000));
    metadata.iptc = Some(RECORDS.to_vec());
    metadata.density = Some(Density {
        x: 118,
        y: 118,
        unit: DensityUnit::Centimetre,
    });
    metadata.orientation = Some(8);
    let file = write(metadata.clone()).unwrap();
    let read = read_metadata(&file).unwrap();
    assert!(read == metadata);
    assert!(write(read).unwrap() == file);
    if has("djpeg") {
        run("djpeg", &["-strict"], &file).unwrap();
    }
}

/// A file with one of each, in several segments.
#[test]
fn metadata_of_a_file() {
    let file = include_bytes!("data/metadata.jpg");
    let read = read_metadata(file).unwrap();
    assert_eq!(read.icc.as_deref(), Some(&b"first part, second part"[..]));
    assert_eq!(read.orientation, Some(6));
    assert!(read.exif.unwrap().starts_with(b"MM\0*"));
    assert!(read.xmp.unwrap().starts_with(b"<x:xmpmeta"));
    let extended = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">extended</x:xmpmeta>";
    assert_eq!(read.extended_xmp.as_deref(), Some(&extended[..]));
    assert_eq!(read.iptc.as_deref(), Some(RECORDS));
    let density = read.density.unwrap();
    let (x, y, unit) = (1, 1, DensityUnit::Aspect);
    assert_eq!(density, Density { x, y, unit });
}

/// Metadata after the frame are still metadata (B.2.1: before any scan).
#[test]
fn metadata_after_the_frame() {
    let plain = file(&[jfif()]);
    let scan = plain.windows(2).position(|pair| pair == [0xFF, 0xDA]);
    let scan = scan.unwrap();
    let extra = [
        segment(0xE1, &[b"Exif\0\0".as_slice(), &exif(6, false)].concat()),
        icc_part(1, 1, b"profile"),
    ];
    let file = [&plain[..scan], &extra.concat(), &plain[scan..]].concat();
    let metadata = read_metadata(&file).unwrap();
    assert_eq!(metadata.icc.as_deref(), Some(&b"profile"[..]));
    assert_eq!(metadata.orientation, Some(6));
    assert_eq!(read_info(&file).unwrap().orientation, Some(6));
}
