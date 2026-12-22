//! Where the bytes of a file come from: memory, or a reader.

use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Mutex, PoisonError};

use crate::error::Error;

/// A file that several threads read from.
pub(crate) trait Source: Sync {
    fn size(&self) -> u64;

    /// `length` bytes from `offset` on, or [`Error::UnexpectedEof`].
    fn read(&self, offset: u64, length: usize) -> Result<Cow<'_, [u8]>, Error>;

    /// Like `read`, but less if the file ends before.
    fn read_at_most(&self, offset: u64, length: usize) -> Result<Cow<'_, [u8]>, Error> {
        let left = self.size().checked_sub(offset);
        let left = usize::try_from(left.ok_or(Error::UnexpectedEof)?).unwrap_or(usize::MAX);
        self.read(offset, length.min(left))
    }
}

impl Source for &[u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read(&self, offset: u64, length: usize) -> Result<Cow<'_, [u8]>, Error> {
        usize::try_from(offset)
            .ok()
            .and_then(|start| self.get(start..start.checked_add(length)?))
            .map(Cow::Borrowed)
            .ok_or(Error::UnexpectedEof)
    }
}

/// A reader, whose bytes are only read when they are needed.
pub(crate) struct Stream<R> {
    reader: Mutex<R>,
    size: u64,
}

impl<R: Read + Seek + Send> Stream<R> {
    pub(crate) fn new(mut reader: R) -> Result<Self, Error> {
        let size = reader.seek(SeekFrom::End(0))?;
        Ok(Self {
            reader: Mutex::new(reader),
            size,
        })
    }
}

impl<R: Read + Seek + Send> Source for Stream<R> {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, length: usize) -> Result<Cow<'_, [u8]>, Error> {
        // Before the memory is allocated: the length may be anything.
        let end = offset.checked_add(length as u64);
        if end.is_none_or(|end| end > self.size) {
            return Err(Error::UnexpectedEof);
        }
        let mut reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
        reader.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::with_capacity(length);
        reader
            .by_ref()
            .take(length as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() != length {
            return Err(Error::UnexpectedEof);
        }
        Ok(Cow::Owned(bytes))
    }
}
