//! From the samples of each component to pixels: chroma to full size, and colours.

use crate::decode::{Component, Picture};
use crate::error::Error;
use crate::parallel::for_each;
use heifer_core::Sample;

/// What to do with the components.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Colour {
    /// They are the channels: gray, RGB or CMYK.
    Same,
    /// Luma and chroma of RGB.
    YCbCr,
    /// CMYK, stored inverted.
    InvertedCmyk,
    /// Luma and chroma of the inverse of CMY, and the inverse of black.
    Ycck,
}

/// Rows given to a thread at a time.
const ROWS: usize = 16;

/// Pixels converted together, enough for the compiler to vectorize.
const PART: usize = 64;

type Part = [u8; PART];

/// Buffers of a thread.
struct Buffers {
    /// A row of each component, at full size.
    planes: Vec<Vec<u8>>,
    line: Vec<u16>,
}

/// The size in bytes of the buffers of a thread, for a picture `width` pixels wide.
pub(crate) fn buffers(width: usize, components: usize) -> usize {
    (width + PART) * components + 2 * (width + 4)
}

/// Writes the channels of a picture, or its first rows.
pub(crate) fn write_samples(
    picture: &Picture,
    colour: Colour,
    threads: usize,
    out: &mut [u8],
) -> Result<(), Error> {
    each_row(
        picture,
        picture.components.len(),
        threads,
        out,
        |planes, row| match planes {
            [only] => row.copy_from_slice(&only[..row.len()]),
            [a, b, c] => {
                let row = row.as_chunks_mut().0;
                match colour {
                    Colour::YCbCr => convert_row([a, b, c], row, |planes, out| {
                        let [red, green, blue] = to_rgb(planes);
                        interleave([&red, &green, &blue], out);
                    }),
                    _ => convert_row([a, b, c], row, interleave),
                }
            }
            [a, b, c, d] if colour != Colour::Same => {
                let row = row.as_chunks_mut().0;
                convert_row([a, b, c, d], row, |planes, out| {
                    let [c, m, y, k] = to_ink(planes, colour);
                    interleave([&c, &m, &y, &k], out);
                });
            }
            all => {
                for (channel, samples) in all.iter().enumerate() {
                    let targets = row[channel..].iter_mut().step_by(all.len());
                    for (target, &sample) in targets.zip(samples) {
                        *target = sample;
                    }
                }
            }
        },
    )
}

/// Writes a picture of 1, 3 or 4 components as RGBA.
pub(crate) fn write_rgba<S: Sample>(
    picture: &Picture,
    colour: Colour,
    threads: usize,
    out: &mut [S],
) -> Result<(), Error> {
    each_row(picture, 4, threads, out, |planes, row| {
        let row = row.as_chunks_mut().0;
        match planes {
            [gray] => convert_row([gray], row, |[gray], out| rgba([gray, gray, gray], out)),
            [a, b, c] if colour == Colour::YCbCr => convert_row([a, b, c], row, |planes, out| {
                let [red, green, blue] = to_rgb(planes);
                rgba([&red, &green, &blue], out);
            }),
            [a, b, c] => convert_row([a, b, c], row, rgba),
            [a, b, c, d] => convert_row([a, b, c, d], row, |planes, out| {
                let [c, m, y, k] = to_ink(planes, colour);
                let [red, green, blue] = [c, m, y].map(|ink| without_ink(&ink, &k));
                rgba([&red, &green, &blue], out);
            }),
            _ => {}
        }
    })
}

/// Brings the components of each row to full size, and calls `write` with them.
#[inline(always)]
fn each_row<T: Send>(
    picture: &Picture,
    channels: usize,
    threads: usize,
    out: &mut [T],
    write: impl Fn(&[Vec<u8>], &mut [T]) + Sync,
) -> Result<(), Error> {
    let width = picture.width;
    let state = || Buffers {
        // One more for `widen`, whose pairs may go after the end.
        planes: vec![vec![0; width.next_multiple_of(PART) + 1]; picture.components.len()],
        line: Vec::with_capacity(width + 2),
    };
    let mut jobs = out.chunks_mut(width * channels * ROWS).enumerate();
    for_each(
        threads,
        state,
        |_| jobs.next(),
        |buffers, (index, rows)| {
            for (y, row) in (index * ROWS..).zip(rows.chunks_exact_mut(width * channels)) {
                for (component, target) in picture.components.iter().zip(&mut buffers.planes) {
                    component.upsample(y, picture.factors, width, target, &mut buffers.line);
                }
                write(&buffers.planes, row);
            }
            Ok(())
        },
    )
}

/// Converts the pixels of a row, `PART` at a time.
#[inline(always)]
fn convert_row<T: Copy + Default, const CHANNELS: usize, const N: usize>(
    planes: [&Vec<u8>; CHANNELS],
    row: &mut [[T; N]],
    convert: impl Fn([&Part; CHANNELS], &mut [[T; N]; PART]),
) {
    let planes = planes.map(|plane| plane.as_chunks::<PART>().0);
    for (index, pixels) in row.chunks_mut(PART).enumerate() {
        let parts = planes.map(|plane| &plane[index]);
        if let Some(pixels) = pixels.first_chunk_mut() {
            convert(parts, pixels);
        } else {
            let mut converted = [[T::default(); N]; PART];
            convert(parts, &mut converted);
            pixels.copy_from_slice(&converted[..pixels.len()]);
        }
    }
}

#[inline(always)]
fn interleave<const N: usize>(planes: [&Part; N], out: &mut [[u8; N]; PART]) {
    for index in 0..PART {
        out[index] = planes.map(|plane| plane[index]);
    }
}

#[inline(always)]
fn rgba<S: Sample>([red, green, blue]: [&Part; 3], out: &mut [[S; 4]; PART]) {
    for index in 0..PART {
        out[index] =
            [red[index], green[index], blue[index], 255].map(|value| S::from_u16(value.into()));
    }
}

/// Planes, not pixels: interleaved in the same loop, they would be stored byte by byte.
#[inline(always)]
fn to_rgb([y, cb, cr]: [&Part; 3]) -> [Part; 3] {
    let (mut red, mut green, mut blue) = ([0; PART], [0; PART], [0; PART]);
    for index in 0..PART {
        [red[index], green[index], blue[index]] = ycbcr_to_rgb(y[index], cb[index], cr[index]);
    }
    [red, green, blue]
}

/// Cyan, magenta, yellow and black, where 0 is no ink.
#[inline(always)]
fn to_ink([a, b, c, d]: [&Part; 4], colour: Colour) -> [Part; 4] {
    match colour {
        Colour::Ycck => {
            // As stored, the inks are inverted, and what the luma and chroma give is inverted too.
            let [cyan, magenta, yellow] = to_rgb([a, b, c]);
            [cyan, magenta, yellow, d.map(|value| 255 - value)]
        }
        Colour::InvertedCmyk => [a, b, c, d].map(|plane| plane.map(|value| 255 - value)),
        Colour::Same | Colour::YCbCr => [*a, *b, *c, *d],
    }
}

/// What an ink and black leave of a colour.
#[inline(always)]
fn without_ink(ink: &Part, black: &Part) -> Part {
    let mut colour = [0; PART];
    for index in 0..PART {
        let product = u32::from(255 - ink[index]) * u32::from(255 - black[index]);
        colour[index] = ((product + 127) / 255) as u8;
    }
    colour
}

/// The conversion of JPEG, with the rounding of the IJG code.
#[inline(always)]
pub fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = i16::from(y);
    let cb = i16::from(cb) - 128;
    let cr = i16::from(cr) - 128;
    // The coefficients 1.402, -0.34414, -0.71414 and 1.772 times 2^16, less a whole number that is
    // added apart: what is left fits 16 bits, which vectorizes better.
    let scale = |sum: i32| ((sum + 32768) >> 16) as i16;
    let (cb32, cr32) = (i32::from(cb), i32::from(cr));
    [
        y + cr + scale(26345 * cr32),
        y - cr + scale(18734 * cr32 - 22554 * cb32),
        y + 2 * cb + scale(-14942 * cb32),
    ]
    .map(|value| value.clamp(0, 255) as u8)
}

impl Component {
    /// Writes row `y` of the picture. Halved components are interpolated, with 3/4 of the nearest
    /// sample and 1/4 of the next one in each direction. The other ones repeat the nearest sample,
    /// also when the ratio is not whole. `line` is a buffer, and `factors` are the largest ones.
    fn upsample(
        &self,
        y: usize,
        factors: (usize, usize),
        width: usize,
        target: &mut [u8],
        line: &mut Vec<u16>,
    ) {
        let (horizontal, vertical) = (self.layout.horizontal, self.layout.vertical);
        // The nearest sample of number `at` out of `large`, for a component with `small` of them.
        let nearest = |at: usize, small: usize, large: usize| (2 * at + 1) * small / (2 * large);
        let near = self.row(nearest(y, vertical, factors.1));
        let next = if y % 2 == 0 {
            (y / 2).saturating_sub(1)
        } else {
            (y / 2 + 1).min(self.height - 1)
        };
        let whole = factors.0 % horizontal == 0 && factors.1 % vertical == 0;
        let ratio = (factors.0 / horizontal, factors.1 / vertical);
        // The IJG code repeats samples instead when there are two or fewer.
        match ratio {
            _ if !whole => {
                for (x, target) in target[..width].iter_mut().enumerate() {
                    *target = near[nearest(x, horizontal, factors.0)];
                }
            }
            (1, 1) => target[..width].copy_from_slice(near),
            (1, 2) => {
                let round = 1 + y as i32 % 2;
                for ((target, &a), &b) in target.iter_mut().zip(near).zip(self.row(next)) {
                    *target = ((3 * i32::from(a) + i32::from(b) + round) >> 2) as u8;
                }
            }
            (2, 1) if self.width > 2 => {
                line.clear();
                line.push(u16::from(near[0]));
                line.extend(near.iter().map(|&sample| u16::from(sample)));
                widen::<2>(line, target, 1, 2);
            }
            (2, 2) if self.width > 2 => {
                line.clear();
                line.push(0);
                let pairs = near.iter().zip(self.row(next));
                line.extend(pairs.map(|(&a, &b)| 3 * u16::from(a) + u16::from(b)));
                line[0] = line[1];
                widen::<4>(line, target, 8, 7);
            }
            _ => {
                for (part, &sample) in target[..width].chunks_mut(ratio.0).zip(near) {
                    part.fill(sample);
                }
            }
        }
    }
}

/// Writes two samples for each value of `line` but the first, which repeats the second.
fn widen<const SHIFT: u32>(line: &mut Vec<u16>, target: &mut [u8], left: u16, right: u16) {
    line.push(line[line.len() - 1]);
    let values = line.iter().zip(&line[1..]).zip(&line[2..]);
    for (pair, ((&before, &value), &after)) in target.as_chunks_mut::<2>().0.iter_mut().zip(values)
    {
        *pair = [
            ((3 * value + before + left) >> SHIFT) as u8,
            ((3 * value + after + right) >> SHIFT) as u8,
        ];
    }
}
