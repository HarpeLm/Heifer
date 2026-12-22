//! Alpha planes, as the headerless streams of `ALPH` chunks.
//!
//! They have one channel of few values, mostly flat areas and thin edges: that settles in advance
//! most of what other images need trials for.

use super::bits::BitWriter;
use super::cluster::Effort;
use super::entropy::coded_bits;
use super::image::{self, Coding};
use super::lz77::{MAX_LENGTH, Search};
use super::{
    ALL_MODES, FAR_MIN, Family, Settings, checked_size, encode_with, smallest, write_palette,
};
use super::{threads, together, transform};
use crate::{Error, SpeedPreset};

/// Encodes an alpha plane as the headerless stream of an `ALPH` chunk with lossless compression.
/// `threads` is as for [`encode`](super::encode).
pub fn encode_alpha(
    width: u32,
    height: u32,
    alpha: &[u8],
    speed: SpeedPreset,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    check_alpha(width, height, alpha)?;
    let workers = threads::effective(threads);
    let slow = matches!(speed, SpeedPreset::Thorough | SpeedPreset::Slow);
    Ok(encode_plane(width as usize, alpha, speed, slow, workers))
}

/// [`encode_alpha`] for the alpha of an RGBA image when it is a mask, with 4 values at most: quick,
/// and small when it has large flat areas, in multiples of 8 pixels wide.
pub(crate) fn encode_mask(width: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut values: Vec<u8> = Vec::new();
    for px in rgba.chunks_exact(4) {
        if !values.contains(&px[3]) {
            values.push(px[3]);
        }
        if values.len() > 4 {
            return None;
        }
    }
    values.sort_unstable();
    let colours = green(&values);
    let mut w = BitWriter::default();
    write_palette(&mut w, &colours);
    let packing = transform::bundling(colours.len());
    let index = |value: u8| values.iter().position(|&v| v == value).unwrap_or(0) as u32;
    let mut px = Vec::with_capacity(transform::tiles(width, packing) * (rgba.len() / width / 4));
    for row in rgba.chunks_exact(width * 4) {
        px.extend(row.chunks(4 << packing).map(|group| {
            let indices = group.chunks_exact(4).zip((0..).step_by(8 >> packing));
            let green = indices.fold(0, |sum, (px, shift)| sum | index(px[3]) << shift);
            0xff00_0000 | green << 8
        }));
    }
    w.put(0, 1);
    let family = Family {
        palette: true,
        subtract_green: false,
        predictor: false,
    };
    let mut coding = Settings::fast(family, px.len()).coding;
    coding.cache_bits = (0, 0);
    coding.groups = None;
    coding.passes = 1;
    let width = transform::tiles(width, packing);
    let parsed = image::parse(&px, width, &coding, 1);
    image::write(&mut w, &px, width, &parsed, true);
    Some(w.finish())
}

/// Checks the size of an alpha plane.
pub(crate) fn check_alpha(width: u32, height: u32, alpha: &[u8]) -> Result<(), Error> {
    if alpha.len() != checked_size(width, height)? {
        return Err(Error::InvalidInput("wrong number of alpha bytes"));
    }
    Ok(())
}

/// Pixels for an alpha plane: decoders read the green channel only.
fn green(alpha: &[u8]) -> Vec<u32> {
    let pixel = |&a| 0xff00_0000 | u32::from(a) << 8;
    alpha.iter().map(pixel).collect()
}

/// Values that share a pixel with a palette. With more of them, it only takes bits: codes know which
/// values there are.
const PACKED: usize = 16;

/// [`encode_alpha`] of a plane of the right size. `predict` is whether to also try to predict the
/// values: little use after a filter, which does.
pub(crate) fn encode_plane(
    width: usize,
    plane: &[u8],
    speed: SpeedPreset,
    predict: bool,
    workers: usize,
) -> Vec<u8> {
    let px = green(plane);
    let mut seen = [false; 256];
    plane.iter().for_each(|&v| seen[usize::from(v)] = true);
    let values: Vec<u8> = (0..=255).filter(|&v| seen[usize::from(v)]).collect();
    let packed = values.len() <= PACKED;
    let colours = transform::palette(&green(&values));
    let slow = matches!(speed, SpeedPreset::Thorough | SpeedPreset::Slow);
    // Whether there is a palette, then a predictor.
    let kinds: &[(bool, bool)] = match (packed, predict) {
        (true, true) => &[(true, false), (true, true), (false, true)],
        (true, false) => &[(true, false)],
        (false, true) => &[(false, false), (false, true)],
        (false, false) => &[(false, false)],
    };
    let families: Vec<Family> = kinds
        .iter()
        .map(|&(palette, predictor)| Family {
            palette,
            subtract_green: false,
            predictor,
        })
        .collect();
    let encode = |family, speed, workers| {
        let settings = settings(speed, family, px.len());
        let colours = colours.as_deref();
        encode_with((&px).into(), width, colours, family, &settings, workers)
    };
    let first = if slow { SpeedPreset::Thorough } else { speed };
    let together = together(workers, px.len()).min(families.len());
    let best = smallest(families.len(), together, |i| {
        encode(families[i], first, workers.div_ceil(together))
    });
    let Some((i, mut best)) = best else {
        return Vec::new();
    };
    if speed == SpeedPreset::Slow {
        // Looking harder does not always end better.
        let harder = encode(families[i], speed, workers);
        if harder.bits() < best.bits() {
            best = harder;
        }
    }
    best.finish()
}

/// Pixels from which several groups of prefix codes are worth their headers.
const GROUPED: usize = 1 << 18;

fn settings(speed: SpeedPreset, family: Family, pixels: usize) -> Settings {
    let (passes, near, depth, long_depth, nice) = match speed {
        SpeedPreset::Fast => (1, 2, 1, 4, 16),
        SpeedPreset::Medium => (1, 12, 4, 4, 128),
        SpeedPreset::Thorough => (4, 120, 16, 4, 256),
        SpeedPreset::Slow => (10, 120, 64, 4, 256),
    };
    let slow = matches!(speed, SpeedPreset::Thorough | SpeedPreset::Slow);
    Settings {
        predictor_bits: 3,
        cross_bits: None,
        modes: &ALL_MODES,
        rounds: if slow { 3 } else { 1 },
        exact: true,
        coding: Coding {
            // The cache serves pixels of several channels: a value takes no more than its index.
            cache_bits: (0, if slow { 4 } else { 0 }),
            cache_sampling: 1,
            limit: f32::INFINITY,
            passes,
            fresh: passes - 1,
            far_min: if family.predictor {
                FAR_MIN.1
            } else {
                FAR_MIN.0
            },
            diagonals: false,
            search: Search {
                near,
                depth,
                long_depth,
                nice,
                goes_on: MAX_LENGTH,
            },
            groups: (slow || pixels > GROUPED).then_some((
                (5, if slow { 7 } else { 5 }),
                Effort {
                    start: 32,
                    rounds: 3,
                },
            )),
        },
    }
}

/// Roughly the bits that [`encode_plane`] takes, to compare the filters of a plane: the values that
/// are neither that to the left nor the one above, and the copies of those that are.
pub(crate) fn estimate_plane(width: usize, plane: &[u8]) -> f32 {
    const COPY: f32 = 8.0;
    const VALUE: f32 = 5.0;
    const LANES: usize = 16;
    let mut counts = [0u32; 256];
    let mut copies = 0;
    let (first, rest) = plane.split_at(width);
    let mut previous = first[0];
    for &v in first {
        copies += u32::from(v != previous);
        counts[usize::from(v)] += u32::from(v != previous);
        previous = v;
    }
    for (above, row) in plane.chunks_exact(width).zip(rest.chunks_exact(width)) {
        let mut last = above[0];
        let (mut was_left, mut was_above) = (false, false);
        for (above, row) in above.chunks(LANES).zip(row.chunks(LANES)) {
            if above == row {
                copies += u32::from(!was_above && row[0] != last);
                last = row[row.len() - 1];
                was_above = true;
                was_left = row.len() > 1 && row[row.len() - 2] == last;
                continue;
            }
            for (&above, &v) in above.iter().zip(row) {
                let (is_left, is_above) = (v == last, v == above);
                copies += u32::from(is_above && !was_above && !is_left);
                copies += u32::from(is_left && !was_left && !is_above);
                counts[usize::from(v)] += u32::from(!is_left && !is_above);
                (was_left, was_above, last) = (is_left, is_above, v);
            }
        }
    }
    let values = counts.iter().filter(|&&n| n > 0).count();
    coded_bits(&counts) + copies as f32 * COPY + values as f32 * VALUE
}
