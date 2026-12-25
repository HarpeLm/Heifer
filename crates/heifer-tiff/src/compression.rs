//! Strip and tile compression: dispatch, and PackBits.

use std::borrow::Cow;

use heifer_jpeg::abbreviated as jpeg;
use heifer_webp_dec::container::{Bitstream, WebpFile};
use heifer_webp_dec::vp8;

use crate::error::Error;
use crate::tags::Compression;
use crate::{fax, lzma, lzw, old_jpeg, zstd};

/// What some compressions need to know beyond their input.
pub(crate) struct Context<'a> {
    pub(crate) compression: Compression,
    /// Fill order 2: the bits of each byte are stored in reverse.
    pub(crate) reversed: bool,
    /// Pixels per row.
    pub(crate) width: usize,
    /// Interleaved samples per pixel.
    pub(crate) channels: usize,
    pub(crate) two_dimensional: bool,
    pub(crate) jpeg_tables: &'a jpeg::Tables,
    /// What to add before the data of old JPEG files.
    pub(crate) old_jpeg: Option<&'a old_jpeg::Header>,
    /// Convert the YCbCr samples of JPEG data to RGB.
    pub(crate) jpeg_rgb: bool,
}

/// Fills `out` with the content of a strip or tile.
pub(crate) fn decompress(context: &Context<'_>, input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    // JPEG has its own bit order. The other codings read the reversed bytes.
    let jpeg = matches!(
        context.compression,
        Compression::Jpeg | Compression::OldJpeg
    );
    let input = if context.reversed && !jpeg {
        Cow::Owned(input.iter().map(|byte| byte.reverse_bits()).collect())
    } else {
        Cow::Borrowed(input)
    };
    let fax = |coding, out| fax::decode(&input, coding, context.width, out);
    match context.compression {
        Compression::None => {
            let bytes = input.get(..out.len()).ok_or(Error::Decompression)?;
            out.copy_from_slice(bytes);
            Ok(())
        }
        Compression::PackBits => decode_packbits(&input, out),
        Compression::Lzw => lzw::decode(&input, out),
        Compression::Deflate => {
            heifer_deflate::decode(&input, out).map_err(|_| Error::Decompression)
        }
        Compression::Lzma => lzma::decode(&input, out),
        Compression::Zstd => zstd::decode(&input, out),
        Compression::CcittRle => fax(fax::Coding::Rows, out),
        Compression::Group3 => fax(
            fax::Coding::Group3 {
                two_dimensional: context.two_dimensional,
            },
            out,
        ),
        Compression::Group4 => fax(fax::Coding::Group4, out),
        Compression::Jpeg | Compression::OldJpeg => {
            let input = if let Some(header) = context.old_jpeg {
                let rows = out.len() / (context.width * context.channels);
                Cow::Owned(header.stream(rows, &input)?)
            } else {
                input
            };
            jpeg::decode(
                &input,
                context.jpeg_tables,
                context.width,
                context.channels,
                context.jpeg_rgb,
                out,
            )
            .map_err(Error::from_jpeg)
        }
        Compression::WebP => decode_webp(&input, context.width, context.channels, out),
        Compression::Other(value) => Err(Error::UnsupportedCompression(value)),
    }
}

/// Appends the compressed form of rows of `row_bytes` bytes to `out`.
pub(crate) fn compress(
    compression: Compression,
    input: &[u8],
    row_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    match compression {
        Compression::None => out.extend_from_slice(input),
        // TIFF 6.0 section 9: each row is packed separately.
        Compression::PackBits => {
            for row in input.chunks(row_bytes) {
                encode_packbits(row, out);
            }
        }
        Compression::Lzw => lzw::encode(input, out),
        Compression::Deflate => heifer_deflate::encode(input, out),
        other => return Err(Error::UnsupportedCompression(other.code())),
    }
    Ok(())
}

fn decode_webp(input: &[u8], width: usize, channels: usize, out: &mut [u8]) -> Result<(), Error> {
    let pixels = out.len() / channels;
    // A thread of its own already reads each strip.
    if channels == 3
        && let Ok(file) = WebpFile::parse(input)
        && let [frame] = &file.frames[..]
        && let (Bitstream::Lossy(data), None) = (frame.bitstream, frame.alpha)
        && (file.width as usize, file.height as usize * width * 3) == (width, out.len())
        && (frame.width, frame.height) == (file.width, file.height)
    {
        return vp8::decode_rgb_with_threads(data, 1, out).map_err(|_| Error::Decompression);
    }
    let image = heifer_webp_dec::decode_with_threads(input, pixels as u64, 1)
        .map_err(|_| Error::Decompression)?;
    if image.width as usize != width || image.rgba.len() < pixels * 4 {
        return Err(Error::Decompression);
    }
    let source = image.rgba.as_chunks::<4>().0;
    if channels == 4 {
        out.copy_from_slice(&source.as_flattened()[..out.len()]);
        return Ok(());
    }
    for (out, &[r, g, b, _]) in out.as_chunks_mut::<3>().0.iter_mut().zip(source) {
        *out = [r, g, b];
    }
    Ok(())
}

fn decode_packbits(mut input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let mut at = 0;
    while at < out.len() {
        let (&header, rest) = input.split_first().ok_or(Error::Decompression)?;
        if header == 127
            && let (Some(bytes), Some(target)) =
                (rest.first_chunk::<128>(), out[at..].first_chunk_mut())
        {
            // The most usual packet in photos, with a size known in advance.
            *target = *bytes;
            at += 128;
            input = &rest[128..];
        } else if header < 128 {
            let count = usize::from(header) + 1;
            // Copies of a constant size are much faster; the next ones overwrite what is too much.
            if count <= 32 && at + 32 <= out.len() && rest.len() >= 32 {
                out[at..at + 32].copy_from_slice(&rest[..32]);
                at += count;
                input = &rest[count..];
                continue;
            }
            let taken = count.min(out.len() - at);
            let bytes = rest.get(..taken).ok_or(Error::Decompression)?;
            out[at..at + taken].copy_from_slice(bytes);
            at += taken;
            input = rest.get(count..).unwrap_or_default();
        } else if header > 128 {
            let (&value, rest) = rest.split_first().ok_or(Error::Decompression)?;
            let count = 257 - usize::from(header);
            let end = (at + count).min(out.len());
            if count <= 32 && at + 32 <= out.len() {
                out[at..at + 32].fill(value);
            } else {
                out[at..end].fill(value);
            }
            at = end;
            input = rest;
        } else {
            input = rest;
        }
    }
    Ok(())
}

fn encode_packbits(input: &[u8], out: &mut Vec<u8>) {
    let mut at = 0;
    while at < input.len() {
        let start = next_run(input, at);
        for literals in input[at..start].chunks(128) {
            out.push((literals.len() - 1) as u8);
            out.extend_from_slice(literals);
        }
        at = start;
        if let Some(&value) = input.get(at) {
            let rest = &input[at..input.len().min(at + 128)];
            let count = rest.iter().take_while(|&&byte| byte == value).count();
            out.push((257 - count) as u8);
            out.push(value);
            at += count;
        }
    }
}

/// The start of the next three equal bytes from `at` on, or the end of `input`.
fn next_run(input: &[u8], mut at: usize) -> usize {
    // Skip whole blocks without any, in a form the compiler vectorizes.
    while let Some(block) = input.get(at..at + 34) {
        let mut found = false;
        for ((a, b), c) in block[..32].iter().zip(&block[1..33]).zip(&block[2..34]) {
            found |= (a == b) & (b == c);
        }
        if found {
            break;
        }
        at += 32;
    }
    input[at..]
        .windows(3)
        .position(|bytes| bytes[0] == bytes[1] && bytes[1] == bytes[2])
        .map_or(input.len(), |offset| at + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packbits_round_trips_patterns() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![1],
            vec![1, 2, 3],
            vec![7; 2],
            vec![7; 3],
            vec![7; 128],
            vec![7; 129],
            vec![7; 130],
            vec![7; 300],
            (0..=255).cycle().take(1000).collect(),
            [vec![9; 128], (0..50).collect(), vec![4; 128], vec![1, 2]].concat(),
            [(0..33).collect(), vec![40; 3], (0..31).collect()].concat(),
        ];
        for case in cases {
            let mut encoded = Vec::new();
            encode_packbits(&case, &mut encoded);
            let mut decoded = vec![0; case.len()];
            decode_packbits(&encoded, &mut decoded).unwrap();
            assert_eq!(decoded, case);
        }
        assert_eq!(
            decode_packbits(&[5, 1], &mut [0; 6]),
            Err(Error::Decompression)
        );
    }
}
