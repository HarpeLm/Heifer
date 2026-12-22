//! TIFF header, IFD and tag-value parsing, including BigTIFF.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::error::Error;
use crate::source::Source;

/// Like libtiff.
const MAX_PAGES: usize = 1 << 20;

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

/// The first bytes of `data` that `offset` does not skip, or [`Error::UnexpectedEof`].
fn bytes_at<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N], Error> {
    data.get(offset..)
        .and_then(|rest| rest.first_chunk())
        .copied()
        .ok_or(Error::UnexpectedEof)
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

    /// Reads a count or an offset: 32 bits, or 64 in BigTIFF.
    fn number(self, endian: Endian, bytes: &[u8], at: usize) -> Result<u64, Error> {
        Ok(match self {
            Self::Classic => u64::from(endian.u32(bytes_at(bytes, at)?)),
            Self::Big => endian.u64(bytes_at(bytes, at)?),
        })
    }
}

/// A TIFF file, whose header has been read.
#[derive(Clone, Copy)]
pub(crate) struct Tiff<'a> {
    pub(crate) source: &'a dyn Source,
    pub(crate) endian: Endian,
    pub(crate) kind: Kind,
    pub(crate) first_ifd: u64,
}

impl<'a> Tiff<'a> {
    pub(crate) fn parse(source: &'a dyn Source) -> Result<Self, Error> {
        let header = source.read_at_most(0, 16)?;
        if header.len() < 8 {
            return Err(Error::UnexpectedEof);
        }
        let endian = match header.get(..2) {
            Some(b"II") => Endian::Little,
            Some(b"MM") => Endian::Big,
            _ => return Err(Error::InvalidHeader),
        };
        let (kind, first_ifd, header_len) = match endian.u16(bytes_at(&header, 2)?) {
            42 => (
                Kind::Classic,
                u64::from(endian.u32(bytes_at(&header, 4)?)),
                8,
            ),
            43 => {
                let first_ifd = endian.u64(bytes_at(&header, 8)?);
                // The size of the offsets is 8, and the constant after it 0.
                if endian.u16(bytes_at(&header, 4)?) != 8 || endian.u16(bytes_at(&header, 6)?) != 0
                {
                    return Err(Error::UnsupportedBigTiff);
                }
                (Kind::Big, first_ifd, 16)
            }
            _ => return Err(Error::InvalidHeader),
        };
        if first_ifd < header_len {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            source,
            endian,
            kind,
            first_ifd,
        })
    }

    pub(crate) fn ifd(&self, offset: u64) -> Result<Ifd, Error> {
        parse_ifd(self.source, self.endian, self.kind, offset)
    }

    /// The IFD of a page, counting from zero.
    pub(crate) fn page(&self, page: usize) -> Result<Ifd, Error> {
        // The first one can be read even if its link to the next one is damaged.
        if page == 0 {
            return self.ifd(self.first_ifd);
        }
        let offset = self.pages().nth(page);
        self.ifd(offset.ok_or(Error::Corrupt("page index out of range"))??)
    }

    /// The offsets of the IFDs, until the last one or the first error: damaged files may have a
    /// loop.
    pub(crate) fn pages(&self) -> impl Iterator<Item = Result<u64, Error>> {
        let mut next = self.first_ifd;
        let mut seen = HashSet::new();
        std::iter::from_fn(move || {
            let offset = std::mem::take(&mut next);
            if offset == 0 {
                return None;
            }
            if !seen.insert(offset) {
                return Some(Err(Error::Corrupt("IFD cycle")));
            }
            if seen.len() > MAX_PAGES {
                return Some(Err(Error::Corrupt("too many IFDs")));
            }
            Some(self.next_ifd(offset).map(|following| {
                next = following;
                offset
            }))
        })
    }

    /// The offset that is after the entries of an IFD.
    fn next_ifd(&self, offset: u64) -> Result<u64, Error> {
        let count = entry_count(self.source, self.endian, self.kind, offset)?;
        let entries = self.kind.count_size() as u64 + count * self.kind.entry_size() as u64;
        let bytes = self
            .source
            .read(offset + entries, self.kind.inline_size())?;
        self.kind.number(self.endian, &bytes, 0)
    }
}

/// One IFD entry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IfdEntry {
    pub(crate) tag: u16,
    pub(crate) field_type: u16,
    pub(crate) count: u64,
    /// The last bytes of the entry: the value if it fits there, or its offset.
    inline: [u8; 8],
    inline_size: usize,
    value_offset: u64,
}

impl IfdEntry {
    /// The raw bytes of the entry's value, inline or at its offset.
    pub(crate) fn bytes<'a>(&'a self, source: &'a dyn Source) -> Result<Cow<'a, [u8]>, Error> {
        let total = (field_type_size(self.field_type)? as u64)
            .checked_mul(self.count)
            .and_then(|total| usize::try_from(total).ok())
            .ok_or(Error::InvalidIfd)?;
        if total <= self.inline_size {
            return Ok(Cow::Borrowed(&self.inline[..total]));
        }
        source
            .read(self.value_offset, total)
            .map_err(|error| match error {
                Error::UnexpectedEof => Error::InvalidIfd,
                other => other,
            })
    }

    /// Reads the value as unsigned 64-bit integers.
    pub(crate) fn u64_values(
        &self,
        source: &dyn Source,
        endian: Endian,
        name: &'static str,
    ) -> Result<Vec<u64>, Error> {
        let bytes = self.bytes(source)?;
        let count = usize::try_from(self.count).map_err(|_| Error::InvalidIfd)?;
        match self.field_type {
            1 => Ok(bytes.iter().map(|&value| u64::from(value)).collect()),
            3 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(u64::from(endian.u16(bytes_at(&bytes, index * 2)?)));
                }
                Ok(values)
            }
            4 | 13 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(u64::from(endian.u32(bytes_at(&bytes, index * 4)?)));
                }
                Ok(values)
            }
            16 | 18 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(endian.u64(bytes_at(&bytes, index * 8)?));
                }
                Ok(values)
            }
            _ => Err(Error::InvalidTag(name)),
        }
    }

    /// Reads the value as unsigned 16-bit integers.
    pub(crate) fn u16_values(
        &self,
        source: &dyn Source,
        endian: Endian,
        name: &'static str,
    ) -> Result<Vec<u16>, Error> {
        let bytes = self.bytes(source)?;
        let count = usize::try_from(self.count).map_err(|_| Error::InvalidIfd)?;
        match self.field_type {
            1 => Ok(bytes.iter().map(|&value| u16::from(value)).collect()),
            3 => {
                let mut values = Vec::with_capacity(count);
                for index in 0..count {
                    values.push(endian.u16(bytes_at(&bytes, index * 2)?));
                }
                Ok(values)
            }
            // A few writers use 32 bits everywhere.
            4 => self
                .u64_values(source, endian, name)?
                .into_iter()
                .map(|value| u16::try_from(value).map_err(|_| Error::InvalidTag(name)))
                .collect(),
            _ => Err(Error::InvalidTag(name)),
        }
    }

    /// Reads the value as unsigned fractions.
    pub(crate) fn rationals(
        &self,
        source: &dyn Source,
        endian: Endian,
        name: &'static str,
    ) -> Result<Vec<f64>, Error> {
        // Old writers store whole numbers as such.
        if self.field_type != 5 {
            let values = self.u64_values(source, endian, name)?;
            return Ok(values.into_iter().map(|value| value as f64).collect());
        }
        let bytes = self.bytes(source)?;
        let (pairs, _) = bytes.as_chunks::<8>();
        let fraction = |pair: &[u8; 8]| {
            let [a, b, c, d, e, f, g, h] = *pair;
            f64::from(endian.u32([a, b, c, d])) / f64::from(endian.u32([e, f, g, h]))
        };
        Ok(pairs.iter().map(fraction).collect())
    }

    pub(crate) fn scalar_u32(
        &self,
        source: &dyn Source,
        endian: Endian,
        name: &'static str,
    ) -> Result<u32, Error> {
        let values = self.u64_values(source, endian, name)?;
        match values.as_slice() {
            [value] => u32::try_from(*value).map_err(|_| Error::InvalidTag(name)),
            _ => Err(Error::InvalidTag(name)),
        }
    }

    pub(crate) fn scalar_u16(
        &self,
        source: &dyn Source,
        endian: Endian,
        name: &'static str,
    ) -> Result<u16, Error> {
        let values = self.u16_values(source, endian, name)?;
        match values.as_slice() {
            [value] => Ok(*value),
            _ => Err(Error::InvalidTag(name)),
        }
    }
}

/// The entries of an IFD.
#[derive(Debug, Clone)]
pub(crate) struct Ifd {
    pub(crate) entries: Vec<IfdEntry>,
}

impl Ifd {
    pub(crate) fn entry(&self, tag: u16) -> Option<&IfdEntry> {
        self.entries.iter().find(|entry| entry.tag == tag)
    }

    pub(crate) fn has(&self, tag: u16) -> bool {
        self.entry(tag).is_some()
    }
}

fn entry_count(source: &dyn Source, endian: Endian, kind: Kind, offset: u64) -> Result<u64, Error> {
    let count = source.read(offset, kind.count_size())?;
    let count = match kind {
        Kind::Classic => u64::from(endian.u16(bytes_at(&count, 0)?)),
        Kind::Big => endian.u64(bytes_at(&count, 0)?),
    };
    if count > source.size() / kind.entry_size() as u64 || count > 1_000_000 {
        return Err(Error::InvalidIfd);
    }
    Ok(count)
}

fn parse_ifd(source: &dyn Source, endian: Endian, kind: Kind, offset: u64) -> Result<Ifd, Error> {
    let count = entry_count(source, endian, kind, offset)?;
    let entry_size = kind.entry_size();
    // The entries, and the offset of the next IFD.
    let size = count as usize * entry_size + kind.inline_size();
    let bytes = source.read(offset + kind.count_size() as u64, size)?;
    let number = |at| kind.number(endian, &bytes, at);
    let mut entries = Vec::with_capacity(count as usize);
    for start in (0..count as usize).map(|index| index * entry_size) {
        let inline_size = kind.inline_size();
        let value = start + 4 + inline_size;
        let mut inline = [0; 8];
        inline[..inline_size].copy_from_slice(&bytes[value..value + inline_size]);
        entries.push(IfdEntry {
            tag: endian.u16(bytes_at(&bytes, start)?),
            field_type: endian.u16(bytes_at(&bytes, start + 2)?),
            count: number(start + 4)?,
            inline,
            inline_size,
            value_offset: number(value)?,
        });
    }
    Ok(Ifd { entries })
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
