//! TIFF header, IFD and tag-value parsing, including BigTIFF.

use crate::error::Error;

/// Byte order of a TIFF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endian {
    Little,
    Big,
}

impl Endian {
    pub(crate) fn u16(self, bytes: [u8; 2]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes(bytes),
            Self::Big => u16::from_be_bytes(bytes),
        }
    }

    pub(crate) fn u32(self, bytes: [u8; 4]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        }
    }

    pub(crate) fn u64(self, bytes: [u8; 8]) -> u64 {
        match self {
            Self::Little => u64::from_le_bytes(bytes),
            Self::Big => u64::from_be_bytes(bytes),
        }
    }
}

/// Reads a 16-bit value, returning [`Error::UnexpectedEof`] instead of panicking.
pub(crate) fn read_u16(data: &[u8], offset: usize, endian: Endian) -> Result<u16, Error> {
    let end = offset.checked_add(2).ok_or(Error::UnexpectedEof)?;
    let bytes = data.get(offset..end).ok_or(Error::UnexpectedEof)?;
    let pair: [u8; 2] = bytes.try_into().map_err(|_| Error::UnexpectedEof)?;
    Ok(endian.u16(pair))
}

/// Reads a 32-bit value, returning [`Error::UnexpectedEof`] instead of panicking.
pub(crate) fn read_u32(data: &[u8], offset: usize, endian: Endian) -> Result<u32, Error> {
    let end = offset.checked_add(4).ok_or(Error::UnexpectedEof)?;
    let bytes = data.get(offset..end).ok_or(Error::UnexpectedEof)?;
    let quad: [u8; 4] = bytes.try_into().map_err(|_| Error::UnexpectedEof)?;
    Ok(endian.u32(quad))
}

/// Reads a 64-bit value, returning [`Error::UnexpectedEof`] instead of panicking.
pub(crate) fn read_u64(data: &[u8], offset: usize, endian: Endian) -> Result<u64, Error> {
    let end = offset.checked_add(8).ok_or(Error::UnexpectedEof)?;
    let bytes = data.get(offset..end).ok_or(Error::UnexpectedEof)?;
    let octet: [u8; 8] = bytes.try_into().map_err(|_| Error::UnexpectedEof)?;
    Ok(endian.u64(octet))
}

/// Writes a 32-bit value, returning an error if the destination is too short.
pub(crate) fn write_u32(
    data: &mut [u8],
    offset: usize,
    value: u32,
    endian: Endian,
) -> Result<(), Error> {
    let end = offset.checked_add(4).ok_or(Error::UnexpectedEof)?;
    let bytes = data.get_mut(offset..end).ok_or(Error::UnexpectedEof)?;
    let quad = match endian {
        Endian::Little => value.to_le_bytes(),
        Endian::Big => value.to_be_bytes(),
    };
    bytes.copy_from_slice(&quad);
    Ok(())
}

/// Classic TIFF 6.0 or BigTIFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Classic,
    Big,
}

impl Kind {
    pub(crate) fn entry_size(self) -> usize {
        match self {
            Self::Classic => 12,
            Self::Big => 20,
        }
    }

    pub(crate) fn count_size(self) -> usize {
        match self {
            Self::Classic => 2,
            Self::Big => 8,
        }
    }

    pub(crate) fn inline_size(self) -> usize {
        match self {
            Self::Classic => 4,
            Self::Big => 8,
        }
    }

    pub(crate) fn value_field_offset(self) -> usize {
        match self {
            Self::Classic => 8,
            Self::Big => 12,
        }
    }
}

/// The TIFF header: byte order, kind and the offset of the first IFD.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tiff<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) endian: Endian,
    pub(crate) kind: Kind,
    pub(crate) first_ifd: u64,
}

impl<'a> Tiff<'a> {
    pub(crate) fn parse(data: &'a [u8]) -> Result<Self, Error> {
        if data.len() < 8 {
            return Err(Error::UnexpectedEof);
        }
        let endian = match data.get(..2) {
            Some(b"II") => Endian::Little,
            Some(b"MM") => Endian::Big,
            _ => return Err(Error::InvalidHeader),
        };
        let magic = read_u16(data, 2, endian)?;
        let (kind, first_ifd, header_len) = match magic {
            42 => (Kind::Classic, u64::from(read_u32(data, 4, endian)?), 8u64),
            43 => {
                if data.len() < 16 {
                    return Err(Error::UnexpectedEof);
                }
                // BigTIFF 8-byte offsets: offset byte size 8, constant field 0.
                if read_u16(data, 4, endian)? != 8 || read_u16(data, 6, endian)? != 0 {
                    return Err(Error::UnsupportedBigTiff);
                }
                (Kind::Big, read_u64(data, 8, endian)?, 16u64)
            }
            _ => return Err(Error::InvalidHeader),
        };
        if first_ifd < header_len {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            data,
            endian,
            kind,
            first_ifd,
        })
    }

    pub(crate) fn ifd(&self, offset: u64) -> Result<Ifd, Error> {
        parse_ifd(self.data, self.endian, self.kind, offset)
    }

    /// The IFD of a page, counting from zero.
    pub(crate) fn page(&self, page: usize) -> Result<Ifd, Error> {
        let mut offset = self.first_ifd;
        let mut seen: Vec<u64> = Vec::new();
        loop {
            if offset == 0 {
                return Err(Error::Corrupt("page index out of range"));
            }
            if seen.contains(&offset) {
                return Err(Error::Corrupt("IFD cycle"));
            }
            if seen.len() >= 1024 {
                return Err(Error::Corrupt("too many IFDs"));
            }
            let ifd = self.ifd(offset)?;
            if seen.len() == page {
                return Ok(ifd);
            }
            seen.push(offset);
            offset = ifd.next;
        }
    }

    /// Counts the IFDs in the chain, rejecting cycles and absurd chains.
    pub(crate) fn page_count(&self) -> Result<usize, Error> {
        let mut seen: Vec<u64> = Vec::new();
        let mut offset = self.first_ifd;
        while offset != 0 {
            if seen.contains(&offset) {
                return Err(Error::Corrupt("IFD cycle"));
            }
            if seen.len() >= 1024 {
                return Err(Error::Corrupt("too many IFDs"));
            }
            seen.push(offset);
            let ifd = self.ifd(offset)?;
            offset = ifd.next;
        }
        Ok(seen.len())
    }
}

/// One IFD entry. `entry_offset` points at the tag.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IfdEntry {
    pub(crate) tag: u16,
    pub(crate) field_type: u16,
    pub(crate) count: u64,
    entry_offset: usize,
    value_offset: u64,
    inline_size: usize,
    value_field_offset: usize,
}

impl IfdEntry {
    /// The raw bytes of the entry's value, inline or at its offset.
    pub(crate) fn bytes<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], Error> {
        let size = field_type_size(self.field_type)?;
        let total = u64::try_from(size)
            .map_err(|_| Error::InvalidIfd)?
            .checked_mul(self.count)
            .ok_or(Error::InvalidIfd)?;
        let total = usize::try_from(total).map_err(|_| Error::InvalidIfd)?;
        if total <= self.inline_size {
            let start = self
                .entry_offset
                .checked_add(self.value_field_offset)
                .ok_or(Error::InvalidIfd)?;
            let end = start.checked_add(total).ok_or(Error::InvalidIfd)?;
            data.get(start..end).ok_or(Error::InvalidIfd)
        } else {
            let start = usize::try_from(self.value_offset).map_err(|_| Error::InvalidIfd)?;
            let end = start.checked_add(total).ok_or(Error::InvalidIfd)?;
            data.get(start..end).ok_or(Error::InvalidIfd)
        }
    }

    /// Reads the value as unsigned 64-bit integers.
    pub(crate) fn u64_values(
        &self,
        data: &[u8],
        endian: Endian,
        name: &'static str,
    ) -> Result<Vec<u64>, Error> {
        let bytes = self.bytes(data)?;
        let count = usize::try_from(self.count).map_err(|_| Error::InvalidIfd)?;
        match self.field_type {
            1 => Ok(bytes.iter().map(|&value| u64::from(value)).collect()),
            3 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(u64::from(read_u16(bytes, index * 2, endian)?));
                }
                Ok(values)
            }
            4 | 13 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(u64::from(read_u32(bytes, index * 4, endian)?));
                }
                Ok(values)
            }
            16 | 18 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(read_u64(bytes, index * 8, endian)?);
                }
                Ok(values)
            }
            _ => Err(Error::InvalidTag(name)),
        }
    }

    /// Reads the value as unsigned 16-bit integers.
    pub(crate) fn u16_values(
        &self,
        data: &[u8],
        endian: Endian,
        name: &'static str,
    ) -> Result<Vec<u16>, Error> {
        let bytes = self.bytes(data)?;
        let count = usize::try_from(self.count).map_err(|_| Error::InvalidIfd)?;
        match self.field_type {
            1 => Ok(bytes.iter().map(|&value| u16::from(value)).collect()),
            3 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(read_u16(bytes, index * 2, endian)?);
                }
                Ok(values)
            }
            // A few writers use 32 bits everywhere.
            4 => self
                .u64_values(data, endian, name)?
                .into_iter()
                .map(|value| u16::try_from(value).map_err(|_| Error::InvalidTag(name)))
                .collect(),
            _ => Err(Error::InvalidTag(name)),
        }
    }

    /// Reads the value as unsigned fractions.
    pub(crate) fn rationals(
        &self,
        data: &[u8],
        endian: Endian,
        name: &'static str,
    ) -> Result<Vec<f64>, Error> {
        // Old writers store whole numbers as such.
        if self.field_type != 5 {
            let values = self.u64_values(data, endian, name)?;
            return Ok(values.into_iter().map(|value| value as f64).collect());
        }
        let (pairs, _) = self.bytes(data)?.as_chunks::<8>();
        let fraction = |pair: &[u8; 8]| {
            let [a, b, c, d, e, f, g, h] = *pair;
            f64::from(endian.u32([a, b, c, d])) / f64::from(endian.u32([e, f, g, h]))
        };
        Ok(pairs.iter().map(fraction).collect())
    }

    pub(crate) fn scalar_u32(
        &self,
        data: &[u8],
        endian: Endian,
        name: &'static str,
    ) -> Result<u32, Error> {
        let values = self.u64_values(data, endian, name)?;
        match values.as_slice() {
            [value] => u32::try_from(*value).map_err(|_| Error::InvalidTag(name)),
            _ => Err(Error::InvalidTag(name)),
        }
    }

    pub(crate) fn scalar_u16(
        &self,
        data: &[u8],
        endian: Endian,
        name: &'static str,
    ) -> Result<u16, Error> {
        let values = self.u16_values(data, endian, name)?;
        match values.as_slice() {
            [value] => Ok(*value),
            _ => Err(Error::InvalidTag(name)),
        }
    }
}

/// A parsed IFD: its entries and the offset of the next IFD.
#[derive(Debug, Clone)]
pub(crate) struct Ifd {
    pub(crate) entries: Vec<IfdEntry>,
    pub(crate) next: u64,
}

impl Ifd {
    pub(crate) fn entry(&self, tag: u16) -> Option<&IfdEntry> {
        self.entries.iter().find(|entry| entry.tag == tag)
    }

    pub(crate) fn has(&self, tag: u16) -> bool {
        self.entry(tag).is_some()
    }
}

fn parse_ifd(data: &[u8], endian: Endian, kind: Kind, offset: u64) -> Result<Ifd, Error> {
    let start = usize::try_from(offset).map_err(|_| Error::InvalidIfd)?;
    let count = match kind {
        Kind::Classic => u64::from(read_u16(data, start, endian)?),
        Kind::Big => read_u64(data, start, endian)?,
    };
    let entry_size = kind.entry_size();
    let max_entries = (data.len() / entry_size) as u64;
    if count > max_entries || count > 1_000_000 {
        return Err(Error::InvalidIfd);
    }
    let count = usize::try_from(count).map_err(|_| Error::InvalidIfd)?;
    let entries_start = start
        .checked_add(kind.count_size())
        .ok_or(Error::InvalidIfd)?;
    let entries_end = entries_start
        .checked_add(count.checked_mul(entry_size).ok_or(Error::InvalidIfd)?)
        .ok_or(Error::InvalidIfd)?;
    let next = match kind {
        Kind::Classic => u64::from(read_u32(data, entries_end, endian)?),
        Kind::Big => read_u64(data, entries_end, endian)?,
    };
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let entry_offset = entries_start + index * entry_size;
        let tag = read_u16(data, entry_offset, endian)?;
        let field_type = read_u16(data, entry_offset + 2, endian)?;
        let value_count = match kind {
            Kind::Classic => u64::from(read_u32(data, entry_offset + 4, endian)?),
            Kind::Big => read_u64(data, entry_offset + 4, endian)?,
        };
        let value_offset = match kind {
            Kind::Classic => u64::from(read_u32(data, entry_offset + 8, endian)?),
            Kind::Big => read_u64(data, entry_offset + 12, endian)?,
        };
        entries.push(IfdEntry {
            tag,
            field_type,
            count: value_count,
            entry_offset,
            value_offset,
            inline_size: kind.inline_size(),
            value_field_offset: kind.value_field_offset(),
        });
    }
    Ok(Ifd { entries, next })
}

fn field_type_size(field_type: u16) -> Result<usize, Error> {
    match field_type {
        1 | 2 | 6 | 7 => Ok(1),
        3 | 8 => Ok(2),
        4 | 9 | 11 | 13 => Ok(4),
        5 | 10 | 12 | 16 | 17 | 18 => Ok(8),
        _ => Err(Error::InvalidIfd),
    }
}
