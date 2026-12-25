//! The segments that the encoder writes, byte by byte.

use heifer_jpeg::{
    ColorType, Density, DensityUnit, EncodeOptions, Error, Image, Metadata, Samples,
    decode_samples, encode, encode_samples, read_info,
};

/// The markers and segments before the first scan.
fn segments(file: &[u8]) -> Vec<(u8, &[u8])> {
    assert_eq!(file[..2], [0xFF, 0xD8]);
    let mut rest = &file[2..];
    let mut out = Vec::new();
    loop {
        assert_eq!(rest[0], 0xFF);
        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        out.push((rest[1], &rest[4..2 + length]));
        if rest[1] == 0xDA {
            return out;
        }
        rest = &rest[2 + length..];
    }
}

fn write(change: impl Fn(&mut Metadata)) -> Result<Vec<u8>, Error> {
    let samples = Samples::new(3, 2, 3, (0..18).map(|value| value * 14).collect());
    let mut options = EncodeOptions::default();
    let plain = encode_samples(&samples, &options).unwrap();
    change(&mut options.metadata);
    let file = encode_samples(&samples, &options)?;
    assert_eq!(decode_samples(&file), decode_samples(&plain));
    Ok(file)
}

fn refused(change: impl Fn(&mut Metadata)) -> &'static str {
    match write(change) {
        Err(Error::InvalidInput(what)) => what,
        other => panic!("{other:?}"),
    }
}

/// A profile of this length, for these colours.
fn profile(space: &[u8; 4], length: usize) -> Vec<u8> {
    let mut data: Vec<u8> = (0..length).map(|at| (at / 7) as u8).collect();
    data[16..20].copy_from_slice(space);
    data
}

#[test]
fn order_and_contents() {
    let icc = profile(b"RGB ", 200);
    let file = write(|metadata| {
        metadata.density = Some(Density {
            x: 300,
            y: 301,
            unit: DensityUnit::Inch,
        });
        metadata.exif = Some(b"II*\0exif".to_vec());
        metadata.xmp = Some(b"<x/>".to_vec());
        metadata.icc = Some(icc.clone());
        metadata.iptc = Some(b"\x1C\x02\x05\0\x01a!".to_vec());
        metadata.orientation = Some(6);
    });
    let file = file.unwrap();
    let segments = segments(&file);
    let markers: Vec<u8> = segments.iter().map(|segment| segment.0).collect();
    let tables = [0xDB, 0xDB, 0xC0, 0xC4, 0xC4, 0xC4, 0xC4, 0xDA];
    assert_eq!(markers[..5], [0xE0, 0xE1, 0xE1, 0xE2, 0xED]);
    assert_eq!(markers[5..], tables);
    assert_eq!(segments[0].1, b"JFIF\0\x01\x01\x01\x01\x2C\x01\x2D\0\0");
    assert_eq!(segments[1].1, b"Exif\0\0II*\0exif");
    assert_eq!(segments[2].1, b"http://ns.adobe.com/xap/1.0/\0<x/>");
    assert_eq!(segments[3].1, [b"ICC_PROFILE\0\x01\x01", &icc[..]].concat());
    let iptc = b"Photoshop 3.0\x008BIM\x04\x04\0\0\0\0\0\x07\x1C\x02\x05\0\x01a!\0";
    assert_eq!(segments[4].1, iptc);
}

#[test]
fn density() {
    let of = |density| {
        let file = write(|metadata| metadata.density = density).unwrap();
        segments(&file)[0].1[7..12].to_vec()
    };
    assert_eq!(of(None), [0, 0, 1, 0, 1]);
    for (unit, code) in [
        (DensityUnit::Aspect, 0),
        (DensityUnit::Inch, 1),
        (DensityUnit::Centimetre, 2),
    ] {
        let (x, y) = (65535, 2);
        assert_eq!(of(Some(Density { x, y, unit })), [code, 255, 255, 0, 2]);
        for (x, y) in [(0, 1), (1, 0)] {
            refused(|metadata| metadata.density = Some(Density { x, y, unit }));
        }
    }
}

#[test]
fn exif() {
    // With the prefix or without it, and the longest one.
    let mut data = b"MM\0*".to_vec();
    data.resize(65527, 7);
    let expected = [b"Exif\0\0", &data[..]].concat();
    for given in [data.clone(), expected.clone()] {
        let file = write(|metadata| metadata.exif = Some(given.clone())).unwrap();
        assert!(segments(&file)[1] == (0xE1, &expected[..]));
    }
    data.push(7);
    refused(|metadata| metadata.exif = Some(data.clone()));
    for wrong in [&b""[..], b"Exif\0\0", b"II", b"exif"] {
        refused(|metadata| metadata.exif = Some(wrong.to_vec()));
    }
}

#[test]
fn icc() {
    for length in [129, 65519, 65520, 3 * 65519, 200_000] {
        let icc = profile(b"RGB ", length);
        let file = write(|metadata| metadata.icc = Some(icc.clone())).unwrap();
        let segments = segments(&file);
        let parts: Vec<_> = segments.iter().filter(|part| part.0 == 0xE2).collect();
        let count = length.div_ceil(65519);
        assert_eq!(parts.len(), count);
        let mut joined: Vec<u8> = Vec::new();
        for (number, (_, part)) in (1..).zip(parts) {
            assert_eq!(part[..12], *b"ICC_PROFILE\0");
            assert_eq!(part[12..14], [number, count as u8]);
            joined.extend(&part[14..]);
        }
        assert!(joined == icc);
    }
    // The most that 255 segments hold.
    let icc = profile(b"RGB ", 255 * 65519);
    assert!(write(|metadata| metadata.icc = Some(icc.clone())).is_ok());
    let icc = profile(b"RGB ", 255 * 65519 + 1);
    refused(|metadata| metadata.icc = Some(icc.clone()));
    refused(|metadata| metadata.icc = Some(vec![]));
    refused(|metadata| metadata.icc = Some(profile(b"RGB ", 128)));
    refused(|metadata| metadata.icc = Some(profile(b"CMYK", 300)));
    refused(|metadata| metadata.icc = Some(profile(b"GRAY", 300)));
}

#[test]
fn gray_profiles() {
    let mut options = EncodeOptions::default();
    options.metadata.icc = Some(profile(b"GRAY", 300));
    let gray = Samples::new(2, 1, 1, vec![9, 200]);
    let file = encode_samples(&gray, &options).unwrap();
    // A gray image stays gray, as its profile needs.
    let mut image = Image::new(2, 1, 8, false, vec![9u8, 9, 9, 255, 200, 200, 200, 255]);
    assert_eq!(encode(&image, &options).unwrap(), file);
    assert_eq!(read_info(&file).unwrap().color_type, ColorType::Gray);
    image.data[5] = 201;
    assert!(matches!(
        encode(&image, &options),
        Err(Error::InvalidInput(_))
    ));
    options.metadata.icc = Some(profile(b"RGB ", 300));
    assert!(matches!(
        encode_samples(&gray, &options),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn iptc() {
    let of = |length: usize| {
        write(|metadata| metadata.iptc = Some(vec![0x1C; length])).map(|file| {
            let (marker, segment) = segments(&file)[1];
            assert_eq!((marker, segment.len() % 2), (0xED, 0));
            segment.len()
        })
    };
    assert_eq!(of(0), Ok(26));
    assert_eq!(of(65506), Ok(65532));
    assert_eq!(of(65505), Ok(65532));
    assert!(matches!(of(65507), Err(Error::InvalidInput(_))));
}

/// The name, the length and the data of the extended part of a file.
fn extended(file: &[u8]) -> (String, Vec<u8>) {
    let prefix = b"http://ns.adobe.com/xmp/extension/\0";
    let (mut name, mut joined) = (String::new(), Vec::new());
    for (marker, segment) in segments(file) {
        let Some(part) = segment.strip_prefix(prefix) else {
            continue;
        };
        assert_eq!(marker, 0xE1);
        name = String::from_utf8(part[..32].to_vec()).unwrap();
        assert_eq!(part[36..40], (joined.len() as u32).to_be_bytes());
        joined.extend(&part[40..]);
    }
    for (_, segment) in segments(file) {
        if let Some(part) = segment.strip_prefix(prefix) {
            assert_eq!(part[..32], *name.as_bytes());
            assert_eq!(part[32..36], (joined.len() as u32).to_be_bytes());
        }
    }
    (name, joined)
}

#[test]
fn xmp() {
    let longest = vec![b'a'; 65504];
    let file = write(|metadata| metadata.xmp = Some(longest.clone())).unwrap();
    assert_eq!(segments(&file)[1].1.len(), 65533);
    refused(|metadata| metadata.xmp = Some(vec![0xFF]));
    refused(|metadata| metadata.xmp = Some(b"a\0".to_vec()));

    // A longer packet goes in the extended part, without what is around it.
    let inside = format!("<x:xmpmeta>{}</x:xmpmeta>", "0123456789é".repeat(20_000));
    let start = "<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n";
    let packet = format!("{start}{inside}\n   \n<?xpacket end=\"w\"?>");
    for packet in [&packet, &inside] {
        let file = write(|metadata| metadata.xmp = Some(packet.clone().into_bytes())).unwrap();
        let (name, joined) = extended(&file);
        assert!(joined == inside.as_bytes());
        let first = String::from_utf8_lossy(segments(&file)[1].1).into_owned();
        assert!(first.starts_with("http://ns.adobe.com/xap/1.0/\0<x:xmpmeta"));
        assert!(first.contains(&format!("xmpNote:HasExtendedXMP=\"{name}\"")));
    }
}

#[test]
fn given_extended_xmp() {
    // `printf '<extended/>' | md5sum`
    let part = b"<extended/>".to_vec();
    let name = "AD9782040DA54DEE4D43ABE09221423B";
    let named = format!("<x xmpNote:HasExtendedXMP=\"{name}\"/>").into_bytes();
    let file = write(|metadata| {
        metadata.xmp = Some(named.clone());
        metadata.extended_xmp = Some(part.clone());
    });
    let file = file.unwrap();
    assert_eq!(extended(&file), (name.to_owned(), part.clone()));
    assert!(segments(&file)[1].1.ends_with(&named));

    // Alone, it gets a first packet.
    let file = write(|metadata| metadata.extended_xmp = Some(part.clone())).unwrap();
    assert_eq!(extended(&file), (name.to_owned(), part.clone()));

    // A first packet that names another part, or none, and one that is too long.
    for first in [b"<x/>".to_vec(), vec![b'a'; 65505]] {
        refused(|metadata| {
            metadata.xmp = Some(first.clone());
            metadata.extended_xmp = Some(part.clone());
        });
    }
}
