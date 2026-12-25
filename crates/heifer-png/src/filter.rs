//! Filters, which turn rows into small differences.

use heifer_deflate::{Level, encode_part};

use crate::parallel::{for_each, threads};
use crate::reduce::Reduced;
use crate::{ColorType, Error, Sample, Speed};

/// Filtered bytes of the jobs that threads share.
const JOB_BYTES: usize = 1 << 18;

/// How the filter of each row is chosen.
#[derive(Clone, Copy, PartialEq)]
enum Choice {
    /// Always this one.
    Always(u8),
    /// The smallest differences, looked for on one row out of these.
    Distances(usize),
    /// The differences whose values are the least spread.
    Entropy,
    /// The least different pairs of neighbours.
    Pairs,
}

/// The filtered rows of the image, each after the number of its filter.
pub(crate) fn filter<S: Sample>(
    image: &Reduced<'_, S>,
    speed: Speed,
    max_threads: usize,
) -> Result<Vec<u8>, Error> {
    let row_bytes = image.format.row_bytes(image.width());
    let size = (row_bytes + 1)
        .checked_mul(image.height())
        .ok_or(Error::Limits)?;
    let mut out = vec![0; size];
    let rows = JOB_BYTES.div_ceil(row_bytes + 1);
    let jobs = out.chunks_mut(rows * (row_bytes + 1)).enumerate();
    let count = threads(max_threads, jobs.len(), size / 3);
    let plain = image.format.color == ColorType::Palette || image.format.depth < 8;
    let choices: &[Choice] = match speed {
        _ if plain && speed != Speed::Slow => &[Choice::Always(0)],
        Speed::Fastest => &[Choice::Distances(4)],
        Speed::Fast => &[Choice::Distances(1)],
        Speed::Medium => &[Choice::Distances(1), Choice::Always(0)],
        Speed::Slow => &[
            Choice::Distances(1),
            Choice::Always(0),
            Choice::Pairs,
            Choice::Entropy,
            Choice::Always(1),
            Choice::Always(2),
            Choice::Always(3),
            Choice::Always(4),
        ],
    };
    // Slow compares the whole rows, with a level closer to its own.
    let (level, part) = match speed {
        Speed::Slow => (Level::Medium, 1),
        _ => (Level::Fast, 4),
    };
    for_each(
        count,
        jobs,
        || Filter::new(image),
        |filter, (job, out)| {
            let first = job * rows;
            if let [choice] = choices {
                filter.rows(*choice, first, out);
                return Ok(());
            }
            // The one that compresses best, on the rows in the middle.
            let height = out.len() / (row_bytes + 1);
            let tried = height.div_ceil(part);
            let from = (height - tried) / 2;
            let mut best = (usize::MAX, choices[0]);
            let mut sample = vec![0; tried * (row_bytes + 1)];
            for &choice in choices {
                filter.rows(choice, first + from, &mut sample);
                let mut compressed = Vec::new();
                encode_part(&sample, 0, true, level, &mut compressed);
                if compressed.len() < best.0 {
                    best = (compressed.len(), choice);
                }
            }
            filter.rows(best.1, first, out);
            Ok(())
        },
    )?;
    Ok(out)
}

/// The work of a thread.
struct Filter<'a, 'b, S> {
    image: &'a Reduced<'b, S>,
    /// Distance to the byte at the same place in the last pixel.
    left: usize,
    /// The row and the one before it, after `left` bytes of 0.
    row: Vec<u8>,
    above: Vec<u8>,
    /// The row with each filter.
    tries: Vec<u8>,
}

impl<'a, 'b, S: Sample> Filter<'a, 'b, S> {
    fn new(image: &'a Reduced<'b, S>) -> Self {
        let row_bytes = image.format.row_bytes(image.width());
        let left = image.format.bits_per_pixel().div_ceil(8);
        Self {
            image,
            left,
            row: vec![0; left + row_bytes],
            above: vec![0; left + row_bytes],
            tries: vec![0; 5 * row_bytes],
        }
    }

    /// Filters the rows from `first` on into `out`.
    fn rows(&mut self, choice: Choice, first: usize, out: &mut [u8]) {
        let row_bytes = self.row.len() - self.left;
        let rows = (first..).zip(out.chunks_exact_mut(row_bytes + 1));
        if choice == Choice::Always(0) {
            for (y, out) in rows {
                out[0] = 0;
                self.image.pack(y, &mut out[1..]);
            }
            return;
        }
        if first == 0 {
            self.above.fill(0);
        } else {
            self.image.pack(first - 1, &mut self.above[self.left..]);
        }
        let mut chosen = 0;
        for (y, out) in rows {
            self.image.pack(y, &mut self.row[self.left..]);
            let (kind, out) = out.split_at_mut(1);
            chosen = match choice {
                Choice::Always(filter) => filter,
                Choice::Distances(every) if (y - first) % every != 0 => chosen,
                Choice::Distances(_) => self.best(distance),
                Choice::Entropy => self.best(entropy),
                Choice::Pairs => self.best(pairs),
            };
            kind[0] = chosen;
            apply(chosen, &self.row, &self.above, self.left, out);
            std::mem::swap(&mut self.above, &mut self.row);
        }
    }

    /// The filter of the row with the lowest measure.
    fn best(&mut self, measure: impl Fn(&[u8]) -> u64) -> u8 {
        let row_bytes = self.row.len() - self.left;
        let tries = (0..5).zip(self.tries.chunks_exact_mut(row_bytes));
        let measures = tries.map(|(filter, out)| {
            apply(filter, &self.row, &self.above, self.left, out);
            (measure(out), filter)
        });
        measures.min().map_or(0, |(_, filter)| filter)
    }
}

/// About how many bits the bytes of a row take, each value with its own code, but for a constant.
fn entropy(row: &[u8]) -> u64 {
    let mut counts = [0u32; 256];
    for &byte in row {
        counts[usize::from(byte)] += 1;
    }
    // Less the sum of the counts times their logarithms, taken as straight between powers of 2.
    let logarithm = |count: u32| {
        let top = count.ilog2();
        u64::from(top << 8 | (u64::from(count) << 8 >> top) as u32 & 255)
    };
    let used = counts.iter().filter(|&&count| count != 0);
    let sum: u64 = used.map(|&count| u64::from(count) * logarithm(count)).sum();
    (row.len() as u64 * 32 * 256).saturating_sub(sum)
}

/// How many different pairs of neighbours a row has.
fn pairs(row: &[u8]) -> u64 {
    let mut seen = [0u64; 1024];
    for pair in row.windows(2) {
        let pair = usize::from(pair[0]) << 8 | usize::from(pair[1]);
        seen[pair / 64] |= 1 << (pair % 64);
    }
    seen.iter().map(|seen| u64::from(seen.count_ones())).sum()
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
