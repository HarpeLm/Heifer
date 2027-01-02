//! Drawing a part of an image from its tiles, on several threads.

use std::ops::{AddAssign, Range};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::heif::GridTransform;
use crate::{DecodeControl, Image};

/// Rows of the result that a thread draws at a time.
const BAND: usize = 16;

/// A tile, and where it is in its image.
pub(crate) type Placed<'a> = (&'a Image<u8>, (u32, u32));

/// The part of an image at `origin`, reduced to a smaller size, with the mean of the pixels. Only
/// the bands that some tiles have begun and others not finished take memory for their sums.
pub(crate) struct Canvas {
    origin: (u32, u32),
    columns: Axis,
    rows: Axis,
    /// What turns the reduced source into the result.
    xform: GridTransform,
    /// How many pixels each column of the result stands for, in a row.
    counts: Vec<u64>,
    bands: Vec<Mutex<Band>>,
    data: Mutex<Vec<u8>>,
}

/// Some rows of the result.
struct Band {
    /// Pixels of the source still to draw.
    left: usize,
    sums: Sums,
}

enum Sums {
    /// Nothing drawn yet, or already in the result.
    None,
    /// At full size.
    Pixels(Vec<u8>),
    Small(Vec<[u32; 4]>),
    /// Where pixels may stand for so many that their sums exceed 32 bits.
    Large(Vec<[u64; 4]>),
}

/// How the columns, or the rows, of the source are shared out between those of the result.
#[derive(Clone, Copy)]
struct Axis {
    source: u32,
    size: u32,
    /// Shared out from the end, as the result shows it from there.
    flip: bool,
}

impl Axis {
    /// Which one of the result the one `at` of the source is a part of.
    fn goes_to(self, at: usize) -> usize {
        let (source, size) = (u64::from(self.source), u64::from(self.size));
        let to = |at: u64| at * size / source;
        (if self.flip {
            size - 1 - to(source - 1 - at as u64)
        } else {
            to(at as u64)
        }) as usize
    }

    /// The first of the source that [`goes_to`](Self::goes_to) the one `at` of the result.
    fn starts(self, at: usize) -> usize {
        let (source, size) = (u64::from(self.source), u64::from(self.size));
        let first = |at: u64| (at * source).div_ceil(size);
        (if self.flip {
            source - first(size - at as u64)
        } else {
            first(at as u64)
        }) as usize
    }

    fn count(self, at: usize) -> usize {
        self.starts(at + 1) - self.starts(at)
    }
}

impl Canvas {
    /// For the `source` pixels at `origin`, which `size` does not exceed and which are not empty.
    pub(crate) fn new(origin: (u32, u32), source: (u32, u32), size: (u32, u32)) -> Self {
        Self::turned(origin, source, size, GridTransform::default())
    }

    /// Like [`new`](Self::new), for a result of the size `size` that is the same as if the source
    /// had been turned first.
    pub(crate) fn turned(
        origin: (u32, u32),
        source: (u32, u32),
        size: (u32, u32),
        xform: GridTransform,
    ) -> Self {
        let size = xform.output_size(size.0, size.1);
        let axis = |source, size, flip| Axis { source, size, flip };
        let columns = axis(source.0, size.0, xform.flip_x);
        let rows = axis(source.1, size.1, xform.flip_y);
        let height = size.1 as usize;
        let band = |first: usize| {
            let rows = rows.starts((first + BAND).min(height)) - rows.starts(first);
            Mutex::new(Band {
                left: rows * source.0 as usize,
                sums: Sums::None,
            })
        };
        Self {
            origin,
            columns,
            rows,
            xform,
            counts: (0..size.0 as usize)
                .map(|x| columns.count(x) as u64)
                .collect(),
            bands: (0..height).step_by(BAND).map(band).collect(),
            data: Mutex::new(vec![0; size.0 as usize * height * 4]),
        }
    }

    /// Room for the band `at`, with nothing drawn.
    fn blank(&self, at: usize) -> Sums {
        let (columns, rows) = (self.columns, self.rows);
        let pixels = columns.size as usize * BAND.min(rows.size as usize - at * BAND);
        let most = u64::from(columns.source.div_ceil(columns.size))
            * u64::from(rows.source.div_ceil(rows.size));
        if (columns.source, rows.source) == (columns.size, rows.size) {
            Sums::Pixels(vec![0; pixels * 4])
        } else if most <= u64::from(u32::MAX / 255) {
            Sums::Small(vec![[0; 4]; pixels])
        } else {
            Sums::Large(vec![[0; 4]; pixels])
        }
    }

    /// Draws what shows of `tiles`, or only some of it once `control` is cancelled. Each pixel is
    /// to be drawn once.
    pub(crate) fn draw(&self, tiles: &[Placed<'_>], threads: usize, control: &DecodeControl) {
        // The threads go down a tile together, rather than wait for each other.
        let bands = |&tile| self.bands_of(tile).map(move |band| (tile, band));
        let work: Vec<_> = tiles.iter().flat_map(bands).collect();
        each(work.len(), threads, |index| {
            if !control.is_cancelled() {
                let (tile, band) = work[index];
                self.draw_band(tile, band);
            }
        });
    }

    /// The bands that a tile may show in.
    fn bands_of(&self, (tile, at): Placed<'_>) -> Range<usize> {
        let source = |y: u32| y.saturating_sub(self.origin.1).min(self.rows.source) as usize;
        let (start, end) = (source(at.1), source(at.1 + tile.height));
        if start >= end {
            return 0..0;
        }
        self.rows.goes_to(start) / BAND..self.rows.goes_to(end - 1) / BAND + 1
    }

    fn draw_band(&self, (tile, at): Placed<'_>, band: usize) {
        let end = ((band + 1) * BAND).min(self.rows.size as usize);
        let rows = self.rows.starts(band * BAND)..self.rows.starts(end);
        // What shows of the tile, in pixels from the origin.
        let shown = |at: u32, length: u32, origin: u32, within: Range<usize>| {
            let start = at.saturating_sub(origin) as usize;
            let end = (at + length).saturating_sub(origin) as usize;
            start.max(within.start)..end.min(within.end)
        };
        let rows = shown(at.1, tile.height, self.origin.1, rows);
        let across = shown(
            at.0,
            tile.width,
            self.origin.0,
            0..self.columns.source as usize,
        );
        if rows.is_empty() || across.is_empty() {
            return;
        }
        let left = (across.start + self.origin.0 as usize - at.0 as usize) * 4;
        let source = |y: usize| {
            let row = y + self.origin.1 as usize - at.1 as usize;
            &tile.data[row * tile.width as usize * 4 + left..][..across.len() * 4]
        };
        let width = self.columns.size as usize;
        let mut held = lock(&self.bands[band]);
        if matches!(held.sums, Sums::None) {
            held.sums = self.blank(band);
        }
        held.left = held.left.saturating_sub(rows.len() * across.len());
        match &mut held.sums {
            Sums::None => {}
            Sums::Pixels(pixels) => {
                for y in rows {
                    let to = (y % BAND * width + across.start) * 4;
                    pixels[to..][..across.len() * 4].copy_from_slice(source(y));
                }
            }
            Sums::Small(sums) => self.add(sums, rows, &across, source),
            Sums::Large(sums) => self.add(sums, rows, &across, source),
        }
        if held.left == 0 {
            let sums = std::mem::replace(&mut held.sums, Sums::None);
            drop(held);
            self.keep(band, sums);
        }
    }

    /// Writes a band to the result.
    fn keep(&self, band: usize, sums: Sums) {
        let pixels = match sums {
            Sums::None => return,
            Sums::Pixels(pixels) => pixels,
            Sums::Small(sums) => self.mean(&sums, band),
            Sums::Large(sums) => self.mean(&sums, band),
        };
        let (width, height) = (self.columns.size as usize, self.rows.size as usize);
        let data = &mut *lock(&self.data);
        if self.xform.is_identity() {
            data[band * BAND * width * 4..][..pixels.len()].copy_from_slice(&pixels);
            return;
        }
        let (data, pixels) = (data.as_chunks_mut::<4>().0, pixels.as_chunks::<4>().0);
        for (y, line) in (band * BAND..).zip(pixels.chunks_exact(width)) {
            let y = if self.xform.flip_y { height - 1 - y } else { y };
            for (x, &pixel) in line.iter().enumerate() {
                let x = if self.xform.flip_x { width - 1 - x } else { x };
                let to = if self.xform.swap_xy {
                    x * height + y
                } else {
                    y * width + x
                };
                data[to] = pixel;
            }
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
        let columns = self.columns;
        let width = columns.size as usize;
        let first = columns.goes_to(across.start);
        // How many bytes of a row go to each column.
        let runs: Vec<usize> = (first..=columns.goes_to(across.end - 1))
            .map(|x| {
                let start = columns.starts(x).max(across.start);
                (columns.starts(x + 1).min(across.end) - start) * 4
            })
            .collect();
        for y in rows {
            let row = self.rows.goes_to(y) % BAND;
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

    fn mean<S: Copy + Into<u64>>(&self, sums: &[[S; 4]], band: usize) -> Vec<u8> {
        let mut out = vec![0; sums.len() * 4];
        let width = self.counts.len();
        let lines = sums
            .chunks_exact(width)
            .zip(out.chunks_exact_mut(width * 4));
        for (row, (sums, out)) in lines.enumerate() {
            let row = self.rows.count(band * BAND + row) as u64;
            for ((sum, column), out) in sums
                .iter()
                .zip(&self.counts)
                .zip(out.as_chunks_mut::<4>().0)
            {
                // Never zero, unless the result exceeds the source.
                let count = (row * column).max(1);
                *out = sum.map(|sum| ((sum.into() + count / 2) / count) as u8);
            }
        }
        out
    }

    pub(crate) fn finish(mut self, has_alpha: bool) -> Image<u8> {
        for (at, band) in std::mem::take(&mut self.bands).into_iter().enumerate() {
            let band = band.into_inner().unwrap_or_else(PoisonError::into_inner);
            self.keep(at, band.sums);
        }
        let data = self.data.into_inner();
        let data = data.unwrap_or_else(PoisonError::into_inner);
        let (width, height) = self.xform.output_size(self.columns.size, self.rows.size);
        Image::new(width, height, 8, has_alpha, data)
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(width: u32, height: u32) -> Image<u8> {
        let mut state = 0x9e37_79b9_u32;
        let data = (0..width as usize * height as usize * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect();
        Image::new(width, height, 8, true, data)
    }

    /// The mean of the pixels at `origin`, turned one by one before they are shared out.
    fn expected(
        image: &Image<u8>,
        origin: (u32, u32),
        (width, height): (u32, u32),
        size: (u32, u32),
        xform: GridTransform,
    ) -> Vec<u8> {
        let (out_w, out_h) = xform.output_size(width, height);
        let mut sums = vec![[0_u64; 5]; size.0 as usize * size.1 as usize];
        for (y, x) in (0..height).flat_map(|y| (0..width).map(move |x| (y, x))) {
            let x_to = if xform.flip_x { width - 1 - x } else { x };
            let y_to = if xform.flip_y { height - 1 - y } else { y };
            let (dx, dy) = xform.output_size(x_to, y_to);
            let to = (dy * size.1 / out_h) * size.0 + dx * size.0 / out_w;
            let from = ((origin.1 + y) * image.width + origin.0 + x) as usize * 4;
            for (sum, &value) in sums[to as usize]
                .iter_mut()
                .zip(&image.data[from..from + 4])
            {
                *sum += u64::from(value);
            }
            sums[to as usize][4] += 1;
        }
        let mean = |[r, g, b, a, n]: [u64; 5]| [r, g, b, a].map(|sum| ((sum + n / 2) / n) as u8);
        sums.into_iter().flat_map(mean).collect()
    }

    #[test]
    fn tiles_in_any_order_give_the_mean_of_the_turned_pixels() {
        let (image, tile) = (pattern(131, 97), (40, 30));
        let mut tiles = Vec::new();
        for (y, x) in (0..97)
            .step_by(30)
            .flat_map(|y| (0..131).step_by(40).map(move |x| (y, x)))
        {
            let (w, h) = (tile.0.min(131 - x), tile.1.min(97 - y));
            let row = |y: u32| ((y * 131 + x) as usize * 4)..((y * 131 + x + w) as usize * 4);
            let data = (y..y + h).flat_map(|y| &image.data[row(y)]).copied();
            tiles.push((Image::new(w, h, 8, true, data.collect()), (x, y)));
        }
        let (origin, source) = ((3, 5), (120, 90));
        for turn in 0..8 {
            let xform = GridTransform {
                swap_xy: turn & 1 != 0,
                flip_x: turn & 2 != 0,
                flip_y: turn & 4 != 0,
            };
            let whole = xform.output_size(source.0, source.1);
            for size in [(1, 1), (7, 3), (31, 29), (64, 50), (89, 88), whole] {
                let canvas = Canvas::turned(origin, source, size, xform);
                for (step, threads) in [(0, 1), (1, 3)] {
                    let part = tiles.iter().rev().skip(step).step_by(2);
                    let part: Vec<_> = part.map(|(image, at)| (image, *at)).collect();
                    canvas.draw(&part, threads, &DecodeControl::new());
                }
                // Nothing is kept twice.
                assert!(canvas.bands.iter().all(|band| {
                    let band = lock(band);
                    band.left == 0 && matches!(band.sums, Sums::None)
                }));
                let result = canvas.finish(true);
                assert_eq!((result.width, result.height), size);
                assert!(
                    result.data == expected(&image, origin, source, size, xform),
                    "{xform:?} {size:?}"
                );
            }
        }
    }

    #[test]
    fn sums_are_wide_where_32_bits_would_overflow() {
        let small =
            |source, size| matches!(Canvas::new((0, 0), source, size).blank(0), Sums::Small(_));
        assert!(small((16_843_009, 1), (1, 1)));
        assert!(!small((16_843_010, 1), (1, 1)));
        assert!(small((8207, 4104), (2, 1)));
        // 4105 columns can go to one of the two.
        assert!(!small((8209, 4104), (2, 1)));
        // 255 times 4105 × 4104 exceeds `u32::MAX`.
        let pixel = [255, 128, 1, 254];
        let image = Image::new(4105, 4104, 8, true, pixel.repeat(4105 * 4104));
        let canvas = Canvas::new((0, 0), (4105, 4104), (1, 1));
        canvas.draw(&[(&image, (0, 0))], 1, &DecodeControl::new());
        assert_eq!(canvas.finish(true).data, pixel);
    }
}
