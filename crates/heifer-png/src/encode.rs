//! Encoding of images.

use heifer_deflate::{Level, adler32, encode_part, join_adler32};

use crate::filter::filter;
use crate::parallel::{for_each, threads};
use crate::reduce::{Format, Reduced, Source};
use crate::write_metadata::{MAX_INTEGER, allowed_colours, chunk, write_metadata};
use crate::{ColorType, Error, Image, Metadata, Sample, SampleData, Samples};

/// How much time to spend on smaller files. They are all lossless.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Speed {
    /// The fastest, for files that do not stay.
    Fastest,
    /// Fast, with files close to those of usual encoders.
    Fast,
    /// The default: smaller files than usual encoders, in less time.
    #[default]
    Medium,
    /// The smallest files, for those that are written once and read often.
    Slow,
}

/// How to write a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Time spent on smaller files.
    pub speed: Speed,
    /// What to write besides the pixels.
    pub metadata: Metadata,
    /// Threads to use at most; 0 uses every core. The file does not depend on it.
    pub max_threads: usize,
    /// How many times an animation plays; 0, the default, is for ever.
    pub plays: u32,
}

/// The first bytes of a file.
pub(crate) const SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
/// Bytes that a thread compresses at once.
pub(crate) const PART_BYTES: usize = 1 << 19;
/// Bytes that a match may refer to.
const WINDOW: usize = 1 << 15;

/// Encodes an RGBA image of 8 to 16 bits per sample. Depths between the two are extended to 16
/// bits.
pub fn encode<S: Sample>(image: &Image<S>, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    encode_source(image_source(image)?, options)
}

pub(crate) fn image_source<S: Sample>(image: &Image<S>) -> Result<Source<'_, S>, Error> {
    let bits = image.bit_depth;
    if S::depth(bits) != bits {
        return Err(Error::InvalidInput("8-bit samples of another depth"));
    }
    Ok(Source {
        width: image.width as usize,
        height: image.height as usize,
        channels: 4,
        bits: bits.into(),
        alpha: image.has_alpha,
        data: &image.data,
    })
}

/// Encodes an image of 1 to 4 channels.
pub fn encode_samples(samples: &Samples, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    fn encode<S: Sample>(
        samples: &Samples,
        bits: u32,
        data: &[S],
        options: &EncodeOptions,
    ) -> Result<Vec<u8>, Error> {
        encode_source(
            Source {
                width: samples.width as usize,
                height: samples.height as usize,
                channels: samples.channels.into(),
                bits,
                alpha: matches!(samples.channels, 2 | 4),
                data,
            },
            options,
        )
    }
    match &samples.data {
        SampleData::U8(data) => encode(samples, 8, data, options),
        SampleData::U16(data) => encode(samples, 16, data, options),
    }
}

fn encode_source<S: Sample>(
    source: Source<'_, S>,
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    check(&source)?;
    let mut out = SIGNATURE.to_vec();
    let search = options.speed != Speed::Fastest;
    let colours = allowed_colours(&options.metadata)?;
    let image = Reduced::new(source, colours, search, options.max_threads)?;
    let (width, height) = (source.width as u32, source.height as u32);
    write_header(&mut out, width, height, &image.format, &options.metadata)?;
    let filtered = filter(&image, options.speed, options.max_threads)?;
    drop(image);
    write_pixels(
        &mut out,
        &filtered,
        options.speed,
        options.max_threads,
        None,
    )?;
    chunk(&mut out, b"IEND", &[])?;
    Ok(out)
}

pub(crate) fn check<S>(source: &Source<'_, S>) -> Result<(), Error> {
    let sides = 1..=MAX_INTEGER as usize;
    if !sides.contains(&source.width) || !sides.contains(&source.height) {
        return Err(Error::InvalidInput("a side is not 1 to 2^31 - 1 pixels"));
    }
    if !(1..=4).contains(&source.channels) {
        return Err(Error::InvalidInput("not 1 to 4 channels"));
    }
    if !(8..=16).contains(&source.bits) {
        return Err(Error::InvalidInput("not 8 to 16 bits per sample"));
    }
    let samples = source.width as u64 * source.height as u64 * source.channels as u64;
    if source.data.len() as u64 != samples {
        return Err(Error::InvalidInput("the samples do not match the size"));
    }
    Ok(())
}

/// Appends all the chunks before the pixels.
pub(crate) fn write_header(
    out: &mut Vec<u8>,
    width: u32,
    height: u32,
    format: &Format,
    metadata: &Metadata,
) -> Result<(), Error> {
    let color = match format.color {
        ColorType::Gray => 0,
        ColorType::Rgb => 2,
        ColorType::Palette => 3,
        ColorType::GrayAlpha => 4,
        ColorType::Rgba => 6,
    };
    let size = [width, height].map(u32::to_be_bytes);
    let rest = [format.depth as u8, color, 0, 0, 0];
    chunk(out, b"IHDR", &[size.as_flattened(), &rest])?;
    write_metadata(out, metadata)?;
    if !format.palette.is_empty() {
        let colours: Vec<u8> = format
            .palette
            .iter()
            .flat_map(|c| [c[0], c[1], c[2]])
            .collect();
        chunk(out, b"PLTE", &[&colours])?;
        let alphas = format.palette.iter().map(|colour| colour[3]);
        let alphas: Vec<u8> = alphas.take_while(|&alpha| alpha != 255).collect();
        if !alphas.is_empty() {
            chunk(out, b"tRNS", &[&alphas])?;
        }
    }
    if let Some(key) = format.key {
        let samples = if format.color == ColorType::Gray {
            1
        } else {
            3
        };
        chunk(
            out,
            b"tRNS",
            &[key.map(u16::to_be_bytes)[..samples].as_flattened()],
        )?;
    }
    Ok(())
}

/// Appends the filtered rows as `IDAT` chunks, or as `fdAT` chunks numbered from `sequence` on, one
/// for each part. The parts do not depend on the number of threads.
pub(crate) fn write_pixels(
    out: &mut Vec<u8>,
    filtered: &[u8],
    speed: Speed,
    max_threads: usize,
    sequence: Option<u32>,
) -> Result<(), Error> {
    let write = |out: &mut Vec<u8>, index: usize, parts: [&[u8]; 2]| match sequence {
        None => chunk(out, b"IDAT", &parts),
        Some(sequence) => {
            let number = (sequence + index as u32).to_be_bytes();
            chunk(out, b"fdAT", &[&number, parts[0], parts[1]])
        }
    };
    // The zlib header says the size of the window and how much time was spent.
    let (level, header) = match speed {
        Speed::Fastest => (Level::Fastest, [0x78, 0x01]),
        Speed::Fast => (Level::Fast, [0x78, 0x5E]),
        Speed::Medium => (Level::Medium, [0x78, 0x9C]),
        Speed::Slow => (Level::Slow, [0x78, 0xDA]),
    };
    let count = filtered.len().div_ceil(PART_BYTES);
    let mut parts = vec![(Vec::new(), 0); count];
    for_each(
        threads(max_threads, count, filtered.len() / 3),
        parts.iter_mut().enumerate(),
        || (),
        |(), (index, (part, checksum))| {
            let start = index * PART_BYTES;
            let end = filtered.len().min(start + PART_BYTES);
            let before = start.min(WINDOW);
            let input = &filtered[start - before..end];
            let mut data = Vec::new();
            if index == 0 {
                data.extend_from_slice(&header);
            }
            encode_part(input, before, index + 1 == count, level, &mut data);
            *checksum = adler32(&input[before..]);
            if index + 1 == count {
                // The checksum of the whole goes at its end.
                *part = data;
                return Ok(());
            }
            write(part, index, [&data, &[]])
        },
    )?;
    out.reserve(parts.iter().map(|(part, _)| part.len() + 32).sum());
    let mut whole = 1;
    for (index, (part, checksum)) in parts.iter().enumerate() {
        let length = PART_BYTES.min(filtered.len() - index * PART_BYTES);
        whole = join_adler32(whole, *checksum, length);
        if index + 1 == count {
            write(out, index, [part, &whole.to_be_bytes()])?;
        } else {
            out.extend_from_slice(part);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cicp, Resolution, Text};

    const SPEEDS: [Speed; 4] = [Speed::Fastest, Speed::Fast, Speed::Medium, Speed::Slow];

    /// The chunks of a file.
    fn chunks(file: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut rest = file.strip_prefix(&SIGNATURE).unwrap();
        let mut chunks = Vec::new();
        while !rest.is_empty() {
            let (length, others) = rest.split_first_chunk::<4>().unwrap();
            let (name, others) = others.split_first_chunk::<4>().unwrap();
            let (data, others) = others.split_at(u32::from_be_bytes(*length) as usize);
            let (crc, others) = others.split_first_chunk::<4>().unwrap();
            assert_eq!(*crc, crate::crc::crc32(&[name, data]).to_be_bytes());
            chunks.push((*name, data));
            rest = others;
        }
        chunks
    }

    fn data<'a>(chunks: &[([u8; 4], &'a [u8])], name: &[u8; 4]) -> Option<&'a [u8]> {
        chunks.iter().find(|chunk| chunk.0 == *name).map(|c| c.1)
    }

    /// A simple reader, straight from the specification: the depth and colour type of the file,
    /// and its pixels as RGBA samples of 16 bits.
    fn read(file: &[u8]) -> ((u8, u8), Vec<[u16; 4]>) {
        let chunks = chunks(file);
        let header = data(&chunks, b"IHDR").unwrap();
        let side = |at: usize| u32::from_be_bytes(*header[at..].first_chunk().unwrap()) as usize;
        let (width, height, depth, color) = (side(0), side(4), header[8], header[9]);
        let bits = usize::from(depth);
        let channels = [1, 0, 3, 1, 2, 0, 4][usize::from(color)];
        let left = (channels * bits).div_ceil(8);
        let length = (width * channels * bits).div_ceil(8) + 1;
        let stream: Vec<u8> = chunks
            .iter()
            .filter(|chunk| chunk.0 == *b"IDAT")
            .flat_map(|chunk| chunk.1)
            .copied()
            .collect();
        let mut rows = heifer_deflate::decode_to_vec(&stream, length * height).unwrap();
        assert_eq!(rows.len(), length * height);
        assert!(stream.ends_with(&adler32(&rows).to_be_bytes()));
        let palette = data(&chunks, b"PLTE")
            .unwrap_or_default()
            .as_chunks::<3>()
            .0;
        let clear = data(&chunks, b"tRNS").unwrap_or_default();
        let key: Vec<u16> = clear
            .chunks(2)
            .map(|c| u16::from_be_bytes([c[0], *c.last().unwrap()]))
            .collect();
        let mut pixels = Vec::new();
        for y in 0..height {
            let (before, row) = rows.split_at_mut(y * length);
            let above = |at: usize| {
                if y == 0 {
                    0
                } else {
                    before[(y - 1) * length + at]
                }
            };
            for at in 1..length {
                let (a, c) = if at > left {
                    (row[at - left], above(at - left))
                } else {
                    (0, 0)
                };
                let b = above(at);
                let guess = i32::from(a) + i32::from(b) - i32::from(c);
                let nearest = [a, b, c]
                    .into_iter()
                    .min_by_key(|&v| guess.abs_diff(v.into()));
                row[at] = row[at].wrapping_add(match row[0] {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                    _ => nearest.unwrap(),
                });
            }
            let sample = |at: usize| -> u16 {
                match bits {
                    16 => u16::from_be_bytes([row[1 + 2 * at], row[2 + 2 * at]]),
                    _ => {
                        u16::from(row[1 + at * bits / 8] >> (8 - bits - at * bits % 8))
                            & ((1 << bits) - 1)
                    }
                }
            };
            for x in 0..width {
                let own: Vec<u16> = (0..channels).map(|c| sample(x * channels + c)).collect();
                if color == 3 {
                    let index = usize::from(own[0]);
                    let [r, g, b] = palette[index];
                    let a = clear.get(index).copied().unwrap_or(255);
                    pixels.push([r, g, b, a].map(|v| u16::from(v) * 257));
                    continue;
                }
                let full = ((1u32 << bits) - 1) as u16;
                let alpha = if clear.is_empty() || key != own {
                    full
                } else {
                    0
                };
                let pixel = match own[..] {
                    [g] => [g, g, g, alpha],
                    [g, a] => [g, g, g, a],
                    [r, g, b] => [r, g, b, alpha],
                    _ => [own[0], own[1], own[2], own[3]],
                };
                pixels.push(pixel.map(|v| v * (65535 / full)));
            }
        }
        ((depth, color), pixels)
    }

    /// Encodes RGBA pixels of 16 bits in every way, and checks them. Gives the depth and the colour
    /// type of the default speed.
    fn check(width: u32, pixels: &[[u16; 4]]) -> (u8, u8) {
        let height = pixels.len() as u32 / width;
        let image = Image::new(width, height, 16, true, pixels.as_flattened().to_vec());
        let mut kind = (0, 0);
        for speed in SPEEDS {
            let options = |max_threads| EncodeOptions {
                speed,
                max_threads,
                ..Default::default()
            };
            let file = encode(&image, &options(1)).unwrap();
            for threads in [0, 2, 3] {
                assert!(encode(&image, &options(threads)).unwrap() == file);
            }
            let (found, decoded) = read(&file);
            assert!(decoded == pixels, "{speed:?} {width}x{height}");
            if speed == Speed::Medium {
                kind = found;
            }
        }
        kind
    }

    fn noise() -> impl FnMut(u32) -> u16 {
        let mut state = 1u32;
        move |most| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 16) % most) as u16
        }
    }

    /// Makes a pixel from numbers below any limit.
    type Pixel<'a> = &'a dyn Fn(&mut dyn FnMut(u32) -> u16) -> [u16; 4];

    #[test]
    fn the_smallest_format_is_found() {
        let mut random = noise();
        let mut pixels = |pixel: Pixel<'_>| -> Vec<[u16; 4]> {
            (0..67 * 61).map(|_| pixel(&mut random)).collect()
        };
        let gray = |g: u16| [g, g, g, 65535];
        let cases: [(Pixel<'_>, (u8, u8)); 12] = [
            (&|r| gray(r(2) * 65535), (1, 0)),
            (&|r| gray(r(4) * 21845), (2, 0)),
            (&|r| gray(r(16) * 4369), (4, 0)),
            (&|r| gray(r(256) * 257), (8, 0)),
            (&|r| gray(r(65536)), (16, 0)),
            // Sixteen shades out of 256 are a palette.
            (&|r| gray((r(16) + 100) * 257), (4, 3)),
            (&|r| [r(5) * 257, 7 * 257, 0, r(3) * 257], (4, 3)),
            (&|r| [r(256) * 257, r(256) * 257, 0, 65535], (8, 2)),
            (&|r| [r(256), 1, 0, 65535], (16, 2)),
            (&|r| [r(256) * 257, r(256) * 257, 0, r(256) * 257], (8, 6)),
            (&|r| [r(256) * 257, r(256) * 257, 0, r(65536)], (16, 6)),
            (
                &|r| {
                    let g = r(256) * 257;
                    [g, g, g, r(256) * 257]
                },
                (8, 4),
            ),
        ];
        for (index, (pixel, kind)) in cases.into_iter().enumerate() {
            assert_eq!(check(67, &pixels(pixel)), kind, "{index}");
        }
    }

    #[test]
    fn small_images_have_no_large_palette() {
        let mut random = noise();
        let mut kind = |side: u32| {
            let pixels: Vec<_> = (0..side * side)
                .map(|_| [random(16) * 4369, random(16) * 4369, 0, 65535])
                .collect();
            check(side, &pixels)
        };
        assert_eq!((kind(16), kind(80)), ((8, 2), (8, 3)));
    }

    #[test]
    fn alpha_that_does_not_count_changes_nothing() {
        let mut random = noise();
        let mut data: Vec<u16> = (0..64 * 64 * 4).map(|_| random(256) * 257).collect();
        let file = |data: &[u16]| {
            let image = Image::new(64, 64, 16, false, data.to_vec());
            encode(&image, &EncodeOptions::default()).unwrap()
        };
        let before = file(&data);
        data.iter_mut()
            .skip(3)
            .step_by(4)
            .for_each(|alpha| *alpha = 3);
        assert!(file(&data) == before);
    }

    #[test]
    fn a_colour_replaces_alpha_only_when_it_is_exact() {
        let mut random = noise();
        let mut pixels: Vec<[u16; 4]> = (0..80 * 50)
            .map(|at| match at % 5 {
                0 => [257, 514, 771, 0],
                _ => [random(256) * 257, random(256) * 257, 257 * 9, 65535],
            })
            .collect();
        assert_eq!(check(80, &pixels), (8, 2));
        // An opaque pixel of this colour, then a second transparent colour.
        pixels[1] = [257, 514, 771, 65535];
        assert_eq!(check(80, &pixels), (8, 6));
        pixels[1] = [257, 514, 772, 0];
        assert_eq!(check(80, &pixels), (16, 6));
        pixels[1] = [257, 514, 0, 0];
        assert_eq!(check(80, &pixels), (8, 6));
    }

    #[test]
    fn sizes_and_ends_of_parts() {
        let mut random = noise();
        for width in 1..=18 {
            for height in [1, 2, 5] {
                let pixels: Vec<_> = (0..width * height)
                    .map(|_| [random(3) * 7, 5, 9, 65535])
                    .collect();
                check(width, &pixels);
            }
        }
        // Rows of 4 bytes per pixel, after the byte of the filter.
        for more in 0..3 {
            let width = (PART_BYTES as u32 - 5) / 4 + more;
            let pixels: Vec<_> = (0..width)
                .map(|x| {
                    [
                        x as u16 / 256 * 257,
                        (x as u16 & 255) * 257,
                        random(9) * 257,
                        257 * random(256),
                    ]
                })
                .collect();
            check(width, &pixels);
        }
        let pixels: Vec<_> = (0..700 * 500u32)
            .map(|at| [at as u16, random(4), 1, 65535])
            .collect();
        check(700, &pixels);
    }

    #[test]
    fn channels_and_depths() {
        let options = EncodeOptions::default();
        for channels in 1..=4 {
            let samples: Vec<u16> = (0..channels * 30 * 20).map(|at| (at * at) as u16).collect();
            let image = Samples::new(30, 20, channels as u8, SampleData::U16(samples.clone()));
            let (_, pixels) = read(&encode_samples(&image, &options).unwrap());
            for (pixel, own) in pixels.iter().zip(samples.chunks(channels)) {
                let expected = match *own {
                    [g] => [g, g, g, 65535],
                    [g, a] => [g, g, g, a],
                    [r, g, b] => [r, g, b, 65535],
                    _ => [own[0], own[1], own[2], own[3]],
                };
                assert_eq!(*pixel, expected);
            }
        }
        // Lower depths take their own highest bits, and alpha that does not count is dropped.
        let image = Image::new(1, 1, 10, false, vec![0x3FF_u16, 0x201, 0, 5]);
        let (kind, pixels) = read(&encode(&image, &options).unwrap());
        assert_eq!((kind, pixels[0]), ((16, 2), [0xFFFF, 0x8060, 0, 0xFFFF]));
        let image = Image::new(1, 1, 12, true, vec![0xABC_u16, 0, 0, 0xFFF]);
        assert_eq!(
            read(&encode(&image, &options).unwrap()).1[0],
            [0xABCA, 0, 0, 0xFFFF]
        );
    }

    #[test]
    fn wrong_images_are_errors() {
        let options = EncodeOptions::default();
        let samples = |width, height, channels, length| {
            let data = SampleData::U8(vec![0; length]);
            encode_samples(&Samples::new(width, height, channels, data), &options).is_err()
        };
        assert!(!samples(2, 3, 1, 6));
        assert!(samples(0, 3, 1, 0) && samples(3, 0, 1, 0) && samples(1 << 31, 1, 1, 6));
        assert!(
            samples(2, 3, 1, 5)
                && samples(2, 3, 1, 7)
                && samples(2, 3, 5, 30)
                && samples(2, 3, 0, 0)
        );
        assert!(samples(u32::MAX >> 1, u32::MAX >> 1, 4, 6));
        let image = |bits, value: u16| {
            encode(&Image::new(1, 1, bits, true, vec![value; 4]), &options).is_err()
        };
        assert!(!image(8, 255) && image(8, 256) && image(10, 1024) && image(7, 0) && image(17, 0));
        assert!(encode(&Image::new(1, 1, 10, true, vec![0u8; 4]), &options).is_err());
    }

    #[test]
    fn metadata() {
        let image = Image::filled_samples(4, 4, 8, [1u8, 2, 3, 4]);
        let write = |change: &dyn Fn(&mut Metadata)| {
            let mut options = EncodeOptions::default();
            change(&mut options.metadata);
            encode(&image, &options)
        };
        let text = |keyword: &str, text: &str, language: &str| Text {
            keyword: keyword.into(),
            text: text.into(),
            language: language.into(),
            translated_keyword: String::new(),
        };
        let mut profile = vec![0; 200];
        profile[16..20].copy_from_slice(b"RGB ");
        let file = write(&|metadata| {
            metadata.icc = Some(profile.clone());
            metadata.cicp = Some(Cicp {
                primaries: 12,
                transfer: 13,
                matrix: 0,
                full_range: true,
            });
            metadata.gamma = Some(45455);
            metadata.srgb = Some(1);
            metadata.resolution = Some(Resolution {
                x: 2835,
                y: 2836,
                per_metre: true,
            });
            metadata.exif = Some(b"MM\0*\0\0\0\x08\0\0".to_vec());
            metadata.xmp = Some(b"<x/>".to_vec());
            metadata.texts = vec![
                text("Title", "caf\u{E9}", ""),
                text("Comment", &"heifer ".repeat(50), ""),
                text("Author", "\u{4F60}", ""),
                text("Note", "hello", "en-GB"),
            ];
        })
        .unwrap();
        let chunks = chunks(&file);
        let names: Vec<_> = chunks
            .iter()
            .map(|(name, _)| str::from_utf8(name).unwrap())
            .collect();
        assert_eq!(
            names.join(" "),
            "IHDR cICP iCCP gAMA sRGB pHYs eXIf iTXt tEXt zTXt iTXt iTXt PLTE IDAT IEND"
        );
        assert_eq!(data(&chunks, b"cICP").unwrap(), [12, 13, 0, 1]);
        assert_eq!(data(&chunks, b"gAMA").unwrap(), 45455u32.to_be_bytes());
        assert_eq!(data(&chunks, b"tEXt").unwrap(), b"Title\0caf\xE9");
        assert_eq!(
            data(&chunks, b"iTXt").unwrap(),
            b"XML:com.adobe.xmp\0\0\0\0\0<x/>"
        );
        assert_eq!(chunks[10].1, "Author\0\0\0\0\0\u{4F60}".as_bytes());
        assert_eq!(chunks[11].1, b"Note\0\0\0en-GB\0\0hello");
        let icc = data(&chunks, b"iCCP")
            .unwrap()
            .strip_prefix(b"ICC Profile\0\0")
            .unwrap();
        assert_eq!(heifer_deflate::decode_to_vec(icc, 1000).unwrap(), profile);

        let long = "k".repeat(80);
        for keyword in ["", " a", "a ", "a  b", "a\nb", "\u{4F60}", &long] {
            assert!(write(&|metadata| metadata.texts = vec![text(keyword, "", "")]).is_err());
        }
        assert!(write(&|metadata| metadata.texts = vec![text("a", "\0", "")]).is_err());
        assert!(write(&|metadata| metadata.texts = vec![text("a", "", "en GB")]).is_err());
        assert!(write(&|metadata| metadata.gamma = Some(0)).is_err());
        assert!(write(&|metadata| metadata.gamma = Some(1 << 31)).is_err());
        assert!(write(&|metadata| metadata.srgb = Some(4)).is_err());
        assert!(write(&|metadata| metadata.exif = Some(b"Exif\0\0".to_vec())).is_err());
        assert!(write(&|metadata| metadata.xmp = Some(vec![0xFF])).is_err());
        assert!(write(&|metadata| metadata.icc = Some(vec![0; 10])).is_err());
    }

    #[test]
    fn a_profile_limits_the_colour_types() {
        let encode = |space: &[u8; 4], pixel: [u8; 4], speed| {
            let mut options = EncodeOptions {
                speed,
                ..Default::default()
            };
            let mut profile = vec![0; 200];
            profile[16..20].copy_from_slice(space);
            options.metadata.icc = Some(profile);
            encode(&Image::filled_samples(9, 9, 8, pixel), &options).map(|file| read(&file).0.1)
        };
        for speed in SPEEDS {
            assert_eq!(encode(b"GRAY", [7, 7, 7, 255], speed), Ok(0));
            assert_ne!(encode(b"RGB ", [0, 0, 0, 255], speed), Ok(0));
            assert!(encode(b"GRAY", [7, 7, 8, 255], speed).is_err());
            assert!(encode(b"CMYK", [7, 7, 7, 255], speed).is_err());
        }
    }
}
