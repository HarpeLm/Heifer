//! The frame of an image: its size and its components.

use crate::error::Error;

/// What a frame header says.
pub(crate) struct Frame {
    pub(crate) progressive: bool,
    pub(crate) width: usize,
    /// 0 if a `DNL` segment gives it after the first scan.
    pub(crate) height: usize,
    /// At least one.
    pub(crate) components: Vec<Layout>,
}

/// How a component of an image is stored.
#[derive(Clone, Copy)]
pub(crate) struct Layout {
    pub(crate) id: u8,
    /// Sampling factors.
    pub(crate) horizontal: usize,
    pub(crate) vertical: usize,
    /// Number of its quantization table.
    pub(crate) quantization: usize,
}

impl Frame {
    /// Reads the header of a frame of a kind that is supported. The files where `whole` is false
    /// may have wrong table numbers.
    pub(crate) fn parse(segment: &[u8], progressive: bool, whole: bool) -> Result<Self, Error> {
        let &[precision, h1, h0, w1, w0, count, ref rest @ ..] = segment else {
            return Err(Error::Corrupt("frame"));
        };
        if precision != 8 {
            return Err(Error::UnsupportedPrecision(precision));
        }
        let (parts, []) = rest.as_chunks::<3>() else {
            return Err(Error::Corrupt("frame"));
        };
        let width = usize::from(u16::from_be_bytes([w1, w0]));
        if width == 0 || parts.is_empty() || parts.len() != usize::from(count) {
            return Err(Error::Corrupt("frame"));
        }
        let layout = |&[id, factors, table]: &[u8; 3]| {
            let (horizontal, vertical) = (usize::from(factors >> 4), usize::from(factors & 15));
            let factors = 1..=4;
            if !factors.contains(&horizontal) || !factors.contains(&vertical) || whole && table > 3
            {
                return Err(Error::Corrupt("frame"));
            }
            Ok(Layout {
                id,
                horizontal,
                vertical,
                quantization: usize::from(table & 3),
            })
        };
        Ok(Self {
            progressive,
            width,
            height: usize::from(u16::from_be_bytes([h1, h0])),
            components: parts.iter().map(layout).collect::<Result<_, _>>()?,
        })
    }

    /// The largest sampling factors.
    pub(crate) fn factors(&self) -> (usize, usize) {
        let parts = &self.components;
        let horizontal = parts.iter().map(|part| part.horizontal).max();
        let vertical = parts.iter().map(|part| part.vertical).max();
        (horizontal.unwrap_or(1), vertical.unwrap_or(1))
    }

    /// The size of a component in samples.
    pub(crate) fn size(&self, component: &Layout) -> (usize, usize) {
        let (widest, tallest) = self.factors();
        (
            (self.width * component.horizontal).div_ceil(widest),
            (self.height * component.vertical).div_ceil(tallest),
        )
    }

    /// The size of a component in blocks, with those that complete the last units of an
    /// interleaved scan.
    pub(crate) fn padded(&self, component: &Layout) -> (usize, usize) {
        let (widest, tallest) = self.factors();
        (
            self.width.div_ceil(8 * widest) * component.horizontal,
            self.height.div_ceil(8 * tallest) * component.vertical,
        )
    }
}
