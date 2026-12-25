//! Filters, which turn rows into small differences.

use crate::parallel::{for_each, threads};
use crate::reduce::Reduced;
use crate::{ColorType, Error, Sample, Speed};

/// Filtered bytes of the jobs that threads share.
const JOB_BYTES: usize = 1 << 18;

/// The filtered rows of the image, each after the number of its filter.
pub(crate) fn filter<S: Sample>(
    image: &Reduced<'_, S>,
    speed: Speed,
    max_threads: usize,
) -> Result<Vec<u8>, Error> {
    let row_bytes = image.format.row_bytes(image.width());
    // The fastest speed tries the filters on one row out of four, and not the first one, that is of
    // little use to it.
    let (every, first_filter) = match speed {
        Speed::Fastest => (4, 1),
        _ => (1, 0),
    };
    let size = (row_bytes + 1)
        .checked_mul(image.height())
        .ok_or(Error::Limits)?;
    let mut out = vec![0; size];
    let rows = JOB_BYTES.div_ceil(row_bytes + 1);
    let jobs = out.chunks_mut(rows * (row_bytes + 1)).enumerate();
    let count = threads(max_threads, jobs.len(), size / 3);
    // The filters look at the byte at the same place in the last pixel.
    let left = image.format.bits_per_pixel().div_ceil(8);
    let plain = image.format.color == ColorType::Palette || image.format.depth < 8;
    for_each(
        count,
        jobs,
        || {
            (
                vec![0; left + row_bytes],
                vec![0; left + row_bytes],
                vec![0; 5 * row_bytes],
            )
        },
        |(above, row, tries), (job, out)| {
            let first = job * rows;
            let mut chosen = 0;
            if first == 0 {
                above.fill(0);
            } else {
                image.pack(first - 1, &mut above[left..]);
            }
            for (y, out) in (first..).zip(out.chunks_exact_mut(row_bytes + 1)) {
                let (kind, out) = out.split_at_mut(1);
                if plain {
                    image.pack(y, out);
                    continue;
                }
                image.pack(y, &mut row[left..]);
                if (y - first) % every != 0 {
                    apply(chosen, row, above, left, out);
                } else {
                    let mut best = u64::MAX;
                    let rows = tries.chunks_exact_mut(row_bytes);
                    for (filter, row_try) in (0..).zip(rows).skip(first_filter) {
                        apply(filter, row, above, left, row_try);
                        let distance = distance(row_try);
                        if distance < best {
                            (best, chosen) = (distance, filter);
                        }
                    }
                    out.copy_from_slice(&tries[usize::from(chosen) * row_bytes..][..row_bytes]);
                }
                kind[0] = chosen;
                std::mem::swap(above, row);
            }
            Ok(())
        },
    )?;
    Ok(out)
}

/// The sum of the distances to 0 of some differences.
fn distance(row: &[u8]) -> u64 {
    // 256 times 128 fits in 16 bits, of which the compiler adds many at once.
    let sum = |part: &[u8]| {
        part.iter().fold(0u16, |sum, &byte| {
            sum + u16::from((byte as i8).unsigned_abs())
        })
    };
    row.chunks(256).map(|part| u64::from(sum(part))).sum()
}

/// Filters a row. `row` and `above`, the row before it, start with `left` bytes of 0.
fn apply(filter: u8, row: &[u8], above: &[u8], left: usize, out: &mut [u8]) {
    let length = out.len();
    let (x, a) = (&row[left..][..length], &row[..length]);
    let (b, c) = (&above[left..][..length], &above[..length]);
    match filter {
        0 => out.copy_from_slice(x),
        1 => {
            for ((out, x), a) in out.iter_mut().zip(x).zip(a) {
                *out = x.wrapping_sub(*a);
            }
        }
        2 => {
            for ((out, x), b) in out.iter_mut().zip(x).zip(b) {
                *out = x.wrapping_sub(*b);
            }
        }
        3 => {
            for (((out, x), &a), &b) in out.iter_mut().zip(x).zip(a).zip(b) {
                *out = x.wrapping_sub(((u16::from(a) + u16::from(b)) / 2) as u8);
            }
        }
        _ => {
            for ((((out, x), &a), &b), &c) in out.iter_mut().zip(x).zip(a).zip(b).zip(c) {
                *out = x.wrapping_sub(paeth(a, b, c));
            }
        }
    }
}

/// The one of `a`, `b` and `c` that is the closest to `a + b - c`.
#[inline(always)]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (across, down) = (i16::from(b) - i16::from(c), i16::from(a) - i16::from(c));
    let (to_a, to_b, to_c) = (across.abs(), down.abs(), (across + down).abs());
    let b_or_c = if to_b <= to_c { b } else { c };
    if to_a <= to_b && to_a <= to_c {
        a
    } else {
        b_or_c
    }
}
