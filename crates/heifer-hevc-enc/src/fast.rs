//! The fast engine for still pictures: decisions from the source on all threads, then one coding
//! pass whose rows follow each other as a wavefront.

mod coder;
mod intra;
mod lossless;

use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::encoder::{EncodedPicture, EncoderConfig, Planes16};
use crate::params::{NalType, RangeTools, StreamParams, nal_unit};
use coder::{Coder, Contexts, escape};

pub(crate) use lossless::encode_lossless;

/// Size of the coding tree blocks: 32×32, for a short wavefront and transform blocks as large as
/// they get.
const LOG2_CTB: u8 = 5;
const CTB: usize = 1 << LOG2_CTB;

/// A source plane whose sides are multiples of [`CTB`]: the last column and row are repeated.
struct Plane<'a> {
    width: usize,
    samples: Cow<'a, [u16]>,
}

impl<'a> Plane<'a> {
    fn padded(samples: &'a [u16], w: usize, h: usize) -> Self {
        let (width, height) = (w.next_multiple_of(CTB), h.next_multiple_of(CTB));
        let samples = if (width, height) == (w, h) {
            Cow::Borrowed(samples)
        } else {
            let mut out = Vec::with_capacity(width * height);
            for y in 0..height {
                let row = &samples[y.min(h - 1) * w..][..w];
                out.extend_from_slice(row);
                out.extend(std::iter::repeat_n(row[w - 1], width - w));
            }
            Cow::Owned(out)
        };
        Self { width, samples }
    }
}

/// What a row of coding tree blocks needs from the row above to be coded.
struct RowStart {
    /// The contexts after the second block of the row above.
    contexts: Contexts,
    /// The coding depth along its last line, per 8 samples.
    depths: Vec<u8>,
}

/// Sets the start of the next row if its own row panicked before: the threads that wait for it
/// then end, and the panic is passed on.
struct Release<'a>(&'a OnceLock<RowStart>, Contexts, usize);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.get_or_init(|| RowStart {
            contexts: self.1,
            depths: vec![0; self.2],
        });
    }
}

/// Runs `row(y, state)` for every row, each worker with its own state from `new`, on `threads`
/// threads; the results are in order.
fn for_rows<S, T: Send>(
    rows: usize,
    threads: usize,
    new: impl Fn() -> S + Sync,
    row: impl Fn(usize, &mut S) -> T + Sync,
) -> Vec<T> {
    if threads.min(rows) <= 1 {
        let mut state = new();
        return (0..rows).map(|y| row(y, &mut state)).collect();
    }
    let next = AtomicUsize::new(0);
    let out: Vec<Mutex<Option<T>>> = (0..rows).map(|_| Mutex::new(None)).collect();
    let work = || {
        let mut state = new();
        loop {
            let y = next.fetch_add(1, Ordering::Relaxed);
            if y >= rows {
                break;
            }
            let done = row(y, &mut state);
            *out[y].lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads.min(rows) {
            scope.spawn(work);
        }
        work();
    });
    out.into_iter()
        .filter_map(|r| r.into_inner().unwrap_or_else(|e| e.into_inner()))
        .collect()
}

/// The picture made of the substreams of its rows, which hold emulation prevention bytes.
fn encoded(params: &StreamParams, substreams: &[Vec<u8>]) -> EncodedPicture {
    let sizes: Vec<u32> = substreams.iter().map(|s| s.len() as u32).collect();
    let header = params.slice_header(&sizes[..sizes.len() - 1]);
    let mut nal = nal_unit(NalType::IdrWRadl, &header);
    nal.reserve_exact(substreams.iter().map(Vec::len).sum());
    for s in substreams {
        nal.extend_from_slice(s);
    }
    EncodedPicture {
        parameter_sets: vec![params.vps(), params.sps(), params.pps()],
        slices: vec![nal],
        profile_idc: params.profile_idc(),
        level_idc: params.level_idc(),
        chroma_format: params.chroma_format,
        width: params.output_width,
        height: params.output_height,
    }
}

#[cfg(test)]
mod tests {
    use heifer_hevc_dec::decoder::{DecodeOptions, decode_picture};

    use super::*;
    use crate::encoder::SpeedPreset;

    /// Random numbers that need no crate.
    fn noise(seed: &mut u32) -> u32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *seed >> 16
    }

    /// Bands of a gradient, noise, flat areas and thin shapes, in planes that partly agree.
    fn planes(w: usize, h: usize, bit_depth: u8) -> [Vec<u16>; 3] {
        let max = (1u32 << bit_depth) - 1;
        let mut seed = 7;
        [0, 1, 2].map(|c| {
            (0..w * h)
                .map(|i| {
                    let (x, y) = ((i % w) as u32, (i / w) as u32);
                    let v = match (x / 40 + y / 24) % 5 {
                        0 => 3 * x + y + noise(&mut seed) % 5 + 20 * c,
                        1 => noise(&mut seed),
                        2 => 90,
                        3 if (x + 2 * y) % 11 < 2 => 250 - 60 * c,
                        3 => 30,
                        _ => (x * y / 8) << (bit_depth - 8),
                    };
                    (v & max) as u16
                })
                .collect()
        })
    }

    fn encode(
        w: usize,
        h: usize,
        planes: &[Vec<u16>; 3],
        mono: bool,
        depth: u8,
        config: &EncoderConfig,
    ) -> Vec<u8> {
        let planes = Planes16 {
            y: &planes[0],
            chroma: (!mono).then_some((&planes[1], &planes[2])),
            bit_depth: depth,
        };
        encode_lossless(w as u32, h as u32, planes, config).annex_b()
    }

    #[test]
    fn lossless_is_exact_on_any_number_of_threads() {
        let sizes = [(1, 1), (5, 70), (70, 5), (32, 96), (64, 32), (203, 131)];
        for (w, h) in sizes {
            for (depth, mono) in [(8, false), (10, false), (8, true), (10, true)] {
                let planes = planes(w, h, depth);
                for speed in [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow] {
                    let mut config = EncoderConfig {
                        speed,
                        threads: 1,
                        ..Default::default()
                    };
                    let stream = encode(w, h, &planes, mono, depth, &config);
                    config.threads = 5;
                    assert_eq!(stream, encode(w, h, &planes, mono, depth, &config));
                    let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
                    for c in 0..if mono { 1 } else { 3 } {
                        assert_eq!(
                            frame.planes[c], planes[c],
                            "{w}x{h} {depth} {mono} {speed:?} {c}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn slower_lossless_presets_are_smaller() {
        let planes = planes(512, 256, 8);
        let [fast, medium, slow] =
            [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow].map(|speed| {
                let config = EncoderConfig {
                    speed,
                    ..Default::default()
                };
                encode(512, 256, &planes, false, 8, &config).len()
            });
        assert!(fast >= medium && medium >= slow, "{fast} {medium} {slow}");
    }

    #[test]
    fn escapes_what_looks_like_a_start_code() {
        let escaped = |bytes: &[u8]| {
            let mut out = Vec::new();
            escape(bytes, &mut out);
            out
        };
        assert_eq!(escaped(&[1, 0, 0, 4]), [1, 0, 0, 4]);
        assert_eq!(escaped(&[0, 0, 1, 9]), [0, 0, 3, 1, 9]);
        assert_eq!(escaped(&[7, 0, 0, 0, 0, 0, 2]), [7, 0, 0, 3, 0, 0, 3, 0, 2]);
        assert_eq!(escaped(&[5]), [5]);
    }
}
