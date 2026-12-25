//! Decoding of what a file says besides its pixels.

use heifer_deflate::decode_to_vec;

use crate::chunks::Chunk;
use crate::decode::Png;
use crate::{
    Chromaticities, Cicp, ContentLight, Error, MasteringDisplay, Metadata, Resolution, Text,
};

/// The most memory that the metadata of a file may take, in bytes.
const MOST: usize = 1 << 28;

pub(crate) fn read_metadata(file: &[u8]) -> Result<Metadata, Error> {
    let mut metadata = Metadata::default();
    let mut room = MOST;
    let mut before_image = true;
    for chunk in Png::header(file)?.chunks {
        match &chunk.name {
            b"IEND" => break,
            b"IDAT" => before_image = false,
            // Damaged chunks are left out.
            _ => _ = metadata.read(&chunk, before_image, &mut room),
        }
    }
    Ok(metadata)
}

impl Metadata {
    /// Reads a chunk, or gives `None` if it is unknown, damaged or larger than `room`. The first
    /// chunk of a kind wins.
    fn read(&mut self, chunk: &Chunk<'_>, before_image: bool, room: &mut usize) -> Option<()> {
        let data = chunk.data;
        let checked = || chunk.check().ok();
        match &chunk.name {
            // After the pixels, it is too late to say what their colours are.
            b"iCCP" | b"cICP" | b"sRGB" | b"gAMA" | b"cHRM" | b"mDCV" | b"cLLI"
                if !before_image => {}
            b"iCCP" if self.icc.is_none() => {
                checked()?;
                // Many profiles have a name that is not in Latin-1.
                let (name, data) = until_zero(data)?;
                if !(1..80).contains(&name.len()) {
                    return None;
                }
                self.icc = Some(unpack(data.strip_prefix(&[0])?, room)?);
            }
            b"cICP" if self.cicp.is_none() => {
                checked()?;
                let &[primaries, transfer, matrix, range @ (0 | 1)] = data else {
                    return None;
                };
                self.cicp = Some(Cicp {
                    primaries,
                    transfer,
                    matrix,
                    full_range: range == 1,
                });
            }
            b"sRGB" if self.srgb.is_none() => {
                checked()?;
                let &[intent @ 0..=3] = data else {
                    return None;
                };
                self.srgb = Some(intent);
            }
            b"gAMA" if self.gamma.is_none() => {
                checked()?;
                let [gamma] = numbers(data)?;
                self.gamma = (gamma > 0).then_some(gamma);
            }
            b"cHRM" if self.chromaticities.is_none() => {
                checked()?;
                let [a, b, c, d, e, f, g, h] = numbers(data)?;
                self.chromaticities = Some(Chromaticities {
                    white: (a, b),
                    red: (c, d),
                    green: (e, f),
                    blue: (g, h),
                });
            }
            b"mDCV" if self.mastering_display.is_none() => {
                checked()?;
                let (points, luminances) = data.split_first_chunk::<16>()?;
                let [r, g, b, white] = std::array::from_fn(|index| {
                    let [a, b, c, d] = points.as_chunks::<4>().0[index];
                    (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]))
                });
                let [max_luminance, min_luminance] = numbers(luminances)?;
                self.mastering_display = Some(MasteringDisplay {
                    primaries: [r, g, b],
                    white,
                    max_luminance,
                    min_luminance,
                });
            }
            b"cLLI" if self.content_light.is_none() => {
                checked()?;
                let [max_content, max_frame_average] = numbers(data)?;
                self.content_light = Some(ContentLight {
                    max_content,
                    max_frame_average,
                });
            }
            b"pHYs" if self.resolution.is_none() => {
                checked()?;
                let (&unit @ (0 | 1), sizes) = data.split_last()? else {
                    return None;
                };
                let [x, y] = numbers(sizes)?;
                self.resolution = (x > 0 && y > 0).then_some(Resolution {
                    x,
                    y,
                    per_metre: unit == 1,
                });
            }
            b"eXIf" if self.exif.is_none() => {
                checked()?;
                // Some writers keep the prefix that JPEG files need.
                let data = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
                if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
                    self.exif = Some(copy(data, room)?);
                }
            }
            b"tEXt" => {
                checked()?;
                let (keyword, text) = keyword(data, room)?;
                self.add(Text {
                    text: latin1(text, room)?,
                    keyword,
                    ..Text::default()
                });
            }
            b"zTXt" => {
                checked()?;
                let (keyword, text) = keyword(data, room)?;
                let text = unpack(text.strip_prefix(&[0])?, room)?;
                self.add(Text {
                    text: latin1(&text, room)?,
                    keyword,
                    ..Text::default()
                });
            }
            b"iTXt" => {
                checked()?;
                let (keyword, rest) = keyword(data, room)?;
                let (compression, rest) = rest.split_first_chunk::<2>()?;
                let (language, rest) = until_zero(rest)?;
                let (translated, text) = until_zero(rest)?;
                let xmp = keyword == "XML:com.adobe.xmp";
                if xmp && self.xmp.is_some() {
                    return None;
                }
                let text = match compression {
                    [0, _] => copy(text, room)?,
                    [1, 0] => unpack(text, room)?,
                    _ => return None,
                };
                let text = String::from_utf8(text).ok()?;
                if xmp {
                    self.xmp = Some(text.into_bytes());
                } else {
                    self.add(Text {
                        keyword,
                        text,
                        language: String::from_utf8(copy(language, room)?).ok()?,
                        translated_keyword: String::from_utf8(copy(translated, room)?).ok()?,
                    });
                }
            }
            _ => {}
        }
        Some(())
    }

    /// Adds a text, unless it has the zeros that end texts.
    fn add(&mut self, text: Text) {
        if !text.text.contains('\0') {
            self.texts.push(text);
        }
    }
}

/// Takes `size` bytes of `room`.
fn take(room: &mut usize, size: usize) -> Option<()> {
    *room = room.checked_sub(size)?;
    Some(())
}

fn copy(data: &[u8], room: &mut usize) -> Option<Vec<u8>> {
    take(room, data.len())?;
    Some(data.to_vec())
}

fn unpack(data: &[u8], room: &mut usize) -> Option<Vec<u8>> {
    let Ok(unpacked) = decode_to_vec(data, *room) else {
        // Data in vain cost time too, up to 1032 times their size: without this, a file full of
        // them would take minutes.
        *room -= data.len().saturating_mul(1032).min(*room) / 2;
        return None;
    };
    take(room, unpacked.len())?;
    Some(unpacked)
}

fn latin1(text: &[u8], room: &mut usize) -> Option<String> {
    let size = text.iter().map(|&byte| char::from(byte).len_utf8()).sum();
    take(room, size)?;
    Some(text.iter().map(|&byte| char::from(byte)).collect())
}

fn until_zero(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = data.iter().position(|&byte| byte == 0)?;
    Some((&data[..end], &data[end + 1..]))
}

/// Splits the keyword that starts a text chunk from what follows.
fn keyword<'a>(data: &'a [u8], room: &mut usize) -> Option<(String, &'a [u8])> {
    let (keyword, rest) = until_zero(data)?;
    let valid = (1..80).contains(&keyword.len())
        && keyword
            .iter()
            .all(|&byte| matches!(byte, 32..=126 | 161..=255));
    if !valid {
        return None;
    }
    take(room, size_of::<Text>())?;
    Some((latin1(keyword, room)?, rest))
}

/// Reads exactly `N` integers, of 31 bits like all those of PNG.
fn numbers<const N: usize>(data: &[u8]) -> Option<[u32; N]> {
    let (numbers, []) = data.as_chunks::<4>() else {
        return None;
    };
    let numbers = <&[[u8; 4]; N]>::try_from(numbers).ok()?;
    let numbers = numbers.map(u32::from_be_bytes);
    numbers
        .iter()
        .all(|&number| number < 1 << 31)
        .then_some(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunks::tests::file;
    use crate::decode::tests::{header, zlib};

    /// The metadata of a file with these chunks before and after its image.
    fn read(before: &[(&[u8; 4], &[u8])], after: &[(&[u8; 4], &[u8])]) -> Metadata {
        let header = header(1, 1, 8, 0, 0);
        let start: [(&[u8; 4], &[u8]); 1] = [(b"IHDR", &header)];
        let image: [(&[u8; 4], &[u8]); 1] = [(b"IDAT", b"")];
        read_metadata(&file(&[&start, before, &image, after].concat())).unwrap()
    }

    #[test]
    fn colours() {
        let icc = ["Écran\0\0".as_bytes(), &zlib(b"profile")].concat();
        let chromaticities: Vec<u8> = (1..9u32).flat_map(u32::to_be_bytes).collect();
        let display: Vec<u8> = (1..13u16).flat_map(u16::to_be_bytes).collect();
        let chunks: [(&[u8; 4], &[u8]); 8] = [
            (b"iCCP", &icc),
            (b"cICP", &[9, 16, 0, 1]),
            (b"sRGB", &[2]),
            (b"sRGB", &[3]),
            (b"gAMA", &45455u32.to_be_bytes()),
            (b"cHRM", &chromaticities),
            (b"mDCV", &display),
            (b"cLLI", &[0, 0, 1, 0, 0, 0, 0, 9]),
        ];
        let expected = Metadata {
            icc: Some(b"profile".to_vec()),
            cicp: Some(Cicp {
                primaries: 9,
                transfer: 16,
                matrix: 0,
                full_range: true,
            }),
            srgb: Some(2),
            gamma: Some(45455),
            chromaticities: Some(Chromaticities {
                white: (1, 2),
                red: (3, 4),
                green: (5, 6),
                blue: (7, 8),
            }),
            mastering_display: Some(MasteringDisplay {
                primaries: [(1, 2), (3, 4), (5, 6)],
                white: (7, 8),
                max_luminance: 9 << 16 | 10,
                min_luminance: 11 << 16 | 12,
            }),
            content_light: Some(ContentLight {
                max_content: 256,
                max_frame_average: 9,
            }),
            ..Metadata::default()
        };
        assert_eq!(read(&chunks, &[]), expected);
        assert_eq!(read(&[], &chunks), Metadata::default());
    }

    #[test]
    fn texts() {
        let compressed = [b"Comment\0\0", &zlib(b"caf\xE9")[..]].concat();
        let xmp = [b"XML:com.adobe.xmp\0\x01\0\0\0", &zlib(b"<x/>")[..]].concat();
        let chunks: [(&[u8; 4], &[u8]); 6] = [
            (b"tEXt", b"Title\0\xA9 me"),
            (b"zTXt", &compressed),
            (b"iTXt", b"Author\0\0\0fr\0Auteur\0\xE2\x82\xAC"),
            (b"iTXt", &xmp),
            (b"eXIf", b"II*\0rest"),
            (b"pHYs", &[0, 0, 0, 3, 0, 0, 0, 4, 1]),
        ];
        let text = |keyword: &str, text: &str| Text {
            keyword: keyword.into(),
            text: text.into(),
            ..Text::default()
        };
        let author = Text {
            language: "fr".into(),
            translated_keyword: "Auteur".into(),
            ..text("Author", "€")
        };
        let expected = Metadata {
            texts: vec![text("Title", "© me"), text("Comment", "café"), author],
            xmp: Some(b"<x/>".to_vec()),
            exif: Some(b"II*\0rest".to_vec()),
            resolution: Some(Resolution {
                x: 3,
                y: 4,
                per_metre: true,
            }),
            ..Metadata::default()
        };
        assert_eq!(read(&chunks, &[]), expected);
        assert_eq!(read(&[], &chunks), expected);
        let prefixed = read(&[(b"eXIf", b"Exif\0\0MM\0*rest")], &[]);
        assert_eq!(prefixed.exif, Some(b"MM\0*rest".to_vec()));
    }

    #[test]
    fn damaged_chunks_are_left_out() {
        let long = [&[b'a'; 80][..], b"\0text"].concat();
        let chunks: [(&[u8; 4], &[u8]); 23] = [
            (b"iCCP", b"name\0\0damaged"),
            (b"iCCP", b"name"),
            (b"cICP", &[1, 13, 0, 2]),
            (b"cICP", &[1, 13, 0]),
            (b"sRGB", &[4]),
            (b"gAMA", &[0; 4]),
            (b"gAMA", &[255; 4]),
            (b"gAMA", &[1; 5]),
            (b"cHRM", &[0; 31]),
            (b"mDCV", &[0; 23]),
            (b"cLLI", &[0; 9]),
            (b"pHYs", &[1, 1, 1, 1, 1, 1, 1, 1, 2]),
            (b"pHYs", &[0, 0, 0, 0, 1, 1, 1, 1, 1]),
            (b"eXIf", b"nothing"),
            (b"eXIf", b"II\0*"),
            (b"eXIf", b"Exif\0\0"),
            (b"iTXt", b"XML:com.adobe.xmp\0\0\0\0\0\xFF"),
            (b"tEXt", b"no end"),
            (b"tEXt", b"\0no keyword"),
            (b"tEXt", &long),
            (b"tEXt", b"key\0zero\0"),
            (b"zTXt", b"key\0\x01"),
            (b"iTXt", b"key\0\0\0\0\0\xFF"),
        ];
        assert_eq!(read(&chunks, &[]), Metadata::default());

        let mut file = file(&[
            (b"IHDR", &header(1, 1, 8, 0, 0)),
            (b"sRGB", &[1]),
            (b"gAMA", &[0, 0, 0, 1]),
        ]);
        let last = file.len() - 1;
        assert_eq!(read_metadata(&file).unwrap().gamma, Some(1));
        file[last] ^= 1;
        let metadata = read_metadata(&file).unwrap();
        assert_eq!((metadata.srgb, metadata.gamma), (Some(1), None));
        assert_eq!(read_metadata(&file[..last]).unwrap(), metadata);
    }

    #[test]
    fn memory_is_shared() {
        let mut metadata = Metadata::default();
        let bomb = [b"key\0\0", &zlib(&[b'a'; 1000])[..]].concat();
        let file = file(&[(b"zTXt", &bomb), (b"tEXt", b"key\0text")]);
        let mut chunks = crate::chunks::Chunks::new(&file).unwrap();
        let (bomb, small) = (chunks.next().unwrap(), chunks.next().unwrap());
        // Each time, the text before its conversion, and the text itself.
        let text = size_of::<Text>() + 3;
        let mut room = 2 * (text + 2000) + text + 4;
        for _ in 0..2 {
            assert!(metadata.read(&bomb, true, &mut room).is_some());
        }
        let mut enough = room;
        assert!(metadata.read(&small, true, &mut enough).is_some());
        assert_eq!(enough, 0);
        for _ in 0..9 {
            assert!(metadata.read(&bomb, true, &mut room).is_none());
        }
        assert!(metadata.read(&small, true, &mut room).is_none());
        assert_eq!(metadata.texts.len(), 3);
    }
}
