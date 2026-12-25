//! Writing of chunks, and of those that describe the image.

use crate::crc::crc32;
use crate::{Cicp, Error, Metadata, Text};

/// The largest integer of a PNG file.
pub(crate) const MAX_INTEGER: u32 = (1 << 31) - 1;

/// Appends a chunk, whose data are `parts` one after the other.
pub(crate) fn chunk(out: &mut Vec<u8>, name: &[u8; 4], parts: &[&[u8]]) -> Result<(), Error> {
    let length = parts.iter().map(|part| part.len()).sum::<usize>();
    let length = u32::try_from(length)
        .ok()
        .filter(|&length| length <= MAX_INTEGER)
        .ok_or(Error::InvalidInput("a chunk is above 2 GiB"))?;
    out.extend_from_slice(&length.to_be_bytes());
    let start = out.len();
    out.extend_from_slice(name);
    for part in parts {
        out.extend_from_slice(part);
    }
    let crc = crc32(&[&out[start..]]);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}

/// Whether the pixels may be written as gray ones, and as RGB ones.
pub(crate) fn allowed_colours(metadata: &Metadata) -> Result<(bool, bool), Error> {
    match metadata.icc.as_deref() {
        None => Ok((true, true)),
        // The colour space is in the header, of 128 bytes.
        Some(profile) => match profile.get(16..20).filter(|_| profile.len() > 128) {
            Some(b"GRAY") => Ok((true, false)),
            Some(b"RGB ") => Ok((false, true)),
            _ => Err(Error::InvalidInput("the ICC profile is not of RGB or gray")),
        },
    }
}

/// Appends the chunks of `metadata`, which all go before the palette and the pixels.
pub(crate) fn write_metadata(out: &mut Vec<u8>, metadata: &Metadata) -> Result<(), Error> {
    if let Some(Cicp {
        primaries,
        transfer,
        matrix,
        full_range,
    }) = metadata.cicp
    {
        if matrix != 0 {
            return Err(Error::InvalidInput("the cICP matrix is not 0"));
        }
        let data = [primaries, transfer, matrix, u8::from(full_range)];
        chunk(out, b"cICP", &[&data])?;
    }
    if let Some(display) = metadata.mastering_display {
        let [red, green, blue] = display.primaries;
        let mut data = Vec::new();
        for (x, y) in [red, green, blue, display.white] {
            data.extend_from_slice(&x.to_be_bytes());
            data.extend_from_slice(&y.to_be_bytes());
        }
        data.extend_from_slice(&integers(&[display.max_luminance, display.min_luminance])?);
        chunk(out, b"mDCV", &[&data])?;
    }
    if let Some(light) = metadata.content_light {
        let data = integers(&[light.max_content, light.max_frame_average])?;
        chunk(out, b"cLLI", &[&data])?;
    }
    if let Some(profile) = &metadata.icc {
        chunk(out, b"iCCP", &[b"ICC Profile\0\0", &compressed(profile)])?;
    }
    if let Some(c) = metadata.chromaticities {
        let points = [c.white, c.red, c.green, c.blue];
        let data = integers(points.map(|(x, y)| [x, y]).as_flattened())?;
        chunk(out, b"cHRM", &[&data])?;
    }
    if let Some(gamma) = metadata.gamma {
        if gamma == 0 {
            return Err(Error::InvalidInput("the gamma is 0"));
        }
        chunk(out, b"gAMA", &[&integers(&[gamma])?])?;
    }
    if let Some(intent) = metadata.srgb {
        if intent > 3 {
            return Err(Error::InvalidInput("the rendering intent is above 3"));
        }
        chunk(out, b"sRGB", &[&[intent]])?;
    }
    if let Some(resolution) = metadata.resolution {
        let data = integers(&[resolution.x, resolution.y])?;
        chunk(out, b"pHYs", &[&data, &[u8::from(resolution.per_metre)]])?;
    }
    if let Some(exif) = &metadata.exif {
        if !exif.starts_with(b"II*\0") && !exif.starts_with(b"MM\0*") {
            return Err(Error::InvalidInput(
                "the EXIF data have no TIFF header first",
            ));
        }
        chunk(out, b"eXIf", &[exif])?;
    }
    if let Some(xmp) = &metadata.xmp {
        if std::str::from_utf8(xmp).is_err() || xmp.contains(&0) {
            return Err(Error::InvalidInput("the XMP packet is not UTF-8 text"));
        }
        // Not compressed, so that other programs find it, as the XMP specification asks.
        chunk(out, b"iTXt", &[b"XML:com.adobe.xmp\0\0\0\0\0", xmp])?;
    }
    metadata
        .texts
        .iter()
        .try_for_each(|text| write_text(out, text))
}

fn write_text(out: &mut Vec<u8>, text: &Text) -> Result<(), Error> {
    let keyword = latin1(&text.keyword)
        .filter(|keyword| {
            (1..80).contains(&keyword.len())
                && !keyword.contains(&b'\n')
                && !keyword.starts_with(b" ")
                && !keyword.ends_with(b" ")
                && !keyword.windows(2).any(|pair| pair == b"  ")
        })
        .ok_or(Error::InvalidInput(
            "a text keyword is not 1 to 79 Latin-1 characters without useless spaces",
        ))?;
    let Text {
        text,
        language,
        translated_keyword,
        ..
    } = text;
    if text.contains('\0') || translated_keyword.contains('\0') {
        return Err(Error::InvalidInput("a text contains a null character"));
    }
    let tag = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    if !language.bytes().all(tag) {
        return Err(Error::InvalidInput("a text has a wrong language tag"));
    }
    let plain = language.is_empty() && translated_keyword.is_empty();
    if let Some(text) = latin1(text).filter(|_| plain) {
        let short = compressed(&text);
        return if short.len() + 1 < text.len() {
            chunk(out, b"zTXt", &[&keyword, &[0, 0], &short])
        } else {
            chunk(out, b"tEXt", &[&keyword, &[0], &text])
        };
    }
    let short = compressed(text.as_bytes());
    let (flag, text) = if short.len() < text.len() {
        (1, &short[..])
    } else {
        (0, text.as_bytes())
    };
    let (language, translated) = (language.as_bytes(), translated_keyword.as_bytes());
    let parts = [
        &keyword,
        &[0, flag, 0][..],
        language,
        &[0],
        translated,
        &[0],
        text,
    ];
    chunk(out, b"iTXt", &parts)
}

/// The Latin-1 bytes of a text of printable characters and line feeds.
fn latin1(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|character| match character {
            '\n' | ' '..='~' | '\u{A1}'..='\u{FF}' => u8::try_from(character).ok(),
            _ => None,
        })
        .collect()
}

fn compressed(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    heifer_deflate::encode(data, &mut out);
    out
}

fn integers(values: &[u32]) -> Result<Vec<u8>, Error> {
    if values.iter().any(|&value| value > MAX_INTEGER) {
        return Err(Error::InvalidInput("a metadata value is above 2^31 - 1"));
    }
    Ok(values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect())
}
