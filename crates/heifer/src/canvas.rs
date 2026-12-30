//! Drawing a part of an image from its tiles, on several threads.

use std::ops::{AddAssign, Range};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::{DecodeControl, Image};

/// Rows of the result that a thread draws at a time.
const BAND: usize = 16;

/// A tile, and where it is in its image.
pub(crate) type Placed<'a> = (&'a Image<u8>, (u32, u32));

/// The part of an image at `origin`, reduced to a smaller size, with the mean of the pixels.
pub(crate) struct Canvas {
    origin: (u32, u32),
    source: (u32, u32),
    size: (u32, u32),
    bands: Vec<Mutex<Band>>,
}

/// Some rows of the result.
enum Band {
    /// At full size.
    Pixels(Vec<u8>),
    Sums(Vec<[u32; 4]>),
    /// Where pixels may stand for so many that their sums exceed 32 bits.
    LargeSums(Vec<[u64; 4]>),
}

impl Canvas {
    /// For the `source` pixels at `origin`, which `size` does not exceed and which are not empty.
    pub(crate) fn new(origin: (u32, u32), source: (u32, u32), size: (u32, u32)) -> Self {
        let most = u64::from(source.0.div_ceil(size.0)) * u64::from(source.1.div_ceil(size.1));
        let width = size.0 as usize;
        let band = |first| {
            let pixels = width * BAND.min(size.1 as usize - first);
            Mutex::new(if source == size {
                Band::Pixels(vec![0; pixels * 4])
            } else if most <= u64::from(u32::MAX / 255) {
                Band::Sums(vec![[0; 4]; pixels])
            } else {
                Band::LargeSums(vec![[0; 4]; pixels])
            })
        };
        Self {
            origin,
            source,
            size,
            bands: (0..size.1 as usize).step_by(BAND).map(band).collect(),
        }
    }

    /// Draws what shows of `tiles`, or only some of it once `control` is cancelled. Each pixel is
    /// to be drawn once.
    pub(crate) fn draw(&self, tiles: &[Placed<'_>], threads: usize, control: &DecodeControl) {
        let count = self.bands.len() * tiles.len();
        each(count, threads, |index| {
            if !control.is_cancelled() {
                // The threads go down a tile together, rather than wait for each other.
                self.draw_band(tiles[index / self.bands.len()], index % self.bands.len());
            }
        });
    }

    fn draw_band(&self, (tile, at): Placed<'_>, band: usize) {
        let rows = band * BAND..((band + 1) * BAND).min(self.size.1 as usize);
        let rows = starts(rows.start, self.source.1, self.size.1)
            ..starts(rows.end, self.source.1, self.size.1);
        // What shows of the tile, in pixels from the origin.
        let shown = |at: u32, length: u32, origin: u32, within: Range<usize>| {
            let start = at.saturating_sub(origin) as usize;
            let end = (at + length).saturating_sub(origin) as usize;
            start.max(within.start)..end.min(within.end)
        };
        let rows = shown(at.1, tile.height, self.origin.1, rows);
        let across = shown(at.0, tile.width, self.origin.0, 0..self.source.0 as usize);
        if rows.is_empty() || across.is_empty() {
            return;
        }
        let left = (across.start + self.origin.0 as usize - at.0 as usize) * 4;
        let source = |y: usize| {
            let row = y + self.origin.1 as usize - at.1 as usize;
            &tile.data[row * tile.width as usize * 4 + left..][..across.len() * 4]
        };
        let width = self.size.0 as usize;
        let mut band = self.bands[band]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &mut *band {
            Band::Pixels(pixels) => {
                for y in rows {
                    let to = (y % BAND * width + across.start) * 4;
                    pixels[to..][..across.len() * 4].copy_from_slice(source(y));
                }
            }
            Band::Sums(sums) => self.add(sums, rows, &across, source),
            Band::LargeSums(sums) => self.add(sums, rows, &across, source),
        }
    }

    /// Adds the pixels `across` of each of the `rows` to the sums of a band.
    fn add<'a, S: AddAssign + From<u32>>(
        &self,
        sums: &mut [[S; 4]],
        rows: Range<usize>,
        across: &Range<usize>,
        source: impl Fn(usize) -> &'a [u8],
    ) {
        let width = self.size.0 as usize;
        let column = |x| goes_to(x, self.source.0, self.size.0);
        let first = column(across.start);
        // How many bytes of a row go to each column.
        let runs: Vec<usize> = (first..=column(across.end - 1))
            .map(|x| {
                let start = starts(x, self.source.0, self.size.0).max(across.start);
                (starts(x + 1, self.source.0, self.size.0).min(across.end) - start) * 4
            })
            .collect();
        for y in rows {
            let row = goes_to(y, self.source.1, self.size.1) % BAND;
            let mut pixels = source(y);
            for (sum, &run) in sums[row * width + first..].iter_mut().zip(&runs) {
                let (run, rest) = pixels.split_at(run);
                pixels = rest;
                // Short enough for 32 bits.
                for run in run.chunks(1 << 18) {
                    let mut total = [0; 4];
                    for pixel in run.as_chunks::<4>().0 {
                        for (total, &value) in total.iter_mut().zip(pixel) {
                            *total += u32::from(value);
                        }
                    }
                    for (sum, total) in sum.iter_mut().zip(total) {
                        *sum += total.into();
                    }
                }
            }
        }
    }

    pub(crate) fn finish(self, has_alpha: bool, threads: usize) -> Image<u8> {
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        let counts = |source: u32, size: u32| -> Vec<u64> {
            let count = |i| starts(i + 1, source, size) - starts(i, source, size);
            (0..size as usize).map(|i| count(i) as u64).collect()
        };
        let columns = counts(self.source.0, self.size.0);
        let rows = counts(self.source.1, self.size.1);
        let mut data = vec![0; width * height * 4];
        let out: Vec<_> = data.chunks_mut(width * BAND * 4).map(Mutex::new).collect();
        each(self.bands.len(), threads, |index| {
            let band = self.bands[index]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut out = out[index].lock().unwrap_or_else(PoisonError::into_inner);
            let rows = &rows[index * BAND..];
            match &*band {
                Band::Pixels(pixels) => out.copy_from_slice(pixels),
                Band::Sums(sums) => mean(sums, &columns, rows, &mut out),
                Band::LargeSums(sums) => mean(sums, &columns, rows, &mut out),
            }
        });
        drop(out);
        Image::new(self.size.0, self.size.1, 8, has_alpha, data)
    }
}

fn mean<S: Copy + Into<u64>>(sums: &[[S; 4]], columns: &[u64], rows: &[u64], out: &mut [u8]) {
    let width = columns.len();
    let lines = sums
        .chunks_exact(width)
        .zip(out.chunks_exact_mut(width * 4));
    for ((sums, out), row) in lines.zip(rows) {
        for ((sum, column), out) in sums.iter().zip(columns).zip(out.as_chunks_mut::<4>().0) {
            let count = row * column;
            *out = sum.map(|sum| ((sum.into() + count / 2) / count) as u8);
        }
    }
}

/// Which of `size` pixels the pixel `at` of `source` is a part of.
fn goes_to(at: usize, source: u32, size: u32) -> usize {
    (at as u64 * u64::from(size) / u64::from(source)) as usize
}

/// The first of `source` pixels that [`goes_to`] the pixel `at` of `size`.
fn starts(at: usize, source: u32, size: u32) -> usize {
    (at as u64 * u64::from(source)).div_ceil(u64::from(size)) as usize
}

/// Runs `work` for each index below `count`, on several threads.
pub(crate) fn each(count: usize, threads: usize, work: impl Fn(usize) + Sync) {
    let next = AtomicUsize::new(0);
    let run = || {
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                break;
            }
            work(index);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads.min(count) {
            scope.spawn(run);
        }
        run();
    });
}
