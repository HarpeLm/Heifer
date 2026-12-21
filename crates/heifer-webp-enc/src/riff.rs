//! RIFF container of WebP files (RFC 9649 §2).

use crate::Error;

/// Assembles a WebP file from its chunks, in order: the four-character code and payload of each.
pub fn file(chunks: &[([u8; 4], &[u8])]) -> Result<Vec<u8>, Error> {
    let size = 4 + chunks
        .iter()
        .map(|(_, data)| 8 + data.len().next_multiple_of(2))
        .sum::<usize>();
    let riff_size = u32::try_from(size).map_err(|_| Error::Unsupported("files over 4 GiB"))?;
    let mut out = Vec::with_capacity(8 + size);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    for &(fourcc, data) in chunks {
        push_chunk(&mut out, fourcc, data);
    }
    Ok(out)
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

#[cfg(test)]
mod tests {
    #[test]
    fn odd_chunks_are_padded() {
        let file = super::file(&[(*b"VP8L", &[1, 2, 3])]).unwrap();
        assert_eq!(file, b"RIFF\x10\0\0\0WEBPVP8L\x03\0\0\0\x01\x02\x03\0");
    }
}
