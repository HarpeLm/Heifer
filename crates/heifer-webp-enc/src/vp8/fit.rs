//! Fits the planes to what decoders show: they interpolate the chroma, then cut red, green and blue
//! to 0..=255. At the edges of vivid colours both change the picture, its brightness included.

use super::convert::Planes;
use super::threads::for_each_item;

/// Pixels computed at a time.
const LANES: usize = 16;
type Lanes = [i16; LANES];

/// Changes the luma where the colours are cut, for pixels as bright as those of `rgba`.
pub fn fit_brightness(
    planes: &mut Planes,
    width: usize,
    height: usize,
    rgba: &[u8],
    threads: usize,
) {
    // The formula of luma.
    adjust::<false>(planes, (width, height), rgba, [8, 16, 3], threads);
}

/// Changes luma and chroma for pixels close to those of `rgba`.
pub fn fit_colours(planes: &mut Planes, width: usize, height: usize, rgba: &[u8], threads: usize) {
    const ROUNDS: usize = 6;
    for _ in 0..ROUNDS {
        // Halfway between the formula of luma and the mean, best for red, green and blue.
        adjust::<true>(planes, (width, height), rgba, [9, 13, 6], threads);
    }
}

/// Adds to the planes the differences between the picture and what they show. Those of red, green
/// and blue change the luma by `weights`, over 32.
fn adjust<const CHROMA: bool>(
    planes: &mut Planes,
    (width, height): (usize, usize),
    rgba: &[u8],
    weights: [i16; 3],
    threads: usize,
) {
    let (stride, half) = (planes.mb_w * 16, planes.mb_w * 8);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    // Each round only reads the chroma of the one before: the order of the rows does not matter.
    let before = if CHROMA {
        planes.uv.clone()
    } else {
        std::mem::take(&mut planes.uv)
    };
    let mut none = [vec![], vec![]];
    let [u, v] = if CHROMA { &mut planes.uv } else { &mut none };
    let mut chroma: Vec<_> = u
        .chunks_exact_mut(half * 8)
        .zip(v.chunks_exact_mut(half * 8))
        .map(Some)
        .collect();
    chroma.resize_with(planes.mb_h, || None);
    let rows = planes
        .y
        .chunks_exact_mut(stride * 16)
        .zip(chroma)
        .enumerate();
    for_each_item(rows, threads, |(mb_y, (y, mut chroma))| {
        let mut source = vec![0u8; stride * 4];
        let mut shown = [vec![0u8; stride], vec![0u8; stride]];
        let mut sums = [vec![0i16; half], vec![0i16; half]];
        for (i, y) in y.chunks_exact_mut(stride).enumerate() {
            let row = mb_y * 16 + i;
            if row >= height {
                break;
            }
            source[..width * 4].copy_from_slice(&rgba[row * width * 4..][..width * 4]);
            let last = [0, 1, 2, 3].map(|c| source[width * 4 - 4 + c]);
            for px in source[width * 4..].as_chunks_mut::<4>().0 {
                *px = last;
            }

            if !CHROMA && !source.as_chunks().0.iter().any(may_be_cut) {
                continue;
            }
            // Even rows are closer to the chroma row above theirs, odd ones to the one below.
            let near = row / 2;
            let far = if row % 2 == 0 {
                near.saturating_sub(1)
            } else {
                (near + 1).min(chroma_height - 1)
            };
            for (shown, plane) in shown.iter_mut().zip(&before) {
                let line = |row: usize| &plane[row * half..][..chroma_width];
                upsample(line(near), line(far), shown);
            }
            let (y, _) = y.as_chunks_mut::<LANES>();
            let (source, _) = source.as_chunks::<{ LANES * 4 }>();
            let [u, v] = shown.each_ref().map(|s| s.as_chunks::<LANES>().0);
            let [du, dv] = sums
                .each_mut()
                .map(|s| s.as_chunks_mut::<{ LANES / 2 }>().0);
            let lanes = y.iter_mut().zip(source).zip(u).zip(v).zip(du).zip(dv);
            for (((((y, source), u), v), du), dv) in lanes {
                if !CHROMA && !may_be_cut(source) {
                    continue;
                }
                let [r, g, b] = differences::<CHROMA>(y, u, v, source, weights);
                if CHROMA {
                    // Of the four pixels of each sample, over 64.
                    if row % 2 == 0 {
                        (*du, *dv) = ([0; LANES / 2], [0; LANES / 2]);
                    }
                    add_pairs(du, [&r, &g, &b], [-5, -9, 14]);
                    add_pairs(dv, [&r, &g, &b], [14, -12, -2]);
                }
            }
            let y = y.as_flattened_mut();
            let last = y[width - 1];
            y[width..].fill(last);

            let Some((u, v)) = chroma
                .as_mut()
                .filter(|_| row % 2 == 1 || row + 1 == height)
            else {
                continue;
            };
            // The last row of an odd height stands for two. Eleven eighths of the
            // difference, to get there in fewer rounds.
            let shift = if row % 2 == 1 { 9 } else { 8 };
            for (plane, sums) in [u, v].into_iter().zip(&sums) {
                let out = &mut plane[i / 2 * half..][..half];
                for (px, &d) in out.iter_mut().zip(sums) {
                    let change = (i32::from(d) * 11 + (1 << (shift - 1))) >> shift;
                    *px = (i32::from(*px) + change).clamp(0, 255) as u8;
                }
                let last = out[chroma_width - 1];
                out[chroma_width..].fill(last);
            }
        }
        // The rows below the picture repeat its last one.
        let repeat = |plane: &mut [u8], stride: usize, rows: usize| {
            if rows * stride < plane.len() {
                let (inside, below) = plane.split_at_mut(rows * stride);
                for row in below.chunks_exact_mut(stride) {
                    row.copy_from_slice(&inside[(rows - 1) * stride..]);
                }
            }
        };
        repeat(y, stride, height - mb_y * 16);
        if let Some((u, v)) = chroma {
            repeat(u, half, chroma_height - mb_y * 8);
            repeat(v, half, chroma_height - mb_y * 8);
        }
    });
    if !CHROMA {
        planes.uv = before;
    }
}

/// Whether some red, green or blue is close to the ends of its range, with a margin for what the
/// interpolation of the chroma changes.
#[inline(always)]
fn may_be_cut(pixels: &[u8; LANES * 4]) -> bool {
    const MARGIN: u8 = 16;
    let mut close = 0;
    for px in pixels.as_chunks::<4>().0 {
        for &v in &px[..3] {
            close |= u8::from(v < MARGIN) | u8::from(v > 255 - MARGIN);
        }
    }
    close != 0
}

/// Doubles a chroma row as decoders do: each sample is 9/16 of the nearest one, 3/16 of the next
/// ones across and down, and 1/16 of the diagonal one. The last one is repeated to the end of `out`.
fn upsample(near: &[u8], far: &[u8], out: &mut [u8]) {
    let vertical = |near: u8, far: u8| 3 * u16::from(near) + u16::from(far);
    let edge = |i: usize| ((vertical(near[i], far[i]) + 2) >> 2) as u8;
    let last = near.len() - 1;
    out[0] = edge(0);
    out[2 * last + 1..].fill(edge(last));
    let (pairs, _) = out[1..].as_chunks_mut::<2>();
    let (near, near_next) = (&near[..last], &near[1..]);
    let (far, far_next) = (&far[..last], &far[1..]);
    for (i, pair) in pairs[..last].iter_mut().enumerate() {
        let a = vertical(near[i], far[i]);
        let b = vertical(near_next[i], far_next[i]);
        *pair = [((3 * a + b + 8) >> 4) as u8, ((a + 3 * b + 8) >> 4) as u8];
    }
}

/// Four times how much red, green and blue are above what decoders show, before `y` is changed for that.
#[inline(always)]
fn differences<const CHROMA: bool>(
    y: &mut [u8; LANES],
    u: &[u8; LANES],
    v: &[u8; LANES],
    source: &[u8; LANES * 4],
    weights: [i16; 3],
) -> [Lanes; 3] {
    // The arithmetic of the decoder.
    let scale = |px: u8, factor: u16| {
        let px = u16::from(px);
        px * (factor >> 8) + ((px * (factor & 0xff)) >> 8)
    };
    // With two more bits, and without most of the half they add to round: truncations make up for
    // the rest.
    let cut = |v: u16| (v.saturating_sub(20) >> 4).min(4 * 255) as i16;
    let mut out = [[0; LANES]; 3];
    for (c, out) in out.iter_mut().enumerate() {
        for (d, px) in out.iter_mut().zip(source.as_chunks::<4>().0) {
            *d = 4 * i16::from(px[c]);
        }
    }
    let mut shown = [[0; LANES]; 3];
    let [red, green, blue] = &mut shown;
    for i in 0..LANES {
        let luma = scale(y[i], 19077);
        red[i] = cut((luma + scale(v[i], 26149)).saturating_sub(14234));
        green[i] = cut((luma + 8708).saturating_sub(scale(u[i], 6419) + scale(v[i], 13320)));
        blue[i] = cut((luma + scale(u[i], 33050)).saturating_sub(17685));
    }
    for (out, shown) in out.iter_mut().zip(&shown) {
        for (d, shown) in out.iter_mut().zip(shown) {
            *d -= shown;
        }
    }
    let mut change: Lanes = [0; LANES];
    for i in 0..LANES {
        // A component that is cut does not follow luma: the others must change more. Over 8.
        let when_cut = |v: i16, more: i16| if v == 0 || v == 4 * 255 { more } else { 0 };
        let others = 8 + when_cut(shown[0][i], 4) + when_cut(shown[2][i], 1);
        let gain = others.max(when_cut(shown[1][i], 16));
        let sum = out[0][i] * weights[0] + out[1][i] * weights[1] + out[2][i] * weights[2];
        let all = (((sum + 8) >> 4) * gain + 32) >> 6;
        change[i] = if CHROMA || gain > 8 { all } else { 0 };
    }
    for (y, change) in y.iter_mut().zip(change) {
        *y = (i16::from(*y) + change).clamp(0, 255) as u8;
    }
    out
}

/// Adds to each sum the two pixels it covers, weighted, over 16.
#[inline(always)]
fn add_pairs(sums: &mut [i16; LANES / 2], [r, g, b]: [&Lanes; 3], weights: [i16; 3]) {
    let mut all = [0i16; LANES];
    for i in 0..LANES {
        all[i] = (r[i] * weights[0] + g[i] * weights[1] + b[i] * weights[2] + 4) >> 3;
    }
    for (sum, pair) in sums.iter_mut().zip(all.as_chunks::<2>().0) {
        *sum += pair[0] + pair[1];
    }
}
