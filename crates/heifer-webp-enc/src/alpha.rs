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

/// Pixels of a plane that is quick to encode several times: that of an icon, most of the file.
const SMALL: usize = 1 << 14;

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
    let slow = matches!(speed, SpeedPreset::Thorough | SpeedPreset::Slow);
    let hard = slow || (speed == SpeedPreset::Medium && alpha.len() <= SMALL);
    let filters = promising(alpha, row, slow, hard);
    let together = threads.min(filters.len());
    let trials = map(filters.len(), together, |i| {
        let plane = filtered(alpha, row, filters[i]);
        // A plane that no filter suits is one that a predictor would not suit either.
        let predict = filters[i] == Filter::None && (slow || (hard && i > 0));
        vp8l::encode_plane(row, &plane, speed, predict, threads.div_ceil(together))
    });
    let mut best = (0, alpha.to_vec());
    for (filter, stream) in filters.into_iter().zip(trials) {
        if stream.len() < best.1.len() {
            best = (VP8L | (filter as u8) << 2, stream);
        }
    }
    let (flags, mut payload) = best;
    payload.insert(0, flags);
    Ok(payload)
}

/// The filters worth a full encoding, most promising first. With `hard`, no filter is always one of
/// them.
fn promising(alpha: &[u8], width: usize, slow: bool, hard: bool) -> Vec<Filter> {
    // Values that share a pixel once encoded, which their differences would not.
    const PACKED: usize = 16;
    let mut seen = [false; 256];
    alpha.iter().for_each(|&v| seen[usize::from(v)] = true);
    if seen.iter().filter(|&&s| s).count() <= PACKED {
        return vec![Filter::None];
    }
    let estimate = |f| (vp8l::estimate_plane(width, &filtered(alpha, width, f)), f);
    let mut ranking = FILTERS.map(estimate);
    ranking.sort_by(|a, b| a.0.total_cmp(&b.0));
    let count = match alpha.len() {
        _ if slow => 4,
        ..=SMALL if !hard => 2,
        _ => 1,
    };
    let limit = ranking[0].0 * 1.2;
    let close = ranking.into_iter().take(count).filter(|r| r.0 <= limit);
    let mut filters: Vec<Filter> = close.map(|r| r.1).collect();
    if hard && !filters.contains(&Filter::None) {
        filters.push(Filter::None);
    }
    filters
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

    /// The blurred shadow of an icon, all in the differences between close values.
    #[test]
    fn small_planes_get_a_predictor() {
        let shadow: Vec<u8> = (0..80 * 80)
            .map(|i| {
                let [x, y] = [i % 80, i / 80].map(|v| (v as f32 - 39.5) / 25.0);
                (200.0 * (-(x * x + y * y).powi(2)).exp()) as u8
            })
            .collect();
        let size = |speed| encode(80, 80, &shadow, speed, 1).unwrap().len();
        let [fast, medium, thorough, slow] = PRESETS.map(size);
        assert!(medium < fast, "{medium} {fast}");
        assert!(medium * 20 <= thorough * 21, "{medium} {thorough}");
        assert!(slow <= thorough, "{slow} {thorough}");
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
