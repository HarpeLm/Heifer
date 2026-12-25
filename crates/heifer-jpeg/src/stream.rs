//! Markers and tables.

use std::sync::OnceLock;

use crate::encode::Encoder;
use crate::error::Error;
use crate::huffman::Code;

/// The tables of a stream. A TIFF file may store them once, in its `JPEGTables` tag.
#[derive(Clone, Default)]
pub struct Tables {
    /// In zigzag order.
    pub(crate) quantization: [Option<[u16; 64]>; 4],
    pub(crate) dc: [Option<Code>; 4],
    pub(crate) ac: [Option<Code>; 4],
    pub(crate) restart_interval: usize,
}

impl Tables {
    /// The Huffman tables of T.81 annex K.3, which the frames of Motion JPEG leave out.
    pub(crate) fn standard() -> &'static Self {
        static TABLES: OnceLock<Tables> = OnceLock::new();
        TABLES.get_or_init(|| {
            let tables = Self::parse(&Encoder::new(3, 75).tables()).unwrap_or_default();
            Self {
                dc: tables.dc,
                ac: tables.ac,
                ..Self::default()
            }
        })
    }

    /// Reads a stream that only has tables, such as the content of a `JPEGTables` tag.
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        let mut tables = Self::default();
        let mut reader = Reader::new(data, false);
        while let Some(marker) = reader.marker() {
            match marker {
                0xD8 => {}
                0xD9 => break,
                _ => {
                    let segment = reader.segment()?;
                    tables.read(marker, segment)?;
                }
            }
        }
        Ok(tables)
    }

    /// Reads a table segment, and ignores the other ones.
    pub(crate) fn read(&mut self, marker: u8, mut data: &[u8]) -> Result<(), Error> {
        match marker {
            0xDB => {
                while let [kind, rest @ ..] = data {
                    let wide = kind >> 4 != 0;
                    let size = if wide { 128 } else { 64 };
                    let values = rest.get(..size).ok_or(Error::Corrupt("tables"))?;
                    let mut table = [0u16; 64];
                    for (index, value) in table.iter_mut().enumerate() {
                        *value = if wide {
                            u16::from_be_bytes([values[2 * index], values[2 * index + 1]])
                        } else {
                            u16::from(values[index])
                        };
                    }
                    *self
                        .quantization
                        .get_mut(usize::from(kind & 15))
                        .ok_or(Error::Corrupt("tables"))? = Some(table);
                    data = &rest[size..];
                }
            }
            0xC4 => {
                while let [kind, rest @ ..] = data {
                    let (counts, rest) = rest
                        .split_first_chunk::<16>()
                        .ok_or(Error::Corrupt("tables"))?;
                    let total = counts.iter().map(|&count| usize::from(count)).sum();
                    let values = rest.get(..total).ok_or(Error::Corrupt("tables"))?;
                    let tables = if kind >> 4 == 0 {
                        &mut self.dc
                    } else {
                        &mut self.ac
                    };
                    *tables
                        .get_mut(usize::from(kind & 15))
                        .ok_or(Error::Corrupt("tables"))? = Some(Code::new(counts, values)?);
                    data = &rest[total..];
                }
            }
            0xDD => {
                let interval = data.first_chunk::<2>().ok_or(Error::Corrupt("tables"))?;
                self.restart_interval = usize::from(u16::from_be_bytes(*interval));
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pub(crate) position: usize,
    /// Whether the data are a whole file rather than a strip or a tile of a TIFF file, where the
    /// breaches of the format that this decoder has always read are not errors.
    pub(crate) whole: bool,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8], whole: bool) -> Self {
        Self {
            data,
            position: 0,
            whole,
        }
    }

    /// The next marker, skipping whatever comes before it.
    pub(crate) fn marker(&mut self) -> Option<u8> {
        loop {
            let rest = self.data.get(self.position..)?;
            let start = rest.iter().position(|&byte| byte == 0xFF)?;
            let code = *rest.get(start + 1)?;
            self.position += start + 1;
            // 0xFF may repeat; 0 and the restart markers belong to the coefficients. 1 is a marker
            // without a segment, and without a use.
            if !matches!(code, 0xFF | 0 | 0xD0..=0xD7) && !(self.whole && code == 1) {
                self.position += 1;
                return Some(code);
            }
        }
    }

    /// Copies to `clean` the coefficients at the current position, without the zero stuffed after
    /// each 0xFF, and moves to the marker that ends them.
    pub(crate) fn coefficients(&mut self, clean: &mut Vec<u8>) {
        clean.clear();
        self.each_run(|run| clean.extend_from_slice(run));
    }

    /// Moves to the marker that ends the coefficients at the current position.
    pub(crate) fn skip_coefficients(&mut self) {
        self.each_run(|_| {});
    }

    /// Calls `take` on the parts of the coefficients between their stuffed zeros.
    #[inline(always)]
    fn each_run(&mut self, mut take: impl FnMut(&[u8])) {
        let mut rest = self.data.get(self.position..).unwrap_or_default();
        loop {
            let (words, _) = rest.as_chunks::<8>();
            // No byte is 0xFF: no byte of the complement is zero.
            let without = |word: &[u8; 8]| {
                let word = u64::from_le_bytes(*word);
                (!word).wrapping_sub(0x0101_0101_0101_0101) & word & 0x8080_8080_8080_8080 == 0
            };
            let clear = 8 * words.iter().take_while(|word| without(word)).count();
            let end = rest[clear..].iter().position(|&byte| byte == 0xFF);
            let end = end.map_or(rest.len(), |end| clear + end);
            if rest.get(end + 1) != Some(&0) {
                take(&rest[..end]);
                self.position = self.data.len() - (rest.len() - end);
                return;
            }
            take(&rest[..end + 1]);
            rest = &rest[end + 2..];
        }
    }

    /// The bytes from the current position on.
    pub(crate) fn left(&self) -> usize {
        self.data.len() - self.position
    }

    /// Moves after the restart marker that ends interval number `interval`, from 0.
    pub(crate) fn restart_marker(&mut self, interval: usize) -> Result<(), Error> {
        let rest = self.data.get(self.position..).unwrap_or_default();
        // 0xFF may repeat before the code of the marker.
        let code = rest.iter().position(|&byte| byte != 0xFF);
        let code = code.ok_or(Error::UnexpectedEof)?;
        let expected = 0xD0 | (interval % 8) as u8;
        if !matches!(rest[code], 0xD0..=0xD7) || self.whole && rest[code] != expected {
            return Err(Error::Corrupt("restart marker"));
        }
        self.position += code + 1;
        Ok(())
    }

    /// Why coefficients are missing at the current position, where they end.
    #[cold]
    pub(crate) fn missing(&self) -> Error {
        let rest = self.data.get(self.position..).unwrap_or_default();
        if rest.iter().all(|&byte| byte == 0xFF) {
            Error::UnexpectedEof
        } else {
            Error::Corrupt("missing coefficients")
        }
    }

    pub(crate) fn segment(&mut self) -> Result<&'a [u8], Error> {
        let rest = self.data.get(self.position..).ok_or(Error::UnexpectedEof)?;
        let length = rest.first_chunk::<2>().ok_or(Error::UnexpectedEof)?;
        let length = usize::from(u16::from_be_bytes(*length));
        if length < 2 {
            return Err(Error::Corrupt("length of a segment"));
        }
        let segment = rest.get(2..length).ok_or(Error::UnexpectedEof)?;
        self.position += length;
        Ok(segment)
    }
}
