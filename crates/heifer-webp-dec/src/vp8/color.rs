//! Conversion of the 4:2:0 planes to RGBA, with the same rounding as libwebp.

use super::{YuvImage, available};

/// Pixels converted at a time.
const LANES: usize = 16;

/// Pictures of fewer pixels are converted on one thread.
const MIN_THREADED_PIXELS: usize = 1 << 18;

impl YuvImage {
    /// Converts the picture to opaque 8-bit RGBA on all available cores. Chroma is interpolated
    /// between its four nearest samples; the pixels are those of `dwebp`.
    pub fn to_rgba(&self) -> Vec<u8> {
        self.to_rgba_with_threads(0)
    }

    /// Like [`Self::to_rgba`], on up to `threads` threads; 0 uses all available cores.
    pub fn to_rgba_with_threads(&self, threads: usize) -> Vec<u8> {
        let (width, height) = (self.width as usize, self.height as usize);
        let mut rgba = vec![0; width * height * 4];
        let threads = if width * height < MIN_THREADED_PIXELS {
            1
        } else {
            available(threads)
        };
        let rows = height.div_ceil(threads).max(1);
        let mut bands = rgba.chunks_mut((rows * width * 4).max(1)).enumerate();
        let first = bands.next();
        std::thread::scope(|scope| {
            for (i, band) in bands {
                scope.spawn(move || self.convert_rows(i * rows, band));
            }
            if let Some((_, band)) = first {
                self.convert_rows(0, band);
            }
        });
        rgba
    }

    /// Converts the rows from `first_row` that fit in `out`.
    fn convert_rows(&self, first_row: usize, out: &mut [u8]) {
        let (width, height) = (self.width as usize, self.height as usize);
        let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
        let mut u = vec![0; 2 * chroma_width];
        let mut v = u.clone();
        for (i, out) in out.chunks_exact_mut(width * 4).enumerate() {
            let y = first_row + i;
            let near = y / 2;
            // Even rows are closer to the chroma row above theirs, odd ones to the one below.
            let far = if y % 2 == 0 {
                near.saturating_sub(1)
            } else {
                (near + 1).min(chroma_height - 1)
            };
            let row = |y: usize| y * chroma_width..(y + 1) * chroma_width;
            upsample(&self.u[row(near)], &self.u[row(far)], &mut u);
            upsample(&self.v[row(near)], &self.v[row(far)], &mut v);
            convert_row(&self.y[y * width..][..width], &u, &v, out);
        }
    }
}

/// Doubles a chroma row: each sample is 9/16 of the nearest one, 3/16 of the next ones across and
/// down, and 1/16 of the diagonal one. `near` and `far` are the two rows around the pixels.
fn upsample(near: &[u8], far: &[u8], out: &mut [u8]) {
    let vertical = |i: usize| 3 * u16::from(near[i]) + u16::from(far[i]);
    let last = near.len() - 1;
    let mix = |a: u16, b: u16| ((3 * a + b + 8) >> 4) as u8;
    for i in 0..=last {
        let v = vertical(i);
        out[2 * i] = mix(v, vertical(i.saturating_sub(1)));
        out[2 * i + 1] = mix(v, vertical((i + 1).min(last)));
    }
}

fn convert_row(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8]) {
    let (y_chunks, y_rest) = y.as_chunks::<LANES>();
    let (out_chunks, out_rest) = out.as_chunks_mut::<{ LANES * 4 }>();
    let (u_chunks, _) = u.as_chunks::<LANES>();
    let (v_chunks, _) = v.as_chunks::<LANES>();
    for (((y, u), v), out) in y_chunks.iter().zip(u_chunks).zip(v_chunks).zip(out_chunks) {
        *out = convert(y, u, v);
    }
    if !y_rest.is_empty() {
        let start = y.len() - y_rest.len();
        let pad = |from: &[u8]| {
            let mut px = [0; LANES];
            px[..y_rest.len()].copy_from_slice(&from[start..][..y_rest.len()]);
            px
        };
        let px = convert(&pad(y), &pad(u), &pad(v));
        out_rest.copy_from_slice(&px[..out_rest.len()]);
    }
}

/// BT.601 limited range to RGBA, in 16-bit fixed point: 14 bits of factor and 8 of pixel, of which
/// the last 8 are dropped before the additions.
#[inline(always)]
fn convert(y: &[u8; LANES], u: &[u8; LANES], v: &[u8; LANES]) -> [u8; LANES * 4] {
    let scale = |px: u8, factor: u32| ((u32::from(px) * factor) >> 8) as u16;
    let narrow = |v: u16| (v >> 6).min(255) as u8;
    let mut out = [255; LANES * 4];
    for i in 0..LANES {
        let (y, u, v) = (y[i], u[i], v[i]);
        let luma = scale(y, 19077);
        // The offsets put black at 0; saturating there is the clamp.
        out[4 * i] = narrow((luma + scale(v, 26149)).saturating_sub(14234));
        out[4 * i + 1] = narrow((luma + 8708).saturating_sub(scale(u, 6419) + scale(v, 13320)));
        out[4 * i + 2] = narrow((luma + scale(u, 33050)).saturating_sub(17685));
    }
    out
}
