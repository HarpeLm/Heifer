//! RGBA to the 4:2:0 planes of VP8: BT.601, limited range.

use crate::still::has_alpha;

use super::fit::{fit_brightness, fit_colours};
use super::threads::for_each_item;

/// Luma up to this looks black, and from [`WHITE`] on white.
pub const BLACK: u8 = 16;
pub const WHITE: u8 = 235;

/// The part that shows of `error`, how much `luma` is above another one.
#[inline(always)]
pub fn visible(luma: i16, error: i16) -> i16 {
    let error = if luma <= i16::from(BLACK) {
        error.min(0)
    } else {
        error
    };
    if luma >= i16::from(WHITE) {
        error.max(0)
    } else {
        error
    }
}

/// The picture, padded to whole macroblocks by repeating its last column and row.
pub struct Planes {
    pub mb_w: usize,
    pub mb_h: usize,
    /// Luma, `16 * mb_w` wide.
    pub y: Vec<u8>,
    /// Both chroma planes, `8 * mb_w` wide.
    pub uv: [Vec<u8>; 2],
    /// How much an error in each macroblock matters given its alpha: 1 when opaque, 0 when hidden.
    pub coverage: Vec<f32>,
}

const Y: [i32; 3] = [16839, 33059, 6420];
const UV: [[i32; 3]; 2] = [[-9719, -19081, 28800], [28800, -24116, -4684]];

impl Planes {
    /// `rgba` must hold `width * height` pixels; both sizes are at least 1. `sharp`: see
    /// [`Config::sharp_yuv`](super::Config::sharp_yuv).
    pub fn from_rgba(
        width: usize,
        height: usize,
        rgba: &[u8],
        sharp: bool,
        threads: usize,
    ) -> Self {
        let (mb_w, mb_h) = (width.div_ceil(16), height.div_ceil(16));
        let mut y = vec![0u8; mb_w * mb_h * 256];
        let mut u = vec![0u8; mb_w * mb_h * 64];
        let mut v = vec![0u8; mb_w * mb_h * 64];
        let stride = mb_w * 16;
        let rows = y
            .chunks_exact_mut(stride * 16)
            .zip(u.chunks_exact_mut(stride * 4))
            .zip(v.chunks_exact_mut(stride * 4))
            .enumerate();
        for_each_item(rows, threads, |(mb_y, ((y, u), v))| {
            let line = |i: usize| {
                let row = (mb_y * 16 + i).min(height - 1);
                &rgba[row * width * 4..][..width * 4]
            };
            for i in 0..8 {
                let (top, bottom) = (line(2 * i), line(2 * i + 1));
                let (y0, y1) = y[2 * i * stride..][..2 * stride].split_at_mut(stride);
                luma_row(top, &mut y0[..width]);
                luma_row(bottom, &mut y1[..width]);
                let half = stride / 2;
                chroma_rows(
                    top,
                    bottom,
                    &mut u[i * half..][..width.div_ceil(2)],
                    &mut v[i * half..][..width.div_ceil(2)],
                );
                pad(y0, width);
                pad(y1, width);
                pad(&mut u[i * half..][..half], width.div_ceil(2));
                pad(&mut v[i * half..][..half], width.div_ceil(2));
            }
        });
        let half = mb_w * 8;
        let uv = [u, v].map(|plane| {
            if sharp {
                plane
            } else {
                sharpen(&plane, half, threads)
            }
        });
        let mut out = Self {
            mb_w,
            mb_h,
            y,
            uv,
            coverage: coverage(width, rgba, threads),
        };
        if sharp {
            fit_colours(&mut out, width, height, rgba, threads);
        } else {
            fit_brightness(&mut out, width, height, rgba, threads);
        }
        out
    }
}

/// See [`Planes::coverage`]: the error over white and over black goes with the square of alpha. Only
/// with its square root for the most opaque macroblock: a faint picture is looked at for what it
/// shows, and its alpha and headers take their bytes whatever the colours do.
fn coverage(width: usize, rgba: &[u8], threads: usize) -> Vec<f32> {
    let mb_w = width.div_ceil(16);
    let mut out = vec![0f32; mb_w * rgba.len().div_ceil(width * 4 * 16)];
    let rows = out.chunks_exact_mut(mb_w).zip(rgba.chunks(width * 4 * 16));
    for_each_item(rows, threads, |(out, rgba)| {
        if !has_alpha(rgba) {
            return out.fill(1.0);
        }
        for line in rgba.chunks_exact(width * 4) {
            for (sum, px) in out.iter_mut().zip(line.chunks(16 * 4)) {
                let squares = px
                    .chunks_exact(4)
                    .map(|px| u32::from(px[3]) * u32::from(px[3]));
                *sum += squares.sum::<u32>() as f32;
            }
        }
        let lines = rgba.len() / (width * 4);
        for (x, sum) in out.iter_mut().enumerate() {
            let columns = (width - x * 16).min(16);
            *sum /= (lines * columns * 255 * 255) as f32;
        }
    });
    let most = out.iter().copied().fold(0.0, f32::max);
    if most > 0.0 {
        out.iter_mut().for_each(|c| *c /= most.powf(0.75));
    }
    out
}

/// Undoes some of the blur that averaging four pixels, then the decoder's interpolation, add up to:
/// the interpolated chroma comes closer to the original at the edges of colours.
fn sharpen(plane: &[u8], stride: usize, threads: usize) -> Vec<u8> {
    // Over 16. More gains on photos, but overshoots at the hard edges of graphics.
    const AMOUNT: i32 = 6;
    let mut out = vec![0u8; plane.len()];
    let last = plane.len() / stride - 1;
    let rows = out.chunks_exact_mut(stride * 8).enumerate();
    for_each_item(rows, threads, |(band, out)| {
        let mut columns = vec![0i32; stride + 2];
        for (i, out) in out.chunks_exact_mut(stride).enumerate() {
            let y = band * 8 + i;
            let row = |y: usize| &plane[y * stride..][..stride];
            let (above, here, below) = (row(y.saturating_sub(1)), row(y), row((y + 1).min(last)));
            for (((c, &a), &h), &b) in columns[1..].iter_mut().zip(above).zip(here).zip(below) {
                *c = 3 * (i32::from(a) + i32::from(b)) + 10 * i32::from(h);
            }
            columns[0] = columns[1];
            columns[stride + 1] = columns[stride];
            let sides = columns.iter().zip(&columns[1..]).zip(&columns[2..]);
            for ((v, &h), ((&l, &c), &r)) in out.iter_mut().zip(here).zip(sides) {
                let blurred = 3 * (l + r) + 10 * c;
                let h = i32::from(h) << 8;
                *v = ((h * 16 + AMOUNT * (h - blurred) + (1 << 11)) >> 12).clamp(0, 255) as u8;
            }
        }
    });
    out
}

fn pad(row: &mut [u8], width: usize) {
    let last = row[width - 1];
    row[width..].fill(last);
}

fn luma_row(rgba: &[u8], out: &mut [u8]) {
    for (px, y) in rgba.chunks_exact(4).zip(out) {
        let sum = Y[0] * i32::from(px[0]) + Y[1] * i32::from(px[1]) + Y[2] * i32::from(px[2]);
        *y = ((sum + (16 << 16) + (1 << 15)) >> 16) as u8;
    }
}

fn chroma_rows(top: &[u8], bottom: &[u8], u: &mut [u8], v: &mut [u8]) {
    let pairs = top.len() / 8;
    let put = |a: &[u8], b: &[u8], c: &[u8], d: &[u8], u: &mut u8, v: &mut u8| {
        let sum: [i32; 3] = std::array::from_fn(|i| {
            i32::from(a[i]) + i32::from(b[i]) + i32::from(c[i]) + i32::from(d[i])
        });
        let chroma = |m: [i32; 3]| {
            let v = m[0] * sum[0] + m[1] * sum[1] + m[2] * sum[2];
            // Four pixels: two more bits. The result is within 16..=240.
            ((v + (128 << 18) + (1 << 17)) >> 18) as u8
        };
        *u = chroma(UV[0]);
        *v = chroma(UV[1]);
    };
    for (((a, b), u), v) in top
        .chunks_exact(8)
        .zip(bottom.chunks_exact(8))
        .zip(u.iter_mut())
        .zip(v.iter_mut())
    {
        put(&a[..4], &a[4..], &b[..4], &b[4..], u, v);
    }
    if top.len() % 8 != 0 {
        let (a, b) = (&top[pairs * 8..], &bottom[pairs * 8..]);
        put(a, a, b, b, &mut u[pairs], &mut v[pairs]);
    }
}
