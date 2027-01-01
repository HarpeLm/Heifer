//! Writing of the segments before the image.

use crate::read_metadata::named_packet;
use crate::write_md5::md5;
use crate::{Density, DensityUnit, Error, Metadata};

/// The most bytes in a segment, without its length.
const MAX_SEGMENT: usize = 65533;

const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const EXTENDED_XMP: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const ICC: &[u8] = b"ICC_PROFILE\0";
/// The Photoshop resource 0x0404, without a name.
const IPTC: &[u8] = b"Photoshop 3.0\x008BIM\x04\x04\0\0";

fn segment(
    out: &mut Vec<u8>,
    marker: u8,
    parts: &[&[u8]],
    error: &'static str,
) -> Result<(), Error> {
    let length = parts.iter().map(|part| part.len()).sum::<usize>();
    if length > MAX_SEGMENT {
        return Err(Error::InvalidInput(error));
    }
    out.extend([0xFF, marker]);
    out.extend((length as u16 + 2).to_be_bytes());
    for part in parts {
        out.extend_from_slice(part);
    }
    Ok(())
}

/// Whether the ICC profile is one of gray images. The other ones are of RGB.
pub(crate) fn gray_profile(metadata: &Metadata) -> Result<Option<bool>, Error> {
    let Some(profile) = metadata.icc.as_deref() else {
        return Ok(None);
    };
    // The colour space is in the header, of 128 bytes.
    match profile.get(16..20).filter(|_| profile.len() > 128) {
        Some(b"GRAY") => Ok(Some(true)),
        Some(b"RGB ") => Ok(Some(false)),
        _ => Err(Error::InvalidInput("the ICC profile is not of RGB or gray")),
    }
}

/// Appends the segments of `metadata`: JFIF, which is always there and comes first, then EXIF,
/// where most programs look for them.
pub(crate) fn write_metadata(out: &mut Vec<u8>, metadata: &Metadata) -> Result<(), Error> {
    let Density { x, y, unit } = metadata.density.unwrap_or(Density {
        x: 1,
        y: 1,
        unit: DensityUnit::Aspect,
    });
    if x == 0 || y == 0 {
        return Err(Error::InvalidInput("the density is 0"));
    }
    let unit = match unit {
        DensityUnit::Aspect => 0,
        DensityUnit::Inch => 1,
        DensityUnit::Centimetre => 2,
    };
    // Version 1.1, and no thumbnail.
    let (x, y) = (x.to_be_bytes(), y.to_be_bytes());
    segment(
        out,
        0xE0,
        &[b"JFIF\0\x01\x01", &[unit], &x, &y, &[0, 0]],
        "",
    )?;

    if let Some(exif) = &metadata.exif {
        let exif = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
        if !exif.starts_with(b"II*\0") && !exif.starts_with(b"MM\0*") {
            return Err(Error::InvalidInput(
                "the EXIF data have no TIFF header first",
            ));
        }
        let error = "the EXIF data are above 65527 bytes";
        segment(out, 0xE1, &[b"Exif\0\0", exif], error)?;
    }
    write_xmp(out, metadata)?;
    if let Some(profile) = &metadata.icc {
        let parts = profile.chunks(MAX_SEGMENT - ICC.len() - 2);
        let count = u8::try_from(parts.len())
            .map_err(|_| Error::InvalidInput("the ICC profile is above 16 MB"))?;
        for (number, part) in (1..=count).zip(parts) {
            segment(out, 0xE2, &[ICC, &[number, count], part], "")?;
        }
    }
    if let Some(iptc) = &metadata.iptc {
        // Resources have an even length.
        let padding = &[0][..iptc.len() % 2];
        let length = (iptc.len() as u32).to_be_bytes();
        let error = "the IPTC records are above 65506 bytes";
        segment(out, 0xED, &[IPTC, &length, iptc, padding], error)?;
    }
    Ok(())
}

/// A packet that does not fit in a segment goes in the extended part, whole: the first one only
/// says so (XMP specification, part 3, 1.1.3.1).
fn write_xmp(out: &mut Vec<u8>, metadata: &Metadata) -> Result<(), Error> {
    let (packet, extended) = match (&metadata.xmp, &metadata.extended_xmp) {
        (None, None) => return Ok(()),
        (Some(packet), extended) if packet.len() <= MAX_SEGMENT - XMP.len() => {
            (Some(packet), extended.as_deref())
        }
        (Some(packet), None) => (None, Some(without_wrapper(packet))),
        (None, Some(extended)) => (None, Some(extended.as_slice())),
        (Some(_), Some(_)) => {
            return Err(Error::InvalidInput(
                "the XMP packet is above 65504 bytes and has an extended part",
            ));
        }
    };
    for text in [packet.map(Vec::as_slice), extended].into_iter().flatten() {
        if std::str::from_utf8(text).is_err() || text.contains(&0) {
            return Err(Error::InvalidInput("the XMP packet is not UTF-8 text"));
        }
    }
    let Some(extended) = extended else {
        let packet = packet.map(Vec::as_slice).unwrap_or_default();
        return segment(out, 0xE1, &[XMP, packet], "");
    };

    let name: String = md5(extended)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect();
    let made;
    let packet = if let Some(packet) = packet {
        // Elsewhere in the packet, readers would not see it.
        if named_packet(packet).is_none_or(|named| named != name.as_bytes()) {
            return Err(Error::InvalidInput(
                "the XMP packet does not name its extended part",
            ));
        }
        packet.as_slice()
    } else {
        made = format!(
            "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
             <rdf:Description rdf:about=\"\" xmlns:xmpNote=\"http://ns.adobe.com/xmp/note/\" \
             xmpNote:HasExtendedXMP=\"{name}\"/></rdf:RDF></x:xmpmeta>"
        );
        made.as_bytes()
    };
    segment(out, 0xE1, &[XMP, packet], "")?;
    let length = u32::try_from(extended.len())
        .map_err(|_| Error::InvalidInput("the extended XMP is above 4 GiB"))?;
    let most = MAX_SEGMENT - EXTENDED_XMP.len() - 40;
    for (offset, part) in (0u32..).step_by(most).zip(extended.chunks(most)) {
        let place = [length.to_be_bytes(), offset.to_be_bytes()];
        let parts = [EXTENDED_XMP, name.as_bytes(), place.as_flattened(), part];
        segment(out, 0xE1, &parts, "")?;
    }
    Ok(())
}

/// The packet without the processing instructions around it and the spaces before the last one,
/// which are only for the first part.
fn without_wrapper(packet: &[u8]) -> &[u8] {
    let find = |data: &[u8], text: &[u8]| data.windows(text.len()).position(|part| part == text);
    let mut inside = packet;
    let start = inside.strip_prefix("\u{FEFF}".as_bytes()).unwrap_or(inside);
    if start.trim_ascii_start().starts_with(b"<?xpacket begin") {
        if let Some(end) = find(start, b"?>") {
            inside = &start[end + 2..];
        }
    }
    let ends = (0..inside.len()).rev();
    if let Some(end) = ends
        .into_iter()
        .find(|&at| inside[at..].starts_with(b"<?xpacket end"))
    {
        inside = &inside[..end];
    }
    inside.trim_ascii()
}
