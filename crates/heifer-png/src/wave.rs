//! Undoes the filters of rows of 8-bit samples while they are converted to pixels.
//!
//! Most filters need the pixel on the left, so a row alone makes the processor wait. Here each of
//! several rows is one pixel behind the row above it: in a step, they need nothing from each
//! other, and vectors hold a pixel of each.

use crate::{Error, Sample};

/// The most rows that go together, and the size of a pixel of each, in 4 bytes.
pub(crate) const ROWS: usize = 16;
const BYTES: usize = 4 * ROWS;

/// Cycles per pixel of a row alone, by filter, and of `ROWS` together.
const ALONE: [usize; 5] = [0, 4, 0, 10, 16];
const TOGETHER: usize = 64;

/// Converts filtered rows of `I` bytes per pixel to `O` samples per pixel: as many, or RGBA.
/// `above` is the row before the first one, or zeros, as long as all rows.
pub(crate) fn unfilter<'a, S: Sample, const I: usize, const O: usize>(
    mut filtered: &[u8],
    mut above: &'a [[S; O]],
    mut out: &'a mut [[S; O]],
) -> Result<(), Error> {
    let width = above.len();
    let size = 1 + width * I;
    while !out.is_empty() {
        // The rows from the next one, if it is slow alone, to the last one that is.
        let (mut rows, mut cycles) = (1, 0);
        for (index, row) in filtered.chunks_exact(size).take(ROWS).enumerate() {
            let alone = ALONE.get(usize::from(row[0]));
            let alone = *alone.ok_or(Error::Corrupt("filter"))?;
            if alone > 0 {
                rows = index + 1;
                cycles += alone;
            } else if index == 0 {
                break;
            }
        }
        // The first and last pixels of narrow rows cost too much.
        if cycles < TOGETHER || width < ROWS {
            rows = 1;
        }
        let (now, rest) = out.split_at_mut(rows * width);
        let (data, left) = filtered.split_at(rows * size);
        if rows == 1 {
            single::<S, I, O>(data, above, now);
        } else {
            wave::<S, I, O>(data, above, now, rows);
        }
        above = &now[(rows - 1) * width..];
        (filtered, out) = (left, rest);
    }
    Ok(())
}

/// The samples of a pixel of `I` bytes.
#[inline(always)]
fn show<S: Sample, const I: usize, const O: usize>(pixel: [u8; 4]) -> [S; O] {
    let [a, b, c, _] = pixel;
    let pixel = match (I, O) {
        (1, 4) => [a, a, a, 255],
        (2, 4) => [a, a, a, b],
        (3, 4) => [a, b, c, 255],
        _ => pixel,
    };
    std::array::from_fn(|index| S::from_u16(pixel[index].into()))
}

/// The bytes of a pixel that `show` gave, then others.
#[inline(always)]
fn hide<S: Sample, const I: usize, const O: usize>(pixel: &[S; O]) -> [u8; 4] {
    let byte = |index: usize| pixel[index.min(O - 1)].to_u16() as u8;
    [
        byte(0),
        byte(if I == 2 { O - 1 } else { 1 }),
        byte(2),
        byte(3),
    ]
}

fn single<S: Sample, const I: usize, const O: usize>(
    filtered: &[u8],
    above: &[[S; O]],
    out: &mut [[S; O]],
) {
    let (filter, filtered) = filtered.split_at(1);
    let above = above.iter().map(hide::<S, I, O>);
    let pixels = filtered.as_chunks::<I>().0.iter().zip(above).zip(out);
    let add = |pixel: &[u8; I], other: [u8; 4]| {
        let mut sum = [0; 4];
        for index in 0..I {
            sum[index] = pixel[index].wrapping_add(other[index]);
        }
        sum
    };
    let mut left = [0; 4];
    match filter[0] {
        0 => pixels.for_each(|((pixel, _), out)| *out = show::<S, I, O>(add(pixel, [0; 4]))),
        2 => pixels.for_each(|((pixel, above), out)| *out = show::<S, I, O>(add(pixel, above))),
        1 => {
            for ((pixel, _), out) in pixels {
                left = add(pixel, left);
                *out = show::<S, I, O>(left);
            }
        }
        3 => {
            for ((pixel, above), out) in pixels {
                left = add(pixel, std::array::from_fn(|i| average(left[i], above[i])));
                *out = show::<S, I, O>(left);
            }
        }
        _ => {
            let mut corner = [0; 4];
            for ((pixel, above), out) in pixels {
                let paeth = std::array::from_fn(|i| paeth(left[i], above[i], corner[i]));
                left = add(pixel, paeth);
                corner = above;
                *out = show::<S, I, O>(left);
            }
        }
    }
}

/// The pixels of a step, after the one above the first of them.
type Step = [u8; 4 + BYTES];

/// Undoes the filters of up to `ROWS` rows.
fn wave<S: Sample, const I: usize, const O: usize>(
    filtered: &[u8],
    above: &[[S; O]],
    out: &mut [[S; O]],
    rows: usize,
) {
    let width = above.len();
    let size = 1 + width * I;
    let mut masks = [[0; BYTES]; 4];
    for (index, row) in filtered.chunks_exact(size).enumerate() {
        if let Some(mask) = masks.get_mut(usize::from(row[0]).wrapping_sub(1)) {
            mask[4 * index..][..4].fill(255);
        }
    }
    let paeth = filtered.chunks_exact(size).all(|row| row[0] == 4);
    let (mut now, mut last, mut before) = ([0; 4 + BYTES], [0; 4 + BYTES], [0; 4 + BYTES]);
    let mut pixels = [0; BYTES];
    for step in 0..width + rows - 1 {
        (now, last, before) = (before, now, last);
        if let Some(above) = above.get(step) {
            last[..4].copy_from_slice(&hide::<S, I, O>(above));
        }
        // The rows that have a pixel in this step. From one to the next, it is a row further, but
        // a pixel behind.
        let range = (step + 1).saturating_sub(width)..rows.min(step + 1);
        let start = 1 + step * I + range.start * (size - I);
        let lanes = pixels.as_chunks_mut::<4>().0[range.clone()].iter_mut();
        if I == 3 {
            // Four bytes at once, with the one before the pixel.
            for (lane, data) in lanes.zip(filtered[start - 1..].chunks(size - I)) {
                if let Some(data) = data.first_chunk::<4>() {
                    *lane = (u32::from_le_bytes(*data) >> 8).to_le_bytes();
                }
            }
        } else {
            for (lane, data) in lanes.zip(filtered[start..].chunks(size - I)) {
                if let Some(data) = data.first_chunk::<I>() {
                    lane[..I].copy_from_slice(data);
                }
            }
        }
        if paeth {
            advance::<true>(&last, &before, &pixels, &masks, &mut now);
        } else {
            advance::<false>(&last, &before, &pixels, &masks, &mut now);
        }
        let lanes = &mut now.as_chunks_mut::<4>().0[1..];
        let lines = out[step + range.start * (width - 1)..].chunks_mut((width - 1).max(1));
        for (line, lane) in lines.zip(&lanes[range]) {
            line[0] = show::<S, I, O>(*lane);
        }
        // The next row starts, with nothing on its left.
        if let Some(lane) = lanes.get_mut(step + 1) {
            *lane = [0; 4];
        }
    }
}

/// Undoes the filters of the pixels of a step, from those of the two steps before it. The masks
/// tell the rows of the filters 1 to 4, which are all 4 if `PAETH`.
#[inline(always)]
fn advance<const PAETH: bool>(
    last: &Step,
    before: &Step,
    pixels: &[u8; BYTES],
    masks: &[[u8; BYTES]; 4],
    now: &mut Step,
) {
    for index in 0..BYTES {
        let (left, above, corner) = (last[4 + index], last[index], before[index]);
        let mut predicted = paeth(left, above, corner);
        if !PAETH {
            predicted = predicted & masks[3][index]
                | average(left, above) & masks[2][index]
                | above & masks[1][index]
                | left & masks[0][index];
        }
        now[4 + index] = predicted.wrapping_add(pixels[index]);
    }
}

#[inline(always)]
fn average(a: u8, b: u8) -> u8 {
    (a & b) + ((a ^ b) >> 1)
}

/// The Paeth predictor. Its estimate is as far from the lower neighbour as the higher one is from
/// the corner, and the other way round; so the distances to compare fit in bytes.
#[inline(always)]
fn paeth(left: u8, above: u8, corner: u8) -> u8 {
    let (low, high) = (left.min(above), left.max(above));
    let to_low = high.saturating_sub(corner);
    let to_high = corner.saturating_sub(low);
    // The distance to the corner is the difference of these two.
    let nearest = if to_low.saturating_sub(to_high) >= to_high {
        high
    } else {
        corner
    };
    if to_high.saturating_sub(to_low) >= to_low {
        low
    } else {
        nearest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unfilter::unfilter as reference;

    #[test]
    fn paeth_follows_the_specification() {
        for corner in 0..=255u8 {
            for left in 0..=255u8 {
                for above in 0..=255u8 {
                    // The first pixel becomes `left`, and the second one is the predictor.
                    let first = left.wrapping_sub(paeth(0, corner, 0));
                    let mut row = [first, 0];
                    reference(4, 1, &[corner, above], &mut row).unwrap();
                    assert_eq!(row, [left, paeth(left, above, corner)]);
                }
            }
        }
    }

    fn check<const I: usize, const O: usize>(width: usize, rows: usize, filters: &[u8]) {
        let mut state = 7u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8 >> (state >> 21 & 7)
        };
        let mut filtered = Vec::new();
        for row in 0..rows {
            filtered.push(filters[row * 7 % 11 % filters.len()]);
            filtered.extend((0..width * I).map(|_| random()));
        }
        let mut previous = vec![0; width * I];
        let mut expected = Vec::new();
        for row in filtered.chunks_exact(1 + width * I) {
            let mut row = row.to_vec();
            let filter = row.remove(0);
            reference(filter, I, &previous, &mut row).unwrap();
            for pixel in row.chunks_exact(I) {
                let mut bytes = [0; 4];
                bytes[..I].copy_from_slice(pixel);
                expected.extend(show::<u16, I, O>(bytes));
            }
            previous = row;
        }
        let mut out = vec![[0; O]; width * rows];
        unfilter::<u16, I, O>(&filtered, &vec![[0; O]; width], &mut out).unwrap();
        assert!(out.as_flattened() == expected, "{I} {O} {width} {rows}");
    }

    #[test]
    fn rows_together_are_the_same_as_alone() {
        for width in [1, 2, 3, 15, 16, 17, 40] {
            for rows in [1, 5, 16, 17, 50] {
                for filters in [
                    &[4][..],
                    &[0, 1, 2, 3, 4],
                    &[1],
                    &[2, 4],
                    &[3, 0, 0, 0],
                    &[2],
                ] {
                    check::<1, 1>(width, rows, filters);
                    check::<1, 4>(width, rows, filters);
                    check::<2, 2>(width, rows, filters);
                    check::<2, 4>(width, rows, filters);
                    check::<3, 3>(width, rows, filters);
                    check::<3, 4>(width, rows, filters);
                    check::<4, 4>(width, rows, filters);
                }
            }
        }
        let mut out = [[0u8; 1]; 2];
        assert!(unfilter::<u8, 1, 1>(&[4, 0, 5, 0], &[[0]], &mut out).is_err());
    }
}
