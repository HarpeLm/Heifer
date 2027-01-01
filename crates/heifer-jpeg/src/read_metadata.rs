//! Reading of what a file says besides its pixels: the segments before the first scan.

use crate::stream::Reader;
use crate::{Density, DensityUnit, Error, Metadata};

const EXIF: &[u8] = b"Exif\0\0";
const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const EXTENDED_XMP: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const ICC: &[u8] = b"ICC_PROFILE\0";
const PHOTOSHOP: &[u8] = b"Photoshop 3.0\0";
/// The number of the resource with IPTC records.
const IPTC: u16 = 0x0404;

pub(crate) fn read_metadata(data: &[u8]) -> Result<Metadata, Error> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return Err(Error::NotJpeg);
    }
    let mut metadata = Metadata::default();
    let mut icc = Vec::new();
    let mut extended = Vec::new();
    let mut photoshop = Vec::new();
    let mut reader = Reader::new(data, true);
    while let Some(marker) = reader.marker() {
        if marker == 0xD8 {
            continue;
        }
        if matches!(marker, 0xD9 | 0xDA) {
            break;
        }
        let Ok(segment) = reader.segment() else {
            break;
        };
        match marker {
            0xE0 => metadata.density = metadata.density.or_else(|| density(segment)),
            0xE1 => {
                if let Some(part) = segment.strip_prefix(EXTENDED_XMP) {
                    extended.extend(ExtendedPart::new(part));
                } else if let Some(xmp) = segment.strip_prefix(XMP) {
                    if metadata.xmp.is_none() && !xmp.is_empty() {
                        metadata.xmp = Some(xmp.to_vec());
                    }
                } else if metadata.exif.is_none() {
                    metadata.exif = exif(segment).map(<[u8]>::to_vec);
                }
            }
            0xE2 => icc.extend(segment.strip_prefix(ICC)),
            0xED => {
                if let Some(part) = segment.strip_prefix(PHOTOSHOP) {
                    photoshop.extend_from_slice(part);
                }
            }
            _ => {}
        }
    }
    metadata.orientation = metadata.exif.as_deref().and_then(orientation);
    metadata.icc = join_icc(&icc);
    metadata.extended_xmp = join_extended_xmp(extended, metadata.xmp.as_deref());
    metadata.iptc = iptc(&photoshop).map(<[u8]>::to_vec);
    Ok(metadata)
}

/// Whether an `APP0` segment is that of JFIF.
pub(crate) fn is_jfif(segment: &[u8]) -> bool {
    segment.starts_with(b"JFIF\0") && segment.len() >= 14
}

fn density(segment: &[u8]) -> Option<Density> {
    if !is_jfif(segment) {
        return None;
    }
    let unit = match segment[7] {
        0 => DensityUnit::Aspect,
        1 => DensityUnit::Inch,
        2 => DensityUnit::Centimetre,
        _ => return None,
    };
    let x = u16::from_be_bytes([segment[8], segment[9]]);
    let y = u16::from_be_bytes([segment[10], segment[11]]);
    (x > 0 && y > 0).then_some(Density { x, y, unit })
}

/// The EXIF data of an `APP1` segment.
pub(crate) fn exif(segment: &[u8]) -> Option<&[u8]> {
    let exif = segment.strip_prefix(EXIF)?;
    (exif.starts_with(b"II*\0") || exif.starts_with(b"MM\0*")).then_some(exif)
}

/// The orientation that EXIF data give, from 1 to 8.
pub(crate) fn orientation(exif: &[u8]) -> Option<u8> {
    let little = exif.starts_with(b"II");
    let short = |at: usize| {
        let bytes = *exif.get(at..)?.first_chunk()?;
        Some(if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let long = |at: usize| {
        let bytes = *exif.get(at..)?.first_chunk()?;
        Some(if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    let directory = usize::try_from(long(4)?).ok()?;
    let entries = directory.checked_add(2)?;
    for index in 0..usize::from(short(directory)?) {
        let entry = entries.checked_add(12 * index)?;
        // The tag, the type SHORT and one value.
        if short(entry)? == 0x0112 {
            if short(entry + 2)? != 3 || long(entry + 4)? != 1 {
                return None;
            }
            let value = u8::try_from(short(entry + 8)?).ok()?;
            return (1..=8).contains(&value).then_some(value);
        }
    }
    None
}

/// Joins the parts of an ICC profile, which start with their number, from 1, and their count.
fn join_icc(segments: &[&[u8]]) -> Option<Vec<u8>> {
    let mut parts = [None; 256];
    for segment in segments {
        let &[number, count, ref part @ ..] = *segment else {
            return None;
        };
        // Missing, repeated or from two profiles: nothing says which parts are good.
        if number == 0 || usize::from(count) != segments.len() {
            return None;
        }
        if parts[usize::from(number)].replace(part).is_some() {
            return None;
        }
    }
    let parts: Option<Vec<&[u8]>> = parts.into_iter().skip(1).take(segments.len()).collect();
    Some(parts?.concat()).filter(|profile| !profile.is_empty())
}

/// A part of an extended XMP packet.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ExtendedPart<'a> {
    /// The MD5 sum of the packet, in hexadecimal digits.
    guid: &'a [u8; 32],
    /// The size of the packet.
    size: u32,
    offset: u32,
    data: &'a [u8],
}

impl<'a> ExtendedPart<'a> {
    fn new(segment: &'a [u8]) -> Option<Self> {
        let (guid, rest) = segment.split_first_chunk::<32>()?;
        let (size, rest) = rest.split_first_chunk::<4>()?;
        let (offset, data) = rest.split_first_chunk::<4>()?;
        Some(Self {
            guid,
            size: u32::from_be_bytes(*size),
            offset: u32::from_be_bytes(*offset),
            data,
        })
    }
}

/// Joins the parts of the extended packet that `xmp` names. If it names none, the packet that is
/// complete and has the lowest sum.
fn join_extended_xmp(mut parts: Vec<ExtendedPart<'_>>, xmp: Option<&[u8]>) -> Option<Vec<u8>> {
    parts.sort_unstable();
    let named = named_packet(xmp.unwrap_or_default());
    let packets = parts.chunk_by(|a, b| a.guid == b.guid);
    let mut packets = packets.filter(|parts| named.is_none_or(|guid| guid == parts[0].guid));
    packets.find_map(|parts| {
        // Each part starts where the one before it ends, and the last one at the end.
        let mut end = 0u64;
        for part in parts {
            if u64::from(part.offset) != end || part.size != parts[0].size {
                return None;
            }
            end += part.data.len() as u64;
        }
        if end == 0 || end != u64::from(parts[0].size) {
            return None;
        }
        let parts: Vec<&[u8]> = parts.iter().map(|part| part.data).collect();
        Some(parts.concat())
    })
}

/// The value of `xmpNote:HasExtendedXMP`, written as an attribute or as an element.
pub(crate) fn named_packet(xmp: &[u8]) -> Option<&[u8; 32]> {
    const NAME: &[u8] = b":HasExtendedXMP";
    let at = xmp.windows(NAME.len()).position(|part| part == NAME)?;
    let rest = &xmp[at + NAME.len()..];
    let start = rest
        .iter()
        .position(|&byte| matches!(byte, b'"' | b'\'' | b'>'))?;
    rest[start + 1..].first_chunk()
}

/// The IPTC records among Photoshop resources, joined from their segments.
fn iptc(mut resources: &[u8]) -> Option<&[u8]> {
    loop {
        let rest = resources.strip_prefix(b"8BIM")?;
        let (number, rest) = rest.split_first_chunk::<2>()?;
        // The name has its length before it. Both together take an even number of bytes, and so do
        // the data.
        let name = (1 + usize::from(*rest.first()?)).next_multiple_of(2);
        let (size, rest) = rest.get(name..)?.split_first_chunk::<4>()?;
        let size = usize::try_from(u32::from_be_bytes(*size)).ok()?;
        let data = rest.get(..size)?;
        if u16::from_be_bytes(*number) == IPTC && size > 0 {
            return Some(data);
        }
        resources = rest.get(size.next_multiple_of(2)..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(segments: &[(u8, &[&[u8]])]) -> Vec<u8> {
        let mut file = vec![0xFF, 0xD8];
        for (marker, parts) in segments {
            let data = parts.concat();
            file.extend([0xFF, *marker]);
            file.extend((data.len() as u16 + 2).to_be_bytes());
            file.extend(data);
        }
        file.extend([0xFF, 0xDA]);
        file
    }

    fn read(segments: &[(u8, &[&[u8]])]) -> Metadata {
        read_metadata(&file(segments)).unwrap()
    }

    const EXIF_DATA: &[u8] = b"II*\0\x08\0\0\0\x02\0\x0F\x01\x02\0\x01\0\0\0\0\0\0\0\
        \x12\x01\x03\0\x01\0\0\0\x08\0\0\0\0\0\0\0";

    #[test]
    fn single_segments() {
        let metadata = read(&[
            (0xE0, &[b"JFIF\0\x01\x01\x02\0\x64\0\x32\0\0"]),
            (0xE1, &[XMP, b"<x/>"]),
            (0xE1, &[EXIF, EXIF_DATA]),
            // The first ones win.
            (0xE1, &[EXIF, b"MM\0*"]),
            (0xE1, &[XMP, b"<y/>"]),
            (0xE0, &[b"JFIF\0\x01\x01\x01\0\x01\0\x01\0\0"]),
        ]);
        let expected = Metadata {
            exif: Some(EXIF_DATA.to_vec()),
            xmp: Some(b"<x/>".to_vec()),
            density: Some(Density {
                x: 100,
                y: 50,
                unit: DensityUnit::Centimetre,
            }),
            orientation: Some(8),
            ..Metadata::default()
        };
        assert_eq!(metadata, expected);
    }

    #[test]
    fn damaged_segments_are_left_out() {
        let metadata = read(&[
            (0xE0, &[b"JFIF\0\x01\x01\x03\0\x64\0\x32\0\0"]),
            (0xE0, &[b"JFIF\0\x01\x01\x01\0\0\0\x32\0\0"]),
            (0xE0, &[b"JFIF\0\x01\x01\x01\0\x64\0"]),
            (0xE1, &[EXIF, b"nothing"]),
            (0xE1, &[EXIF]),
            (0xE1, &[XMP]),
            (0xE1, &[EXTENDED_XMP, b"short"]),
            (0xE2, &[ICC, b"\x01"]),
            (0xED, &[PHOTOSHOP, b"8BIM\x04\x04\0\0\0\0"]),
            (0xED, &[]),
        ]);
        assert_eq!(metadata, Metadata::default());
        assert_eq!(read_metadata(b"II*\0"), Err(Error::NotJpeg));
        // What comes before the end of a truncated file.
        let file = file(&[(0xE1, &[XMP, b"<x/>"]), (0xE1, &[EXIF, EXIF_DATA])]);
        let metadata = read_metadata(&file[..file.len() - 3]).unwrap();
        assert_eq!(metadata.xmp, Some(b"<x/>".to_vec()));
        assert_eq!(metadata.exif, None);
    }

    #[test]
    fn orientations() {
        let with = |entry: &[u8]| {
            let exif = [b"MM\0*\0\0\0\x08\0\x01", entry].concat();
            orientation(&exif)
        };
        for value in 0..=9 {
            let expected = (1..=8).contains(&value).then_some(value);
            assert_eq!(with(&[1, 0x12, 0, 3, 0, 0, 0, 1, 0, value, 0, 0]), expected);
        }
        assert_eq!(with(&[1, 0x12, 0, 3, 0, 0, 0, 1, 1, 6, 0, 0]), None);
        assert_eq!(with(&[1, 0x12, 0, 4, 0, 0, 0, 1, 0, 0, 0, 6]), None);
        assert_eq!(with(&[1, 0x12, 0, 3, 0, 0, 0, 2, 0, 6, 0, 0]), None);
        assert_eq!(with(&[1, 0x12, 0, 3, 0, 0, 0, 1]), None);
        assert_eq!(orientation(b"II*\0\xFF\xFF\xFF\xFF"), None);
    }

    #[test]
    fn profiles_in_parts() {
        let (first, second, third) = (&b"\x01\x03ab"[..], &b"\x02\x03cd"[..], &b"\x03\x03e"[..]);
        let join = |parts: &[&[u8]]| {
            let parts: Vec<_> = parts.iter().map(|&part| [ICC, part]).collect();
            let segments: Vec<_> = parts.iter().map(|part| (0xE2, &part[..])).collect();
            read(&segments).icc
        };
        assert_eq!(join(&[b"\x01\x01all"]), Some(b"all".to_vec()));
        assert_eq!(join(&[first, second, third]), Some(b"abcde".to_vec()));
        assert_eq!(join(&[third, first, second]), Some(b"abcde".to_vec()));
        assert_eq!(join(&[first, third]), None);
        assert_eq!(join(&[first, second, second]), None);
        assert_eq!(join(&[first, second, third, third]), None);
        assert_eq!(join(&[first, second, b"\x03\x04e"]), None);
        assert_eq!(join(&[first, second, b"\x04\x03e"]), None);
        assert_eq!(join(&[b"\0\x01all"]), None);
        assert_eq!(join(&[b"\x01\x01"]), None);
        // As many parts as there can be.
        let parts: Vec<_> = (1..=255)
            .rev()
            .map(|number| [number, 255, number])
            .collect();
        let parts: Vec<_> = parts.iter().map(|part| &part[..]).collect();
        assert_eq!(join(&parts), Some((1..=255).collect()));
    }

    #[test]
    fn extended_xmp_in_parts() {
        const A: &[u8; 32] = b"0123456789ABCDEF0123456789ABCDEF";
        const B: &[u8; 32] = b"1123456789ABCDEF0123456789ABCDEF";
        type Part<'a> = (&'a [u8; 32], u32, u32, &'a [u8]);
        let join = |xmp: &[u8], parts: &[Part<'_>]| {
            let numbers: Vec<_> = (parts.iter())
                .map(|part| [part.1.to_be_bytes(), part.2.to_be_bytes()].concat())
                .collect();
            let parts: Vec<_> = (parts.iter().zip(&numbers))
                .map(|(part, numbers)| [EXTENDED_XMP, part.0, numbers, part.3])
                .collect();
            let main = [XMP, xmp];
            let mut segments = vec![(0xE1, &main[..])];
            segments.extend(parts.iter().map(|part| (0xE1, &part[..])));
            read(&segments).extended_xmp
        };
        let named = [b"<x xmpNote:HasExtendedXMP=\"", &B[..], b"\"/>"].concat();
        let element = [
            b"<xmpNote:HasExtendedXMP>",
            &B[..],
            b"</xmpNote:HasExtendedXMP>",
        ]
        .concat();
        let (a, b) = ((A, 3, 0, &b"abc"[..]), (B, 3, 0, &b"def"[..]));
        assert_eq!(join(b"<x/>", &[a]), Some(b"abc".to_vec()));
        assert_eq!(join(&named, &[a, b]), Some(b"def".to_vec()));
        assert_eq!(join(&element, &[a, b]), Some(b"def".to_vec()));
        assert_eq!(join(&named, &[a]), None);
        assert_eq!(join(b":HasExtendedXMP=\"0", &[a]), Some(b"abc".to_vec()));

        let (start, end) = ((A, 5, 0, &b"abc"[..]), (A, 5, 3, &b"de"[..]));
        assert_eq!(join(b"", &[end, b, start]), Some(b"abcde".to_vec()));
        for parts in [
            &[start][..],
            &[end],
            &[start, start, end],
            &[start, (A, 5, 2, b"cde")],
            &[start, (A, 5, 4, b"e")],
            &[start, (A, 6, 3, b"de")],
            &[start, (A, 5, 3, b"def")],
            &[(A, u32::MAX, 0, b"abc")],
            &[(A, u32::MAX, 0, b"abc"), (A, u32::MAX, u32::MAX, b"abc")],
            &[(A, 0, 0, b"")],
        ] {
            assert_eq!(join(b"<x/>", parts), None, "{parts:?}");
        }
    }

    #[test]
    fn photoshop_resources() {
        let resources: &[u8] = b"8BIM\x04\x25\0\0\0\0\0\x03md5\0\
            8BIM\x04\x04\x02ab\0\0\0\0\x05\x1C\x02\0\0\x01\0";
        let expected = Some(b"\x1C\x02\0\0\x01".to_vec());
        assert_eq!(read(&[(0xED, &[PHOTOSHOP, resources])]).iptc, expected);
        // In two segments, wherever they are split, and without the padding.
        for split in 0..resources.len() {
            let (start, end) = resources.split_at(split);
            let segments: [(u8, &[&[u8]]); 2] =
                [(0xED, &[PHOTOSHOP, start]), (0xED, &[PHOTOSHOP, end])];
            assert_eq!(read(&segments).iptc, expected);
            let whole = split == resources.len() - 1;
            assert_eq!(read(&segments[..1]).iptc.is_some(), whole, "{split}");
        }
        let huge: &[u8] = b"8BIM\x04\x04\0\0\xFF\xFF\xFF\xFFabc";
        assert_eq!(read(&[(0xED, &[PHOTOSHOP, huge])]).iptc, None);
    }
}
