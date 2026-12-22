//! Alpha plane of lossy images: the `ALPH` chunk (RFC 9649 §2.7.1.2).

use crate::vp8l::threads::{effective, map};
use crate::{Error, SpeedPreset, vp8l};

/// What decoders add back to each value. The order is that of the numbers in the bitstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    None,
    Horizontal,
    Vertical,
    Gradient,
}

const FILTERS: [Filter; 4] = [
    Filter::None,
    Filter::Horizontal,
    Filter::Vertical,
    Filter::Gradient,
];

/// Value of the compression field of the flags.
pub(crate) const VP8L: u8 = 1;

/// Encodes an alpha plane, without loss, as the payload of an `ALPH` chunk.
///
/// `threads` is the number of threads (`0` = one per core; always one on WASM). The output does not
/// depend on it.
pub fn encode(
    width: u32,
    height: u32,
    alpha: &[u8],
    speed: SpeedPreset,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    vp8l::check_alpha(width, height, alpha)?;
    let threads = effective(threads);
    let row = width as usize;
    let mut filters: Vec<Filter> = match speed {
        SpeedPreset::Slow | SpeedPreset::Thorough => FILTERS.to_vec(),
        SpeedPreset::Fast | SpeedPreset::Medium => {
            let mut bits = map(FILTERS.len(), threads, |i| {
                vp8l::estimate_alpha(row, &filtered(alpha, row, FILTERS[i]))
            });
            // The estimate has one predictor for the plane. Choosing one for each tile, as Medium
            // does, gains more without a filter.
            if speed == SpeedPreset::Medium {
                bits[0] *= 0.8;
            }
            let best = (0..FILTERS.len()).min_by(|&a, &b| bits[a].total_cmp(&bits[b]));
            best.map(|i| FILTERS[i]).into_iter().collect()
        }
    };
    let try_all = |filters: &[Filter], speed| {
        let together = threads.min(filters.len());
        map(filters.len(), together, |i| {
            let plane = filtered(alpha, row, filters[i]);
            vp8l::encode_alpha(width, height, &plane, speed, threads.div_ceil(together))
        })
    };
    if speed == SpeedPreset::Slow {
        // Searching takes long: leave out what a faster preset finds more than 10% worse
        // than the best, or no smaller than the plane.
        let sizes: Vec<usize> = try_all(&filters, SpeedPreset::Thorough)
            .into_iter()
            .map(|r| r.map(|s| s.len()))
            .collect::<Result<_, _>>()?;
        let limit = sizes.iter().min().map_or(0, |&s| s + s / 10);
        let mut sizes = sizes.into_iter();
        filters.retain(|_| sizes.next().is_some_and(|s| s <= limit && s < alpha.len()));
    }
    let trials = try_all(&filters, speed);
    let mut best = (0, alpha.to_vec());
    for (filter, stream) in filters.into_iter().zip(trials) {
        let stream = stream?;
        if stream.len() < best.1.len() {
            best = (VP8L | (filter as u8) << 2, stream);
        }
    }
    let (flags, mut payload) = best;
    payload.insert(0, flags);
    Ok(payload)
}

/// The plane minus the predictions of `filter`. Where there is no pixel above or to the left, all
/// filters predict from the other one, and zero for the first pixel.
fn filtered(alpha: &[u8], width: usize, filter: Filter) -> Vec<u8> {
    let mut out = alpha.to_vec();
    if filter == Filter::None {
        return out;
    }
    for (v, left) in out[1..width].iter_mut().zip(alpha) {
        *v = v.wrapping_sub(*left);
    }
    let rows = out[width..].chunks_exact_mut(width);
    for ((out, above), row) in rows
        .zip(alpha.chunks_exact(width))
        .zip(alpha[width..].chunks_exact(width))
    {
        out[0] = out[0].wrapping_sub(above[0]);
        let pixels = out[1..].iter_mut().zip(row).zip(&above[1..]).zip(above);
        for (((v, &left), &top), &corner) in pixels {
            *v = v.wrapping_sub(match filter {
                Filter::None => 0,
                Filter::Horizontal => left,
                Filter::Vertical => top,
                Filter::Gradient => {
                    let sum = i16::from(left) + i16::from(top) - i16::from(corner);
                    sum.clamp(0, 255) as u8
                }
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRESETS: [SpeedPreset; 4] = [
        SpeedPreset::Fast,
        SpeedPreset::Medium,
        SpeedPreset::Thorough,
        SpeedPreset::Slow,
    ];

    /// The plane of a payload, by the rules of RFC 9649 §2.7.1.2.
    fn decode(payload: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut out = if payload[0] & 3 == 1 {
            let data = &payload[1..];
            heifer_webp_dec::vp8l::decode_alpha(data, width as u32, height as u32).unwrap()
        } else {
            payload[1..].to_vec()
        };
        for i in 0..out.len() {
            let left = (i % width > 0).then(|| out[i - 1]);
            let above = (i >= width).then(|| out[i - width]);
            let predicted = match (payload[0] >> 2, left, above) {
                (0, ..) | (_, None, None) => 0,
                (_, Some(only), None) | (_, None, Some(only)) => only,
                (1, Some(left), _) => left,
                (2, _, Some(above)) => above,
                (_, Some(left), Some(above)) => {
                    let sum = i32::from(left) + i32::from(above) - i32::from(out[i - width - 1]);
                    sum.clamp(0, 255) as u8
                }
            };
            out[i] = out[i].wrapping_add(predicted);
        }
        out
    }

    #[test]
    fn every_filter_is_undone() {
        for (width, height) in [(1, 1), (1, 9), (9, 1), (2, 2), (33, 20)] {
            let plane: Vec<u8> = (0..width * height)
                .map(|i| (i * i * 7 + i / 3) as u8)
                .collect();
            for filter in FILTERS {
                let mut payload = vec![(filter as u8) << 2];
                payload.extend(filtered(&plane, width, filter));
                assert_eq!(decode(&payload, width, height), plane, "{filter:?}");
            }
        }
    }

    #[test]
    fn planes_come_back_and_filters_pay() {
        let (width, height) = (150, 70);
        let plane = |f: fn(usize, usize) -> usize| -> Vec<u8> {
            (0..width * height)
                .map(|i| f(i % width, i / width) as u8)
                .collect()
        };
        let ramp = plane(|x, y| x * x / 90 + y * y / 20);
        let mask = plane(|x, y| usize::from(x * x + y * y < 6000) * 255);
        let mut seed = 1u32;
        let random = std::iter::repeat_with(|| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        });
        let noise: Vec<u8> = random.take(width * height).collect();
        for speed in PRESETS {
            let encoded = |plane: &[u8]| {
                let one = encode(width as u32, height as u32, plane, speed, 1).unwrap();
                let all = encode(width as u32, height as u32, plane, speed, 0).unwrap();
                assert!(one == all, "{speed:?}: the bytes depend on the threads");
                assert!(decode(&one, width, height) == plane, "{speed:?}");
                assert!(one.len() <= plane.len() + 1);
                one
            };
            assert_ne!(encoded(&ramp)[0] >> 2, 0, "{speed:?}: no filter");
            encoded(&mask);
            assert_eq!(encoded(&noise)[0], 0, "{speed:?}: noise is not raw");
        }
    }

    #[test]
    fn bad_sizes_are_errors() {
        for (w, h, len) in [
            (0, 1, 0),
            (1, 0, 0),
            (2, 2, 3),
            (2, 2, 5),
            (16384, 1, 16384),
        ] {
            assert!(encode(w, h, &vec![0; len], SpeedPreset::Fast, 1).is_err());
        }
    }
}
