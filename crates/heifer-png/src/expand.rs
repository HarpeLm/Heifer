//! From the rows of a file to samples.

use crate::{ColorType, Sample};

/// How the file stores its pixels, with its colours.
pub(crate) struct Format {
    pub(crate) color: ColorType,
    pub(crate) depth: u8,
    /// The RGBA colours of a palette, or of gray samples that need more than a copy.
    pub(crate) table: Option<Box<[[u8; 4]; 256]>>,
    /// The colour that is transparent, if it is not in `table`.
    pub(crate) key: Option<[u16; 3]>,
    pub(crate) has_alpha: bool,
}

impl Format {
    /// Bits per pixel in the file.
    pub(crate) fn bits(&self) -> u8 {
        self.depth
            * match self.color {
                ColorType::Gray | ColorType::Palette => 1,
                ColorType::GrayAlpha => 2,
                ColorType::Rgb => 3,
                ColorType::Rgba => 4,
            }
    }

    /// Samples per pixel once palettes are colours, and transparent ones alpha.
    pub(crate) fn channels(&self) -> usize {
        let gray = matches!(self.color, ColorType::Gray | ColorType::GrayAlpha);
        (if gray { 1 } else { 3 }) + usize::from(self.has_alpha)
    }

    /// Converts a row to `channels` samples per pixel: 4 for RGBA, or [`Self::channels`].
    pub(crate) fn expand<S: Sample>(&self, row: &[u8], channels: usize, out: &mut [S]) {
        match channels {
            1 => self.expand_to::<S, 1>(row, out),
            2 => self.expand_to::<S, 2>(row, out),
            3 => self.expand_to::<S, 3>(row, out),
            _ => self.expand_to::<S, 4>(row, out),
        }
    }

    fn expand_to<S: Sample, const N: usize>(&self, row: &[u8], out: &mut [S]) {
        let out = out.as_chunks_mut::<N>().0;
        let from_u8 = |value: u8| S::from_u16(value.into());
        let from_u16 = |high, low| {
            let value = u16::from_be_bytes([high, low]);
            S::from_u16(if S::depth(16) == 8 {
                to_u8(value).into()
            } else {
                value
            })
        };
        if let Some(table) = &self.table {
            let colour = |index: u8| table[usize::from(index)].map(from_u8);
            if self.depth == 8 {
                return each(row, out, |[index]| colour(index));
            }
            for (pixels, byte) in out.chunks_mut(usize::from(8 / self.depth)).zip(row) {
                let mut byte = u16::from(*byte);
                for pixel in pixels {
                    byte <<= self.depth;
                    *pixel = pick(colour((byte >> 8) as u8));
                    byte &= 255;
                }
            }
            return;
        }
        let opaque = S::from_u16(if self.depth == 16 && S::depth(16) == 16 {
            65535
        } else {
            255
        });
        // The compiler vectorizes the loops without a test.
        let alpha = |colour: [u16; 3]| {
            if self.key == Some(colour) {
                S::default()
            } else {
                opaque
            }
        };
        match (self.color, self.depth == 16, self.key) {
            (ColorType::Gray | ColorType::Palette, false, _) => each(row, out, |[gray]| {
                let gray = from_u8(gray);
                [gray, gray, gray, opaque]
            }),
            (ColorType::Gray | ColorType::Palette, true, None) => {
                each(row, out, |[high, low]| {
                    let gray = from_u16(high, low);
                    [gray, gray, gray, opaque]
                });
            }
            (ColorType::Gray | ColorType::Palette, true, Some(_)) => {
                each(row, out, |[high, low]| {
                    let gray = from_u16(high, low);
                    let alpha = alpha([u16::from_be_bytes([high, low]); 3]);
                    [gray, gray, gray, alpha]
                });
            }
            (ColorType::GrayAlpha, false, _) => each(row, out, |[gray, alpha]| {
                let gray = from_u8(gray);
                [gray, gray, gray, from_u8(alpha)]
            }),
            (ColorType::GrayAlpha, true, _) => each(row, out, |[a, b, c, d]| {
                let gray = from_u16(a, b);
                [gray, gray, gray, from_u16(c, d)]
            }),
            (ColorType::Rgb, false, None) => each(row, out, |[r, g, b]| {
                [from_u8(r), from_u8(g), from_u8(b), opaque]
            }),
            (ColorType::Rgb, false, Some(_)) => each(row, out, |pixel: [u8; 3]| {
                let [r, g, b] = pixel.map(from_u8);
                [r, g, b, alpha(pixel.map(u16::from))]
            }),
            (ColorType::Rgb, true, None) => each(row, out, |[a, b, c, d, e, f]| {
                [from_u16(a, b), from_u16(c, d), from_u16(e, f), opaque]
            }),
            (ColorType::Rgb, true, Some(_)) => each(row, out, |[a, b, c, d, e, f]| {
                let colour = [[a, b], [c, d], [e, f]].map(u16::from_be_bytes);
                let alpha = alpha(colour);
                [from_u16(a, b), from_u16(c, d), from_u16(e, f), alpha]
            }),
            (ColorType::Rgba, false, _) => {
                each(row, out, |pixel: [u8; 4]| pixel.map(from_u8));
            }
            (ColorType::Rgba, true, _) => each(row, out, |[a, b, c, d, e, f, g, h]| {
                [
                    from_u16(a, b),
                    from_u16(c, d),
                    from_u16(e, f),
                    from_u16(g, h),
                ]
            }),
        }
    }
}

/// Converts pixels of `I` bytes, with a function that gives RGBA ones.
#[inline(always)]
fn each<S: Copy, const I: usize, const N: usize>(
    row: &[u8],
    out: &mut [[S; N]],
    convert: impl Fn([u8; I]) -> [S; 4],
) {
    for (pixel, out) in row.as_chunks::<I>().0.iter().zip(out) {
        *out = pick(convert(*pixel));
    }
}

/// The samples of an RGBA pixel that `N` channels keep: gray, gray and alpha, RGB or all.
#[inline(always)]
fn pick<S: Copy, const N: usize>(pixel: [S; 4]) -> [S; N] {
    std::array::from_fn(|index| pixel[if N == 2 && index == 1 { 3 } else { index }])
}

/// From 16 bits to 8, rounded.
#[inline(always)]
pub(crate) fn to_u8(value: u16) -> u8 {
    // The same as (value * 255 + 32767) / 65535, without a division.
    ((u32::from(value) * 255 + 32895) >> 16) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_bits_are_rounded() {
        for value in 0..=u16::MAX {
            let expected = (u32::from(value) * 255 + 32767) / 65535;
            assert_eq!(u32::from(to_u8(value)), expected);
        }
    }

    #[test]
    fn small_indices() {
        let mut table = Box::new([[0; 4]; 256]);
        for (index, colour) in table.iter_mut().enumerate() {
            *colour = [index as u8, 0, 0, 200];
        }
        let mut format = Format {
            color: ColorType::Palette,
            depth: 1,
            table: Some(table),
            key: None,
            has_alpha: true,
        };
        for (depth, expected) in [
            (1, &[1, 0, 1, 1, 0, 0, 0, 1, 0, 1][..]),
            (2, &[2, 3, 0, 1, 1]),
            (4, &[11, 1, 4]),
            (8, &[0xB1, 0x40]),
        ] {
            format.depth = depth;
            let mut out = vec![0u16; expected.len() * 4];
            format.expand(&[0xB1, 0x40], 4, &mut out);
            let expected: Vec<u16> = expected.iter().flat_map(|&i| [i, 0, 0, 200]).collect();
            assert_eq!(out, expected, "{depth}");
        }
    }
}
