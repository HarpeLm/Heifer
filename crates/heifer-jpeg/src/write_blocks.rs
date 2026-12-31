//! From the pixels of a whole file to its coefficients, with the values of libjpeg: the colours are
//! converted to 8 bits before chroma is made smaller.

use std::ops::Range;

use crate::encode::{BLUE, Block, Divisors, LUMA, RED, quantization, repeat_last, weigh};
use crate::parallel::{for_each, threads};
use crate::{ChromaSampling, EncodeOptions, Error};

/// The coefficients of an image.
pub(crate) struct Picture {
    pub(crate) components: Vec<Component>,
    /// Units (T.81 A.2.3) in a row of them.
    pub(crate) columns: usize,
    /// For each row of units, the blocks of each component that are in the image, row by row.
    pub(crate) bands: Vec<[Vec<Block>; 3]>,
}

/// The size of a component.
pub(crate) struct Component {
    /// Blocks of a unit, horizontally and vertically: 1 or 2.
    pub(crate) across: usize,
    pub(crate) down: usize,
    /// Blocks in a row.
    wide: usize,
    /// Rows of blocks.
    high: usize,
}

impl Picture {
    /// Gives the blocks of `units` in the order of interleaved scans, with their component.
    /// `None` is a block outside the image.
    #[inline(always)]
    pub(crate) fn visit(&self, units: Range<usize>, mut each: impl FnMut(usize, Option<&Block>)) {
        for unit in units {
            let (row, column) = (unit / self.columns, unit % self.columns);
            for (index, component) in self.components.iter().enumerate() {
                let blocks = &self.bands[row][index];
                for y in 0..component.down {
                    for x in 0..component.across {
                        let x = column * component.across + x;
                        let inside = x < component.wide;
                        let block = blocks.get(y * component.wide + x).filter(|_| inside);
                        each(index, block);
                    }
                }
            }
        }
    }
}

/// Computes the coefficients. `read` gives a row of the image: gray or RGB.
pub(crate) fn picture(
    [width, height]: [usize; 2],
    channels: usize,
    options: &EncodeOptions,
    read: impl Fn(usize, &mut [u8]) + Sync,
) -> Result<Picture, Error> {
    let (across, down) = match options.sampling {
        _ if channels == 1 => (1, 1),
        ChromaSampling::Yuv420 => (2, 2),
        ChromaSampling::Yuv422 => (2, 1),
        ChromaSampling::Yuv444 => (1, 1),
    };
    let components: Vec<_> = [(across, down), (1, 1), (1, 1)][..channels]
        .iter()
        .map(|&(h, v)| Component {
            across: h,
            down: v,
            wide: (width * h).div_ceil(8 * across),
            high: (height * v).div_ceil(8 * down),
        })
        .collect();
    let divisors = quantization(options.quality).each_ref().map(Divisors::new);
    let rows = 8 * down;
    let mut bands: Vec<[Vec<Block>; 3]> = Vec::new();
    bands.resize_with(height.div_ceil(rows), Default::default);

    // Colours are converted 32 pixels at a time.
    let stride = width.next_multiple_of(32);
    let state = || {
        // A line of pixels, chroma before it is made smaller, and the three components.
        let full = if channels == 3 { stride * down } else { 0 };
        let chroma = if channels == 3 {
            stride / across * 8
        } else {
            0
        };
        (
            vec![0; stride * channels],
            [full; 2].map(|size| vec![0; size]),
            [stride * rows, chroma, chroma].map(|size| vec![0; size]),
        )
    };
    let threads = threads(options.max_threads, width * height).min(bands.len());
    let mut items = bands.iter_mut().enumerate();
    for_each(
        threads,
        state,
        |_| items.next(),
        |(line, full, planes), (row, band)| {
            let first = row * rows;
            let count = rows.min(height - first);
            for y in 0..count {
                let (pixels, edge) = line.split_at_mut(width * channels);
                read(first + y, pixels);
                // The last pixel again and again, on the right of the image.
                let last = &pixels[pixels.len() - channels..];
                edge.chunks_exact_mut(channels)
                    .for_each(|pixel| pixel.copy_from_slice(last));
                let [luma, blue, red] = &mut *planes;
                let luma = &mut luma[y * stride..][..stride];
                if channels == 1 {
                    luma.copy_from_slice(line);
                    continue;
                }
                let line_of_two = y % down * stride;
                let [full_blue, full_red] = &mut *full;
                convert(
                    line,
                    luma,
                    &mut full_blue[line_of_two..][..stride],
                    &mut full_red[line_of_two..][..stride],
                );
                let last = y + 1 == count;
                if y % down + 1 < down && !last {
                    continue;
                }
                for (full, plane) in [(full_blue, blue), (full_red, red)] {
                    repeat_last(full, stride, y % down + 1);
                    let out = &mut plane[y / down * (stride / across)..][..stride / across];
                    reduce(full, out, across, down);
                }
            }
            for (index, component) in components.iter().enumerate() {
                let plane = &mut planes[index];
                let stride = stride * component.across / across;
                // The last row too, below the image.
                repeat_last(plane, stride, (count * component.down).div_ceil(down));
                let rows = component.down.min(component.high - component.down * row);
                band[index].reserve_exact(rows * component.wide);
                for y in 0..rows {
                    band[index].extend((0..component.wide).map(|x| {
                        Block::new(plane, stride, 8 * (y * stride + x), &divisors[index.min(1)])
                    }));
                }
            }
            Ok(())
        },
    )?;
    Ok(Picture {
        columns: width.div_ceil(8 * across),
        components,
        bands,
    })
}

/// Converts rows of whole groups of 32 pixels.
fn convert(rgb: &[u8], luma: &mut [u8], blue: &mut [u8], red: &mut [u8]) {
    let out = luma.as_chunks_mut::<32>().0.iter_mut();
    let out = out.zip(blue.as_chunks_mut::<32>().0);
    let out = out.zip(red.as_chunks_mut::<32>().0);
    for (((luma, blue), red), pixels) in out.zip(rgb.as_chunks::<96>().0) {
        for i in 0..32 {
            let pixel = [0, 1, 2].map(|channel| u16::from(pixels[3 * i + channel]));
            let [r, g, b] = pixel;
            luma[i] = (weigh(pixel, LUMA, 32768) >> 16) as u8;
            blue[i] = (weigh([255 - r, 255 - g, b], BLUE, 0xFFFF) >> 16) as u8;
            red[i] = (weigh([r, 255 - g, 255 - b], RED, 0xFFFF) >> 16) as u8;
        }
    }
}

/// Averages `across` samples of `down` rows. Halves go up and down in turn, like in libjpeg.
fn reduce(full: &[u8], out: &mut [u8], across: usize, down: usize) {
    let (above, below) = full.split_at(full.len() / down);
    match (across, down) {
        (2, 1) => {
            let pairs = above.as_chunks::<2>().0;
            for ((out, &[a, b]), odd) in out.iter_mut().zip(pairs).zip([0, 1].into_iter().cycle()) {
                *out = ((u16::from(a) + u16::from(b) + odd) >> 1) as u8;
            }
        }
        (2, 2) => {
            let pairs = above
                .as_chunks::<2>()
                .0
                .iter()
                .zip(below.as_chunks::<2>().0);
            for ((out, (&above, &below)), odd) in
                out.iter_mut().zip(pairs).zip([1, 2].into_iter().cycle())
            {
                let sum: u16 = [above, below]
                    .as_flattened()
                    .iter()
                    .map(|&x| u16::from(x))
                    .sum();
                *out = ((sum + odd) >> 2) as u8;
            }
        }
        _ => out.copy_from_slice(above),
    }
}
