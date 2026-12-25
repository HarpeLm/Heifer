//! The filters of the rows.

use crate::Error;

/// Undoes a filter. `pixel` is the size of a pixel, at least 1 byte, and `previous` the row above,
/// or zeros.
pub(crate) fn unfilter(
    filter: u8,
    pixel: usize,
    previous: &[u8],
    row: &mut [u8],
) -> Result<(), Error> {
    match filter {
        0 => {}
        2 => {
            for (byte, above) in row.iter_mut().zip(previous) {
                *byte = byte.wrapping_add(*above);
            }
        }
        1 | 3 | 4 => match pixel {
            1 => with_left::<1>(filter, previous, row),
            2 => with_left::<2>(filter, previous, row),
            3 => with_left::<3>(filter, previous, row),
            4 => with_left::<4>(filter, previous, row),
            6 => with_left::<6>(filter, previous, row),
            _ => with_left::<8>(filter, previous, row),
        },
        _ => return Err(Error::Corrupt("filter")),
    }
    Ok(())
}

/// The filters that use the pixel on the left, for pixels of `N` bytes.
fn with_left<const N: usize>(filter: u8, previous: &[u8], row: &mut [u8]) {
    let pixels = row.as_chunks_mut::<N>().0.iter_mut();
    let pixels = pixels.zip(previous.as_chunks::<N>().0);
    let mut left = [0; N];
    match filter {
        1 => {
            for (pixel, _) in pixels {
                for (byte, left) in pixel.iter_mut().zip(&mut left) {
                    *left = byte.wrapping_add(*left);
                    *byte = *left;
                }
            }
        }
        3 => {
            for (pixel, above) in pixels {
                for ((byte, left), &above) in pixel.iter_mut().zip(&mut left).zip(above) {
                    let average = (u16::from(*left) + u16::from(above)) >> 1;
                    *left = byte.wrapping_add(average as u8);
                    *byte = *left;
                }
            }
        }
        _ => {
            let mut corner = [0; N];
            for (pixel, above) in pixels {
                for index in 0..N {
                    let paeth = paeth(left[index], above[index], corner[index]);
                    left[index] = pixel[index].wrapping_add(paeth);
                }
                *pixel = left;
                corner = *above;
            }
        }
    }
}

/// Of the three neighbours, the closest to `left + above - corner`.
fn paeth(left: u8, above: u8, corner: u8) -> u8 {
    let (a, b, c) = (i16::from(left), i16::from(above), i16::from(corner));
    let (to_left, to_above) = ((b - c).abs(), (a - c).abs());
    let to_corner = (a + b - 2 * c).abs();
    let nearest = if to_above <= to_corner { above } else { corner };
    if to_left <= to_above && to_left <= to_corner {
        left
    } else {
        nearest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The filters as the specification writes them, byte by byte.
    fn reference(filter: u8, pixel: usize, previous: &[u8], row: &mut [u8]) {
        for index in 0..row.len() {
            let left = |row: &[u8]| index.checked_sub(pixel).map_or(0, |i| i32::from(row[i]));
            let (a, b, c) = (left(row), i32::from(previous[index]), left(previous));
            let p = a + b - c;
            let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
            let predicted = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                _ if pa <= pb && pa <= pc => a,
                _ if pb <= pc => b,
                _ => c,
            };
            row[index] = row[index].wrapping_add(predicted as u8);
        }
    }

    #[test]
    fn filters_follow_the_specification() {
        let mut state = 7u32;
        let mut random = |_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        for pixel in [1, 2, 3, 4, 6, 8] {
            for count in [1, 2, 3, 15, 16, 17, 333] {
                for filter in 0..5 {
                    let previous: Vec<u8> = (0..pixel * count).map(&mut random).collect();
                    let mut row: Vec<u8> = (0..pixel * count).map(&mut random).collect();
                    let mut expected = row.clone();
                    reference(filter, pixel, &previous, &mut expected);
                    unfilter(filter, pixel, &previous, &mut row).unwrap();
                    assert_eq!(row, expected, "{filter} {pixel} {count}");
                }
            }
        }
        assert!(unfilter(5, 1, &[0], &mut [0]).is_err());
    }
}
