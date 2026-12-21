//! Inverse transforms of the green channel alone, for alpha planes.

use super::pixels::GreenAlpha;
use super::transform::{Blocks, Transform};

/// Undoes `transforms`, and returns the green channel. `None` when it depends on the others.
pub(super) fn undo_transforms(
    transforms: &[Transform],
    pixels: &[GreenAlpha],
    coded_width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let (palette, blocks) = match transforms {
        [] => (None, None),
        [Transform::Palette(palette)] => (Some(palette), None),
        [Transform::Predictor(blocks)] => (None, Some(blocks)),
        [Transform::Palette(palette), Transform::Predictor(blocks)] => {
            (Some(palette), Some(blocks))
        }
        _ => return None,
    };
    if blocks.is_some_and(|blocks| !is_alpha_flat(blocks, pixels, coded_width)) {
        return None;
    }
    let mut plane: Vec<u8> = pixels.iter().map(|&[green, _]| green).collect();
    if let Some(blocks) = blocks {
        undo_predictor(blocks, &mut plane, coded_width);
    }
    Some(match palette {
        Some(palette) => palette.undo_green(plane, height),
        None => plane,
    })
}

/// Whether alpha is the same everywhere once the predictor is undone. Then the only predictor that
/// mixes the channels, the choice of the nearest of two pixels, only depends on green.
fn is_alpha_flat(blocks: &Blocks, pixels: &[GreenAlpha], width: usize) -> bool {
    // The first pixel is a difference with opaque black, and so are those of mode 0.
    let first = pixels[0][1];
    let mut wrong = 0;
    for (y, row) in pixels.chunks_exact(width).enumerate() {
        if y == 0 {
            wrong |= row[1..].iter().fold(0, |any, pixel| any | pixel[1]);
            continue;
        }
        // The first pixel of a row uses the one above.
        wrong |= row[0][1];
        let modes = blocks.row(y, width);
        for (i, (row, mode)) in row.chunks(1 << blocks.bits).zip(modes).enumerate() {
            let expected = if is_black(mode[1]) { first } else { 0 };
            let row = &row[usize::from(i == 0)..];
            wrong |= row.iter().fold(0, |any, p| any | (p[1] ^ expected));
        }
    }
    wrong == 0
}

/// Whether a predictor always gives opaque black.
fn is_black(mode: u8) -> bool {
    matches!(mode & 15, 0 | 14 | 15)
}

/// Undoes the predictor transform (RFC 9649 §3.5.1) in place.
fn undo_predictor(blocks: &Blocks, plane: &mut [u8], width: usize) {
    add_left(0, &mut plane[..width]);
    // The row above, then the first pixel of the row: it is at the top right of the last one.
    let mut above = vec![0; width + 1];
    above[..width].copy_from_slice(&plane[..width]);
    for (y, row) in plane.chunks_exact_mut(width).enumerate().skip(1) {
        row[0] = row[0].wrapping_add(above[0]);
        above[width] = row[0];
        let mut x = 1;
        let mut modes = blocks.row(y, width).iter().map(|block| block[1] & 15);
        let mut mode = modes.next();
        let mut end = 0;
        while let Some(now) = mode {
            // The run of blocks with the same predictor.
            loop {
                end += 1 << blocks.bits;
                mode = modes.next();
                if mode != Some(now) {
                    break;
                }
            }
            let end = end.min(width);
            if x < end {
                let (before, row) = row.split_at_mut(x);
                predict(now, before[x - 1], &above[x - 1..=end], &mut row[..end - x]);
                x = end;
            }
        }
        above[..width].copy_from_slice(row);
    }
}

/// Undoes the predictor `mode` on a run of pixels. `left` is the pixel before them, and `above`
/// goes from the one at the top left of the first to the one at the top right of the last.
fn predict(mode: u8, left: u8, above: &[u8], row: &mut [u8]) {
    match mode {
        1 => add_left(left, row),
        2 => from_above(above, row, |_, top, _| top),
        3 => from_above(above, row, |_, _, top_right| top_right),
        4 => from_above(above, row, |top_left, _, _| top_left),
        5 => from_left(left, above, row, |left, _, top, top_right| {
            average(average(left, top_right), top)
        }),
        6 => from_left(left, above, row, |left, top_left, _, _| {
            average(left, top_left)
        }),
        7 => from_left(left, above, row, |left, _, top, _| average(left, top)),
        8 => from_above(above, row, |top_left, top, _| average(top_left, top)),
        9 => from_above(above, row, |_, top, top_right| average(top, top_right)),
        10 => from_left(left, above, row, |left, top_left, top, top_right| {
            average(average(left, top_left), average(top, top_right))
        }),
        11 => from_left(left, above, row, |left, top_left, top, _| {
            // `left` is as far from `left + top - top_left` as `top` is from `top_left`.
            if top.abs_diff(top_left) < left.abs_diff(top_left) {
                left
            } else {
                top
            }
        }),
        12 => add_gradient(left, above, row),
        13 => from_left(left, above, row, |left, top_left, top, _| {
            let mean = average(left, top);
            mean.saturating_add(mean.saturating_sub(top_left) >> 1)
                .saturating_sub(top_left.saturating_sub(mean) >> 1)
        }),
        _ => debug_assert!(is_black(mode)),
    }
}

/// Adds to each pixel the one on its left; `left` is the one before the first.
pub(crate) fn add_left(mut left: u8, row: &mut [u8]) {
    for pixel in row {
        left = left.wrapping_add(*pixel);
        *pixel = left;
    }
}

/// Adds to each pixel `left + top - top_left`, clamped. `left` is the pixel before the first, and
/// `above` starts with the one at its top left.
pub(crate) fn add_gradient(mut left: u8, above: &[u8], row: &mut [u8]) {
    for (pixel, above) in row.iter_mut().zip(above.windows(2)) {
        let sum = i16::from(left) + i16::from(above[1]) - i16::from(above[0]);
        left = pixel.wrapping_add(sum.clamp(0, 255) as u8);
        *pixel = left;
    }
}

/// Adds predictions made from the pixels at the top left, top and top right.
#[inline(always)]
fn from_above(above: &[u8], row: &mut [u8], prediction: impl Fn(u8, u8, u8) -> u8) {
    let len = row.len();
    let (top_left, top, top_right) = (&above[..len], &above[1..=len], &above[2..len + 2]);
    for i in 0..len {
        row[i] = row[i].wrapping_add(prediction(top_left[i], top[i], top_right[i]));
    }
}

/// Adds predictions made from the pixels on the left, at the top left, top and top right.
#[inline(always)]
fn from_left(
    mut left: u8,
    above: &[u8],
    row: &mut [u8],
    prediction: impl Fn(u8, u8, u8, u8) -> u8,
) {
    let len = row.len();
    let (top_left, top, top_right) = (&above[..len], &above[1..=len], &above[2..len + 2]);
    for i in 0..len {
        left = row[i].wrapping_add(prediction(left, top_left[i], top[i], top_right[i]));
        row[i] = left;
    }
}

/// Mean, rounded down.
#[inline(always)]
fn average(a: u8, b: u8) -> u8 {
    ((u16::from(a) + u16::from(b)) >> 1) as u8
}
