//! Alpha plane of lossy images: the `ALPH` chunk (RFC 9649 §2.7.1.2).

use crate::{Error, vp8l};

/// Decodes the payload of an `ALPH` chunk, which starts with a byte of flags. Returns one byte per
/// pixel.
///
/// The caller bounds the number of pixels.
pub fn decode(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, Error> {
    let (&flags, data) = data.split_first().ok_or(Error::UnexpectedEof)?;
    let (compression, filter) = (flags & 3, flags >> 2 & 3);
    // Bit 4 tells that the encoder reduced the number of levels: nothing to undo. The bits above
    // are reserved, and libwebp refuses the file when one is set.
    if flags >> 5 != 0 {
        return Err(Error::Invalid("reserved alpha flags"));
    }
    let mut plane = match compression {
        0 => {
            let pixels = u64::from(width) * u64::from(height);
            let pixels = usize::try_from(pixels).map_err(|_| Error::TooLarge)?;
            data.get(..pixels).ok_or(Error::UnexpectedEof)?.to_vec()
        }
        1 => vp8l::decode_alpha(data, width, height)?,
        _ => return Err(Error::Invalid("alpha compression method")),
    };
    unfilter(filter, &mut plane, width as usize);
    Ok(plane)
}

/// Undoes the filter in place. Whatever it is, the first row is predicted from the left and the
/// first column from above.
fn unfilter(filter: u8, plane: &mut [u8], width: usize) {
    if filter == 0 || plane.is_empty() {
        return;
    }
    add_left(&mut plane[..width]);
    for start in (width..plane.len()).step_by(width) {
        let (above, row) = plane[start - width..].split_at_mut(width);
        let row = &mut row[..width];
        match filter {
            1 => {
                row[0] = row[0].wrapping_add(above[0]);
                add_left(row);
            }
            2 => {
                for (pixel, above) in row.iter_mut().zip(above) {
                    *pixel = pixel.wrapping_add(*above);
                }
            }
            _ => add_gradient(above, row),
        }
    }
}

/// Adds to each pixel the one on its left.
fn add_left(row: &mut [u8]) {
    let mut left = 0u8;
    for pixel in row {
        left = left.wrapping_add(*pixel);
        *pixel = left;
    }
}

/// Adds to each pixel `left + top - top_left`, clamped.
fn add_gradient(above: &[u8], row: &mut [u8]) {
    let mut left = row[0].wrapping_add(above[0]);
    row[0] = left;
    for (pixel, above) in row[1..].iter_mut().zip(above.windows(2)) {
        let gradient = i16::from(left) + i16::from(above[1]) - i16::from(above[0]);
        left = pixel.wrapping_add(gradient.clamp(0, 255) as u8);
        *pixel = left;
    }
}

/// Pixels that make starting one more thread worth it.
const PIXELS_PER_THREAD: usize = 1 << 19;

/// Stores the plane in the alpha channel of `rgba`, on up to `threads` threads.
pub(crate) fn store(plane: &[u8], rgba: &mut [u8], threads: usize) {
    let threads = threads.clamp(1, plane.len() / PIXELS_PER_THREAD + 1);
    let band = plane.len().div_ceil(threads).max(1);
    let mut bands = plane.chunks(band).zip(rgba.chunks_mut(4 * band));
    let first = bands.next();
    std::thread::scope(|scope| {
        for (plane, rgba) in bands {
            scope.spawn(move || store_band(plane, rgba));
        }
        if let Some((plane, rgba)) = first {
            store_band(plane, rgba);
        }
    });
}

fn store_band(plane: &[u8], rgba: &mut [u8]) {
    for (pixel, &alpha) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(plane) {
        let color = u32::from_le_bytes(*pixel) & 0x00FF_FFFF;
        *pixel = (color | u32::from(alpha) << 24).to_le_bytes();
    }
}
