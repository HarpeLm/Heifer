//! RIFF container of WebP files (RFC 9649 §2).

use crate::Error;

/// Four-character code and payload.
pub type Chunk<'a> = ([u8; 4], &'a [u8]);

/// Flags of the `VP8X` chunk.
pub(crate) const HAS_ALPHA: u8 = 0x10;
pub(crate) const HAS_ANIMATION: u8 = 0x02;
const HAS_ICC: u8 = 0x20;
const HAS_EXIF: u8 = 0x08;
const HAS_XMP: u8 = 0x04;

/// Largest value of the size field of the file (§2.4).
const MAX_RIFF_SIZE: u64 = (1 << 32) - 10;

/// Assembles a WebP file from its chunks, in order: the four-character code and payload of each.
pub fn file(chunks: &[Chunk<'_>]) -> Result<Vec<u8>, Error> {
    let riff_size = riff_size(chunks.iter().map(|(_, data)| data.len()))?;
    let mut out = Vec::with_capacity(8 + riff_size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    for &(fourcc, data) in chunks {
        push_chunk(&mut out, fourcc, data);
    }
    Ok(out)
}

/// Value of the size field for a file with these sizes of payloads.
pub(crate) fn riff_size(payloads: impl Iterator<Item = usize>) -> Result<u32, Error> {
    let chunk = |len: usize| 8 + (len as u64).next_multiple_of(2);
    let size = 4 + payloads.map(chunk).sum::<u64>();
    if size > MAX_RIFF_SIZE {
        return Err(Error::Unsupported("WebP files of 4 GiB"));
    }
    Ok(size as u32)
}

/// Assembles a file with a `VP8X` chunk: `images` between the ICC profile and the other metadata
/// (ICC, Exif, XMP). `flags` need not tell which metadata there are.
pub(crate) fn extended(
    width: u32,
    height: u32,
    flags: u8,
    metadata: [Option<&[u8]>; 3],
    images: &[Chunk<'_>],
) -> Result<Vec<u8>, Error> {
    let [icc, exif, xmp] = metadata;
    let mut header = vec![flags, 0, 0, 0];
    for (data, flag) in metadata.iter().zip([HAS_ICC, HAS_EXIF, HAS_XMP]) {
        if data.is_some() {
            header[0] |= flag;
        }
    }
    push_u24(&mut header, width - 1);
    push_u24(&mut header, height - 1);
    let mut chunks: Vec<Chunk<'_>> = vec![(*b"VP8X", &header)];
    chunks.extend(icc.map(|data| (*b"ICCP", data)));
    chunks.extend_from_slice(images);
    chunks.extend(exif.map(|data| (*b"EXIF", data)));
    chunks.extend(xmp.map(|data| (*b"XMP ", data)));
    file(&chunks)
}

/// Appends one chunk, padded to an even length. `data` must be shorter than 4 GiB.
pub(crate) fn push_chunk(out: &mut Vec<u8>, fourcc: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&fourcc);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
}

pub(crate) fn push_u24(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes()[..3]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_chunks_are_padded() {
        let file = file(&[(*b"VP8L", &[1, 2, 3])]).unwrap();
        assert_eq!(file, b"RIFF\x10\0\0\0WEBPVP8L\x03\0\0\0\x01\x02\x03\0");
    }

    #[test]
    fn files_stay_under_4_gib() {
        const MIB: usize = 1 << 20;
        assert_eq!(riff_size([3, 4].into_iter()), Ok(4 + 8 + 4 + 8 + 4));
        let sizes = |last| std::iter::repeat_n(MIB, 4095).chain([last]);
        let left = MIB - 4 - 4096 * 8;
        assert_eq!(riff_size(sizes(left - 10)), Ok(u32::MAX - 9));
        assert!(riff_size(sizes(left - 9)).is_err());
        assert!(riff_size(std::iter::repeat_n(MIB, 8192)).is_err());
    }
}
