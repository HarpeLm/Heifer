//! From the filtered rows of an image to its pixels.

use crate::expand::Format;
use crate::unfilter::unfilter;
use crate::{Error, Sample, wave};

/// A pass of an image: a whole one has only one.
#[derive(Clone, Copy)]
pub(crate) struct Pass {
    /// The first pixel, then the steps between pixels.
    pub(crate) place: [u32; 4],
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// The size of a row, without its filter.
    pub(crate) bytes: usize,
}

/// An image being filled.
pub(crate) struct Rows<'a, S, P> {
    format: &'a Format,
    /// Samples per pixel.
    channels: usize,
    out: &'a mut [S],
    /// Samples per row of `out`.
    stride: usize,
    /// The passes that are left, after the one being filled.
    passes: P,
    pass: Option<Pass>,
    /// The rows of the pass that are done.
    done: usize,
    /// The last row without its filter, unless `out` is enough to have it back.
    previous: Vec<u8>,
    row: Vec<u8>,
    /// The pixels of a row of an interlaced image.
    line: Vec<S>,
}

impl<'a, S: Sample, P: Iterator<Item = Pass>> Rows<'a, S, P> {
    pub(crate) fn new(
        format: &'a Format,
        channels: usize,
        out: &'a mut [S],
        stride: usize,
        mut passes: P,
    ) -> Self {
        Self {
            format,
            channels,
            out,
            stride,
            pass: passes.next(),
            passes,
            done: 0,
            previous: Vec::new(),
            row: Vec::new(),
            line: Vec::new(),
        }
    }

    /// Takes the whole rows that start `data`, and gives their size. Unless the data are the last
    /// ones, it may leave less than `wave::ROWS` rows.
    pub(crate) fn take(&mut self, data: &[u8], last: bool) -> Result<usize, Error> {
        let mut taken = 0;
        while let Some(pass) = self.pass {
            let size = 1 + pass.bytes;
            let left = pass.height - self.done;
            let mut count = left.min((data.len() - taken) / size);
            if count < left && !last {
                count -= count % wave::ROWS;
            }
            if count == 0 {
                break;
            }
            self.fill(&pass, count, &data[taken..taken + count * size])?;
            taken += count * size;
            self.done += count;
            if self.done == pass.height {
                self.pass = self.passes.next();
                self.done = 0;
            }
        }
        Ok(taken)
    }

    /// Undoes the filters of `count` rows of `pass`, and puts their pixels where they belong.
    fn fill(&mut self, pass: &Pass, count: usize, data: &[u8]) -> Result<(), Error> {
        let format = self.format;
        let [x, y, across, down] = pass.place.map(|value| value as usize);
        if across == 1 && down == 1 && format.table.is_none() && format.key.is_none() {
            match (format.bits(), self.channels) {
                (8, 1) => return self.fill_bytes::<1, 1>(count, data),
                (8, 4) => return self.fill_bytes::<1, 4>(count, data),
                (16, 2) if format.depth == 8 => return self.fill_bytes::<2, 2>(count, data),
                (16, 4) if format.depth == 8 => return self.fill_bytes::<2, 4>(count, data),
                (24, 3) => return self.fill_bytes::<3, 3>(count, data),
                (24, 4) => return self.fill_bytes::<3, 4>(count, data),
                (32, 4) if format.depth == 8 => return self.fill_bytes::<4, 4>(count, data),
                _ => {}
            }
        }
        if self.done == 0 {
            self.previous.clear();
            self.previous.resize(pass.bytes, 0);
        }
        let pixel = usize::from(format.bits().div_ceil(8));
        let start = (y + self.done * down) * self.stride;
        let lines = self.out[start..].chunks_mut(self.stride * down);
        for (data, out) in data.chunks_exact(1 + pass.bytes).zip(lines) {
            self.row.clear();
            self.row.extend_from_slice(&data[1..]);
            unfilter(data[0], pixel, &self.previous, &mut self.row)?;
            if across == 1 {
                format.expand(&self.row, self.channels, &mut out[..self.stride]);
            } else {
                self.line.resize(pass.width * self.channels, S::default());
                format.expand(&self.row, self.channels, &mut self.line);
                let pixels = self.line.chunks_exact(self.channels);
                let out = out[..self.stride].chunks_exact_mut(self.channels);
                for (out, pixel) in out.skip(x).step_by(across).zip(pixels) {
                    out.copy_from_slice(pixel);
                }
            }
            std::mem::swap(&mut self.previous, &mut self.row);
        }
        Ok(())
    }

    /// The same for samples of 8 bits that need no more than a copy, in an image of one pass.
    fn fill_bytes<const I: usize, const O: usize>(
        &mut self,
        count: usize,
        data: &[u8],
    ) -> Result<(), Error> {
        let (before, out) = self.out.split_at_mut(self.done * self.stride);
        let out = out[..count * self.stride].as_chunks_mut::<O>().0;
        let zeros;
        let above = if before.is_empty() {
            zeros = vec![S::default(); self.stride];
            &zeros[..]
        } else {
            &before[before.len() - self.stride..]
        };
        wave::unfilter::<S, I, O>(data, above.as_chunks::<O>().0, out)
    }
}
