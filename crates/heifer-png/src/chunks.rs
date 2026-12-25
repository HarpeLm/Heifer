//! The chunks of a file.

use std::borrow::Cow;

use crate::Error;
use crate::crc::crc32;

#[derive(Clone, Copy)]
pub(crate) struct Chunk<'a> {
    pub(crate) name: [u8; 4],
    pub(crate) data: &'a [u8],
    /// None if the file ends before it.
    sum: Option<u32>,
}

impl Chunk<'_> {
    /// Checks that the chunk is whole, and its checksum.
    pub(crate) fn check(&self) -> Result<(), Error> {
        let sum = self.sum.ok_or(Error::UnexpectedEof)?;
        if crc32(&[&self.name, self.data]) != sum {
            return Err(Error::Checksum(self.name));
        }
        Ok(())
    }

    /// Whether the image can be decoded without knowing this chunk.
    pub(crate) fn is_ancillary(&self) -> bool {
        self.name[0].is_ascii_lowercase()
    }
}

/// Image data that may come from several chunks.
pub(crate) struct Joined<'a> {
    pub(crate) data: Cow<'a, [u8]>,
    /// Whether the file ends right after these chunks.
    cut: bool,
}

impl Joined<'_> {
    /// Why these data do not give the whole image.
    pub(crate) fn error(&self) -> Error {
        if self.cut {
            Error::UnexpectedEof
        } else {
            Error::Corrupt("image data")
        }
    }

    /// The memory taken, besides that of the file.
    pub(crate) fn memory(&self) -> u64 {
        match &self.data {
            Cow::Borrowed(_) => 0,
            Cow::Owned(data) => data.len() as u64,
        }
    }
}

/// The chunks from a place of the file on.
#[derive(Clone)]
pub(crate) struct Chunks<'a>(&'a [u8]);

impl<'a> Chunks<'a> {
    /// The chunks of a whole file.
    pub(crate) fn new(file: &'a [u8]) -> Result<Self, Error> {
        file.strip_prefix(b"\x89PNG\r\n\x1a\n")
            .map(Self)
            .ok_or(Error::NotPng)
    }

    /// The chunks in the last `length` bytes of a file.
    pub(crate) fn last(file: &'a [u8], length: usize) -> Self {
        Self(&file[file.len() - length..])
    }

    /// The bytes that are left.
    pub(crate) fn length(&self) -> usize {
        self.0.len()
    }

    /// Joins what `part` gives of the next chunks, as long as they are named `name`.
    pub(crate) fn join(
        &mut self,
        name: &[u8; 4],
        mut part: impl FnMut(&'a [u8]) -> Result<&'a [u8], Error>,
    ) -> Result<Joined<'a>, Error> {
        let mut parts = Vec::new();
        let mut rest = self.clone();
        loop {
            let chunk = rest.next();
            let Some(chunk) = chunk.filter(|chunk| chunk.name == *name) else {
                let data = match parts[..] {
                    [] => Cow::Borrowed(&[][..]),
                    [only] => Cow::Borrowed(only),
                    _ => Cow::Owned(parts.concat()),
                };
                let cut = chunk.is_none();
                return Ok(Joined { data, cut });
            };
            chunk.check()?;
            let part = part(chunk.data)?;
            if !part.is_empty() {
                parts.push(part);
            }
            *self = rest.clone();
        }
    }
}

impl<'a> Iterator for Chunks<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (length, rest) = self.0.split_first_chunk::<4>()?;
        let (name, rest) = rest.split_first_chunk::<4>()?;
        let length = u32::from_be_bytes(*length) as usize;
        let (data, rest) = rest.split_at(length.min(rest.len()));
        let (sum, rest) = match rest.split_first_chunk::<4>() {
            Some((sum, rest)) => (Some(u32::from_be_bytes(*sum)), rest),
            None => (None, &[][..]),
        };
        self.0 = rest;
        Some(Chunk {
            name: *name,
            data,
            sum,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A file made of these chunks.
    pub(crate) fn file(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
        for (name, data) in chunks {
            file.extend((data.len() as u32).to_be_bytes());
            file.extend(*name);
            file.extend(*data);
            file.extend(crc32(&[&name[..], data]).to_be_bytes());
        }
        file
    }

    #[test]
    fn joins_neighbours_only() {
        let file = file(&[
            (b"IDAT", b""),
            (b"IDAT", b"ab"),
            (b"IDAT", b""),
            (b"IDAT", b"cd"),
            (b"tEXt", b""),
            (b"IDAT", b"ef"),
        ]);
        let mut chunks = Chunks::new(&file).unwrap();
        let joined = chunks.join(b"IDAT", Ok).unwrap();
        assert_eq!(*joined.data, *b"abcd");
        assert_eq!(joined.memory(), 4);
        assert_eq!(joined.error(), Error::Corrupt("image data"));
        assert_eq!(chunks.next().unwrap().name, *b"tEXt");
        let joined = chunks.join(b"IDAT", Ok).unwrap();
        assert_eq!(*joined.data, *b"ef");
        assert_eq!(joined.memory(), 0);
        assert_eq!(joined.error(), Error::UnexpectedEof);

        // Without the end of the last checksum, then of the data.
        for (length, data) in [(1, b"ef"), (4, b"ef"), (5, b"e\0")] {
            let mut chunks = Chunks::new(&file[..file.len() - length]).unwrap();
            let last = chunks.by_ref().nth(5).unwrap();
            assert!(data.starts_with(last.data));
            assert_eq!(last.check(), Err(Error::UnexpectedEof));
            assert!(chunks.next().is_none());
        }
    }

    #[test]
    fn checksums() {
        let mut file = file(&[(b"IDAT", b"ab"), (b"IEND", b"")]);
        assert!(Chunks::new(&file).unwrap().all(|c| c.check().is_ok()));
        file[17] ^= 1;
        let mut chunks = Chunks::new(&file).unwrap();
        assert_eq!(
            chunks.join(b"IDAT", Ok).err(),
            Some(Error::Checksum(*b"IDAT"))
        );
        assert!(Chunks::new(&file[1..]).is_err());
    }
}
