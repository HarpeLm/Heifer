//! Conversion to RGBA or RGB of each row of macroblocks as soon as it is final, while it is in the cache.

use std::sync::{Mutex, MutexGuard, PoisonError};

use super::color::Planes;
use super::filter::OVERLAP;
use super::recon::Band;

/// Lines of a strip above its macroblocks, in luma and in chroma. A row of macroblocks makes the
/// lines final up to `OVERLAP` before its end, and the pixels of the last ones need the chroma of
/// the next row: they are converted with it.
const ABOVE: [usize; 2] = [9, 5];
const LINES: [usize; 2] = [ABOVE[0] + 16, ABOVE[1] + 8];

/// The final lines that a row leaves to the next one: 5 of luma, then one of U and one of V. The row
/// holds the lock until they are there.
pub(super) type Tail = Mutex<Vec<u8>>;

/// A tail of the right size from the start: a row that stops early leaves it as it is, and the next
/// one may still read it before it stops too.
pub(super) fn new_tail([width, chroma_width]: [usize; 2]) -> Tail {
    Mutex::new(vec![0; 5 * width + 2 * chroma_width])
}

/// The planes around a row of macroblocks.
pub(super) struct Strip {
    /// Picture width and height, in luma and in chroma pixels.
    widths: [usize; 2],
    heights: [usize; 2],
    planes: [Vec<u8>; 3],
}

impl Strip {
    pub(super) fn new(widths: [usize; 2], heights: [usize; 2]) -> Self {
        let plane = |i: usize| vec![0; widths[i] * LINES[i]];
        Self {
            widths,
            heights,
            planes: [plane(0), plane(1), plane(1)],
        }
    }

    /// The lines that the row of macroblocks `mb_y` makes final.
    pub(super) fn band(&mut self, mb_y: usize) -> Band<'_> {
        let last = (mb_y + 1) * 16 >= self.heights[0];
        let mut plane = 0;
        let planes = self.planes.each_mut().map(|lines| {
            let i = plane.min(1);
            plane += 1;
            let from = ABOVE[i] - if mb_y == 0 { 0 } else { OVERLAP };
            let to = LINES[i] - if last { 0 } else { OVERLAP };
            &mut lines[from * self.widths[i]..to * self.widths[i]]
        });
        Band {
            planes,
            widths: self.widths,
        }
    }

    /// Takes the lines that the previous row left in `above`, then leaves the last ones of this row
    /// in `tail`. In this order, no thread can be so far ahead that it uses `above` again.
    pub(super) fn join(&mut self, above: Option<&Tail>, mut tail: MutexGuard<'_, Vec<u8>>) {
        let [width, chroma_width] = self.widths;
        let [y, u, v] = &mut self.planes;
        if let Some(above) = above {
            let above = above.lock().unwrap_or_else(PoisonError::into_inner);
            let (luma, chroma) = above.split_at(5 * width);
            let (above_u, above_v) = chroma.split_at(chroma_width);
            y[..luma.len()].copy_from_slice(luma);
            u[..chroma_width].copy_from_slice(above_u);
            v[..chroma_width].copy_from_slice(above_v);
        }
        tail.clear();
        tail.extend(&y[16 * width..][..5 * width]);
        tail.extend(&u[8 * chroma_width..][..chroma_width]);
        tail.extend(&v[8 * chroma_width..][..chroma_width]);
    }

    /// Converts the lines of [`pixel_lines`] to `out`, once they are joined.
    pub(super) fn convert(&self, mb_y: usize, channels: usize, out: &mut [u8]) {
        let width = self.widths[0];
        // Only the lines inside the picture.
        let starts = [
            (16 * mb_y).saturating_sub(ABOVE[0]),
            (8 * mb_y).saturating_sub(ABOVE[1]),
        ];
        let lines = |plane: usize, i: usize| {
            let size = [16, 8][i];
            let from = starts[i] + ABOVE[i] - size * mb_y;
            let to = LINES[i].min(self.heights[i] + ABOVE[i] - size * mb_y);
            &self.planes[plane][from * self.widths[i]..to * self.widths[i]]
        };
        let planes = Planes {
            y: lines(0, 0),
            u: lines(1, 1),
            v: lines(2, 1),
            width,
            starts,
        };
        planes.convert_rows(starts[0], channels, out);
    }
}

/// How many lines of the picture the row of macroblocks `mb_y` converts.
pub(super) fn pixel_lines(mb_y: usize, height: usize) -> usize {
    let end = |mb_y: usize| (16 * mb_y).saturating_sub(ABOVE[0]);
    let to = if (mb_y + 1) * 16 >= height {
        height
    } else {
        end(mb_y + 1)
    };
    to - end(mb_y)
}
