//! Conversion of the 4:2:0 planes to RGBA or RGB, with the same rounding as libwebp.

use super::{YuvImage, available};

/// Pixels converted at a time.
const LANES: usize = 16;

/// Pixels that make starting one more thread worth it.
const PIXELS_PER_THREAD: usize = 1 << 17;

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
        let threads = available(threads).clamp(1, (width * height / PIXELS_PER_THREAD).max(1));
        let rows = height.div_ceil(threads);
        let planes = &Planes {
            y: &self.y,
            u: &self.u,
            v: &self.v,
            width,
            starts: [0, 0],
        };
        let mut bands = rgba.chunks_mut(rows * width * 4).enumerate();
        let first = bands.next();
        std::thread::scope(|scope| {
            for (i, band) in bands {
                scope.spawn(move || planes.convert_rows(i * rows, 4, band));
            }
            if let Some((_, band)) = first {
                planes.convert_rows(0, 4, band);
            }
        });
        rgba
    }
}

/// Consecutive lines of the planes of a picture.
pub(super) struct Planes<'a> {
    pub(super) y: &'a [u8],
    pub(super) u: &'a [u8],
    pub(super) v: &'a [u8],
    /// Picture width in luma pixels.
    pub(super) width: usize,
    /// Which lines of the picture are the first ones, in luma and in chroma.
    pub(super) starts: [usize; 2],
}

impl Planes<'_> {
    /// Converts the rows from `first_row` that fit in `out`, which has 4 or 3 channels.
    pub(super) fn convert_rows(&self, first_row: usize, channels: usize, out: &mut [u8]) {
        let width = self.width;
        let chroma_width = width.div_ceil(2);
        let last_chroma = self.starts[1] + self.u.len() / chroma_width - 1;
        let mut u = vec![0; 2 * chroma_width];
        let mut v = u.clone();
        let mut rgb = [(); 3].map(|()| vec![0; if channels == 3 { width } else { 0 }]);
        for (i, out) in out.chunks_exact_mut(width * channels).enumerate() {
            let y = first_row + i;
            let near = y / 2;
            // Even rows are closer to the chroma row above theirs, odd ones to the one below.
            let far = if y % 2 == 0 {
                near.saturating_sub(1)
            } else {
                (near + 1).min(last_chroma)
            };
            let row = |y: usize| {
                (y - self.starts[1]) * chroma_width..(y - self.starts[1] + 1) * chroma_width
            };
            upsample(&self.u[row(near)], &self.u[row(far)], &mut u);
            upsample(&self.v[row(near)], &self.v[row(far)], &mut v);
            let luma = &self.y[(y - self.starts[0]) * width..][..width];
            if channels == 3 {
                convert_row_rgb(luma, &u, &v, &mut rgb, out);
            } else {
                convert_row(luma, &u, &v, out);
            }
        }
    }
}

/// Doubles a chroma row: each sample is 9/16 of the nearest one, 3/16 of the next ones across and
/// down, and 1/16 of the diagonal one. `near` and `far` are the two rows around the pixels.
fn upsample(near: &[u8], far: &[u8], out: &mut [u8]) {
    let last = near.len() - 1;
    let vertical = |near: u8, far: u8| 3 * u16::from(near) + u16::from(far);
    // At both ends the next sample across is the nearest one again.
    let edge = |i: usize| ((vertical(near[i], far[i]) + 2) >> 2) as u8;
    out[0] = edge(0);
    out[2 * last + 1] = edge(last);
    // Between two samples there are two pixels.
    let (pairs, _) = out[1..].as_chunks_mut::<2>();
    let (near, near_next) = (&near[..last], &near[1..]);
    let (far, far_next) = (&far[..last], &far[1..]);
    for (i, pair) in pairs[..last].iter_mut().enumerate() {
        let (a, b) = (
            vertical(near[i], far[i]),
            vertical(near_next[i], far_next[i]),
        );
        *pair = [((3 * a + b + 8) >> 4) as u8, ((a + 3 * b + 8) >> 4) as u8];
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

/// Converts a row to RGB, by way of a row of each colour: the compiler has fast code to put those
/// together.
fn convert_row_rgb(y: &[u8], u: &[u8], v: &[u8], rgb: &mut [Vec<u8>; 3], out: &mut [u8]) {
    let [red, green, blue] = rgb;
    let colours = red.iter_mut().zip(&mut *green).zip(&mut *blue);
    for (((r, g), b), ((&y, &u), &v)) in colours.zip(y.iter().zip(u).zip(v)) {
        [*r, *g, *b] = pixel(y, u, v).map(|value| value as u8);
    }
    let colours = red.iter().zip(&*green).zip(&*blue);
    for (out, ((&r, &g), &b)) in out.as_chunks_mut::<3>().0.iter_mut().zip(colours) {
        *out = [r, g, b];
    }
}

/// Converts 16 pixels to RGBA.
#[inline(always)]
fn convert(y: &[u8; LANES], u: &[u8; LANES], v: &[u8; LANES]) -> [u8; LANES * 4] {
    // Pixels are put together in two steps, which keeps the vectors full.
    let (mut red_green, mut blue_alpha) = ([0; LANES], [0; LANES]);
    for i in 0..LANES {
        let [r, g, b] = pixel(y[i], u[i], v[i]);
        red_green[i] = r | g << 8;
        blue_alpha[i] = b | 0xff00;
    }
    let mut out = [0; LANES * 4];
    let (pixels, _) = out.as_chunks_mut::<4>();
    for (i, px) in pixels.iter_mut().enumerate() {
        *px = (u32::from(red_green[i]) | u32::from(blue_alpha[i]) << 16).to_le_bytes();
    }
    out
}

/// BT.601 limited range to RGB, in 16-bit fixed point: 14 bits of factor and 8 of pixel, of which
/// the last 8 are dropped before the additions.
#[inline(always)]
fn pixel(y: u8, u: u8, v: u8) -> [u16; 3] {
    // `px * factor / 256`, split so that 16 bits are always enough.
    let scale = |px: u8, factor: u16| {
        let px = u16::from(px);
        px * (factor >> 8) + ((px * (factor & 0xff)) >> 8)
    };
    let clamp = |v: u16| (v >> 6).min(255);
    let luma = scale(y, 19077);
    // The offsets put black at 0; saturating there is the lower clamp.
    [
        clamp((luma + scale(v, 26149)).saturating_sub(14234)),
        clamp((luma + 8708).saturating_sub(scale(u, 6419) + scale(v, 13320))),
        clamp((luma + scale(u, 33050)).saturating_sub(17685)),
    ]
}
