//! The fast engine for still pictures: decisions from the source on all threads, then one coding
//! pass whose rows follow each other as a wavefront.

mod coder;
mod intra;
mod lossless;
mod lossy;
mod transform;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::encoder::{
    CodingOptions, Detail, EncodedPicture, EncoderConfig, Rows16, chroma_qp_offset,
};
use crate::params::{NalType, RangeTools, StreamParams, nal_unit};
use coder::{Coder, Contexts, escape};
use heifer_hevc_dec::contexts::ctx;
use heifer_hevc_dec::scan::ScanType;

pub(crate) use lossless::encode_lossless;
pub(crate) use lossy::encode_lossy;

/// Size of the coding tree blocks: 32×32, for a short wavefront and transform blocks as large as
/// they get.
const LOG2_CTB: u8 = 5;
const CTB: usize = 1 << LOG2_CTB;

/// Lines of a source plane, from line `first` on. Its sides are multiples of the size of the tree
/// blocks: the last column and line are repeated.
#[derive(Default)]
struct Plane {
    width: usize,
    first: usize,
    samples: Vec<u16>,
}

impl Plane {
    /// The index of the sample at column `x` of line `y`.
    #[inline(always)]
    fn at(&self, x: usize, y: usize) -> usize {
        (y - self.first) * self.width + x
    }
}

/// The picture to code.
struct Source<'a> {
    rows: &'a Rows16<'a>,
    width: usize,
    height: usize,
    /// 1 when chroma has half the width and height.
    half: usize,
    mono: bool,
}

/// The source of one row of coding tree blocks and of the line above it, which a thread keeps
/// until it needs another: the whole picture is never in memory.
#[derive(Default)]
struct Band {
    row: Option<(usize, usize)>,
    planes: Vec<Plane>,
}

impl Band {
    /// The first `count` planes of a row of coding tree blocks.
    fn load(&mut self, source: &Source<'_>, row: usize, count: usize) -> &[Plane] {
        if self.row == Some((row, count)) {
            return &self.planes;
        }
        self.row = Some((row, count));
        self.planes.resize_with(count, Plane::default);
        // An even line, for 4:2:0.
        let first = (row * CTB).saturating_sub(2);
        let last = ((row + 1) * CTB).min(source.height);
        let half = |c: usize| if c > 0 { source.half } else { 0 };
        // The lines of the picture, one after the other, then in their places.
        let size = |c: usize| {
            let round = (1 << half(c)) - 1;
            let width = (source.width + round) >> half(c);
            (width, (last - first + round) >> half(c))
        };
        for (c, plane) in self.planes.iter_mut().enumerate() {
            plane.first = first >> half(c);
            plane.width = source.width.next_multiple_of(CTB) >> half(c);
            let lines = ((row + 1) * CTB - first) >> half(c);
            plane.samples.resize(plane.width * lines, 0);
        }
        let mut out = [(); 3].map(|()| &mut [][..]);
        for (c, (out, plane)) in out.iter_mut().zip(&mut self.planes).enumerate() {
            let (width, lines) = size(c);
            *out = &mut plane.samples[..width * lines];
        }
        (source.rows.read)(first, out);
        for (c, plane) in self.planes.iter_mut().enumerate() {
            let ((width, lines), to) = (size(c), plane.width);
            for y in (0..lines).rev() {
                plane
                    .samples
                    .copy_within(y * width..(y + 1) * width, y * to);
                let edge = plane.samples[y * to + width - 1];
                plane.samples[y * to + width..(y + 1) * to].fill(edge);
            }
            for y in lines..plane.samples.len() / to {
                plane
                    .samples
                    .copy_within((lines - 1) * to..lines * to, y * to);
            }
        }
        &self.planes
    }
}

/// How to code a row of coding tree blocks.
struct Decided {
    modes: Modes,
    /// Taken by the coding of the row, to free them early.
    units: Mutex<Vec<Unit>>,
    /// The number of units up to the end of each coding tree block.
    ends: Vec<usize>,
    depths: Depths,
}

impl Decided {
    /// Of the row at line `y0`: `decide` adds the units of the coding tree block at a column.
    fn new(
        width: usize,
        y0: usize,
        mut decide: impl FnMut(usize, &mut Modes, &mut Vec<Unit>),
    ) -> Self {
        let mut modes = Modes::new(width, y0);
        let (mut units, mut ends) = (Vec::new(), Vec::new());
        for x in (0..width).step_by(CTB) {
            decide(x, &mut modes, &mut units);
            ends.push(units.len());
        }
        let depths = Depths::new(width, y0, &units);
        Self {
            modes,
            units: Mutex::new(units),
            ends,
            depths,
        }
    }

    fn take_units(&self) -> Vec<Unit> {
        std::mem::take(&mut *self.units.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Residuals of a block of up to 32×32: 4×4 blocks in raster order, each in raster order.
type Levels = [[i16; 16]; 64];

/// A coding unit: one block, or four 4×4 ones.
#[derive(Clone, Copy)]
struct Unit {
    x: usize,
    y: usize,
    log2: u8,
    four: bool,
    /// Whether one block has four transforms, each predicted from the ones before.
    split: bool,
    /// Per block: the prediction mode, and eighths of the residual of G that predict B and R.
    blocks: [Choice; 4],
    /// Whether the luma of 4×4 blocks skips the transform.
    skips: [bool; 4],
    /// Per size from 8×8 to 32×32, how much better the source is split, in 1/32: 0 where it is not.
    gains: [u8; 3],
}

impl Unit {
    /// One block without cross-component prediction.
    fn new(x: usize, y: usize, log2: u8, mode: u8) -> Self {
        let scales = [0; 2];
        Self {
            x,
            y,
            log2,
            four: false,
            split: false,
            blocks: [Choice { mode, scales }; 4],
            skips: [false; 4],
            gains: [0; 3],
        }
    }

    /// The number of transform blocks of luma, and the logarithm of their size.
    fn transforms(&self) -> (usize, u8) {
        if self.four || self.split {
            (4, self.log2 - 1)
        } else {
            (1, self.log2)
        }
    }
}

#[derive(Clone, Copy)]
struct Choice {
    mode: u8,
    scales: [i8; 2],
}

/// The prediction modes of a row of coding tree blocks, per 4×4 block.
struct Modes {
    modes: Vec<u8>,
    stride: usize,
    y0: usize,
}

impl Modes {
    /// Of the row of coding tree blocks at line `y0`.
    fn new(width: usize, y0: usize) -> Self {
        Self {
            modes: vec![1; width / 4 * (CTB / 4)],
            stride: width / 4,
            y0,
        }
    }

    /// The most probable modes at `(x, y)`; those above the row count as DC.
    fn likely(&self, x: usize, y: usize) -> [u8; 3] {
        let at = (y - self.y0) / 4 * self.stride + x / 4;
        let left = if x > 0 { self.modes[at - 1] } else { 1 };
        let above = if y > self.y0 {
            self.modes[at - self.stride]
        } else {
            1
        };
        most_probable_modes(left, above)
    }

    fn set(&mut self, x: usize, y: usize, n: usize, mode: u8) {
        let at = (y - self.y0) / 4 * self.stride + x / 4;
        for row in self.modes[at..].chunks_mut(self.stride).take(n / 4) {
            row[..n / 4].fill(mode);
        }
    }
}

/// The most probable modes from those to the left and above (§8.4.2).
fn most_probable_modes(a: u8, b: u8) -> [u8; 3] {
    if a != b {
        let c = if a != 0 && b != 0 {
            0
        } else if a != 1 && b != 1 {
            1
        } else {
            26
        };
        [a, b, c]
    } else if a < 2 {
        [0, 1, 26]
    } else {
        [a, 2 + (a + 29) % 32, 2 + (a - 1) % 32]
    }
}

/// The scan of the levels of a block (§7.4.9.11), for luma and 4:4:4 chroma.
fn scan_of(mode: u8, log2: u8) -> ScanType {
    match mode {
        6..=14 if log2 <= 3 => ScanType::Vertical,
        22..=30 if log2 <= 3 => ScanType::Horizontal,
        _ => ScanType::Diagonal,
    }
}

/// Reorders the residuals of a block into 4×4 blocks.
#[inline(always)]
fn to_blocks<T: Copy, const N: usize>(r: &[[T; N]; N], out: &mut [[T; 16]]) {
    for (rows, out) in r.chunks_exact(4).zip(out.chunks_exact_mut(N / 4)) {
        for (j, row) in rows.iter().enumerate() {
            for (four, out) in row.chunks_exact(4).zip(out.iter_mut()) {
                out[4 * j..4 * j + 4].copy_from_slice(four);
            }
        }
    }
}

/// The coding depths of a row of coding tree blocks, per 8 samples: those of the line above it,
/// which starts as zeros, then those of its lines.
#[derive(Clone)]
struct Depths {
    depths: Vec<u8>,
    stride: usize,
    y0: usize,
}

impl Depths {
    fn new(width: usize, y0: usize, units: &[Unit]) -> Self {
        let stride = width / 8;
        let depths = vec![0; stride * (1 + CTB / 8)];
        let mut out = Self { depths, stride, y0 };
        out.set(units);
        out
    }

    fn set(&mut self, units: &[Unit]) {
        for u in units {
            let n = (1 << u.log2) / 8;
            let at = ((u.y - self.y0) / 8 + 1) * self.stride + u.x / 8;
            for line in self.depths[at..].chunks_mut(self.stride).take(n) {
                line[..n].fill(LOG2_CTB - u.log2);
            }
        }
    }

    /// Fills in the line above from the depths of the row above.
    fn set_above(&mut self, above: &Self) {
        let last = above.depths.len() - self.stride;
        self.depths[..self.stride].copy_from_slice(&above.depths[last..]);
    }

    /// Codes the quadtree of `units` below the block at `(x, y)`, each unit by `code`.
    fn code_tree(
        &self,
        coder: &mut Coder,
        (x, y): (usize, usize),
        log2: u8,
        units: &mut std::slice::Iter<'_, Unit>,
        code: &mut impl FnMut(&mut Coder, &Unit),
    ) {
        let Some(unit) = units.as_slice().first() else {
            return;
        };
        let split = unit.log2 < log2;
        if log2 > 3 {
            let at = ((y - self.y0) / 8 + 1) * self.stride + x / 8;
            let depth = LOG2_CTB - log2;
            let left = x > 0 && self.depths[at - 1] > depth;
            let above = y > 0 && self.depths[at - self.stride] > depth;
            let model = ctx::SPLIT_CU_FLAG + usize::from(left) + usize::from(above);
            coder.bin(model, split);
        }
        if split {
            let half = 1 << (log2 - 1);
            for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
                self.code_tree(coder, (x + dx, y + dy), log2 - 1, units, code);
            }
        } else {
            units.next();
            code(coder, unit);
        }
    }
}

/// `prev_intra_luma_pred_flag` to `rem_intra_luma_pred_mode` of the blocks of a unit.
fn code_modes(coder: &mut Coder, unit: &Unit, modes: &Modes) {
    let n = 4;
    let blocks = &unit.blocks[..if unit.four { 4 } else { 1 }];
    let mut likely = [[0; 3]; 4];
    for (k, b) in blocks.iter().enumerate() {
        likely[k] = modes.likely(unit.x + (k & 1) * n, unit.y + (k >> 1) * n);
        coder.bin(ctx::PREV_INTRA_LUMA_PRED_FLAG, likely[k].contains(&b.mode));
    }
    for (b, likely) in blocks.iter().zip(&likely) {
        match likely.iter().position(|&m| m == b.mode) {
            Some(0) => coder.bypass(0, 1),
            Some(i) => coder.bypass(1 + i as u32, 2),
            None => {
                let below = likely.iter().filter(|&&m| m < b.mode).count();
                coder.bypass(u32::from(b.mode) - below as u32, 5);
            }
        }
    }
}

/// Sets a value that other threads wait for if the work on it panicked: they then end, and the
/// panic is passed on.
struct Release<'a, T, F: Fn() -> T>(&'a OnceLock<T>, F);

impl<T, F: Fn() -> T> Drop for Release<'_, T, F> {
    fn drop(&mut self) {
        self.0.get_or_init(&self.1);
    }
}

/// How many of `threads` threads the coding of `pixels` pixels is worth: starting one takes as long
/// as coding a thousand of them.
fn threads_for(pixels: usize, threads: usize) -> usize {
    // Tests and fuzzing use small pictures, and must reach the threads.
    let per_thread = if cfg!(any(test, fuzzing)) { 1 } else { 1 << 12 };
    threads.min(pixels / per_thread)
}

/// Runs `row(y, state)` for every row, each worker with its own state from `new`, on `threads`
/// threads; the results are in order.
pub(crate) fn for_rows<S, T: Send>(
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

/// The substreams of the rows of coding tree blocks of a picture: `decide(y, state)` chooses
/// how to code a row, `code(y, decided, depths, state)` codes it, and may wait for the rows above.
fn code_rows<S>(
    (width, rows): (usize, usize),
    threads: usize,
    new: impl Fn() -> S + Sync,
    decide: impl Fn(usize, &mut S) -> Decided + Sync,
    code: impl Fn(usize, &Decided, &Depths, &mut S) -> Vec<u8> + Sync,
) -> Vec<Vec<u8>> {
    let decided: Vec<OnceLock<Decided>> = (0..rows).map(|_| OnceLock::new()).collect();
    let decide = |y: usize, state: &mut S| {
        let _release = Release(&decided[y], || Decided::new(width, y * CTB, |_, _, _| {}));
        let _ = decided[y].set(decide(y, state));
    };
    let code = |y: usize, state: &mut S| {
        let row = decided[y].wait();
        let mut depths = row.depths.clone();
        if y > 0 {
            depths.set_above(&decided[y - 1].wait().depths);
        }
        code(y, row, &depths, state)
    };
    let threads = threads_for(width * rows * CTB, threads);
    if threads.min(rows) <= 1 {
        return for_rows(rows, 1, new, |y, state| {
            decide(y, state);
            code(y, state)
        });
    }
    // All decisions come first: a row on a slow core would otherwise hold up those below it.
    let coded = for_rows(2 * rows, threads, new, |i, state| {
        match i.checked_sub(rows) {
            None => {
                decide(i, state);
                None
            }
            Some(y) => Some(code(y, state)),
        }
    });
    coded.into_iter().flatten().collect()
}

/// The picture made of the substreams of its rows, which hold emulation prevention bytes.
fn encoded(params: &StreamParams, substreams: Vec<Vec<u8>>) -> EncodedPicture {
    let sizes: Vec<u32> = substreams.iter().map(|s| s.len() as u32).collect();
    let header = params.slice_header(&sizes[..sizes.len() - 1]);
    let mut nal = nal_unit(NalType::IdrWRadl, &header);
    nal.reserve_exact(substreams.iter().map(Vec::len).sum());
    for s in substreams {
        nal.extend_from_slice(&s);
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
    use crate::encoder::ChromaFormat;
    use crate::encoder::{Planes16, SpeedPreset, encode_picture16_with};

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
        let options = CodingOptions::new(
            if mono {
                ChromaFormat::Monochrome
            } else {
                ChromaFormat::Chroma444
            },
            true,
        );
        encode_picture16_with(w as u32, h as u32, planes, &options, config)
            .unwrap()
            .annex_b()
    }

    #[test]
    fn lossless_is_exact_on_any_number_of_threads() {
        let sizes = [(1, 1), (5, 70), (70, 5), (32, 96), (64, 32), (203, 131)];
        for (w, h) in sizes {
            for (depth, mono) in [(8, false), (10, false), (8, true), (10, true)] {
                let planes = planes(w, h, depth);
                for speed in [
                    SpeedPreset::Fastest,
                    SpeedPreset::Fast,
                    SpeedPreset::Medium,
                    SpeedPreset::Slow,
                ] {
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
    fn lossy_pictures_are_close_on_any_number_of_threads() {
        // The last one has enough tree blocks for a substream per row with both presets.
        for (w, h) in [(1, 1), (6, 70), (70, 6), (32, 96), (203, 131), (640, 640)] {
            for (depth, format) in [
                (8, ChromaFormat::Chroma420),
                (10, ChromaFormat::Chroma420),
                (8, ChromaFormat::Chroma444),
                (10, ChromaFormat::Chroma444),
                (8, ChromaFormat::Monochrome),
            ] {
                if w == 640 && (depth, format) != (8, ChromaFormat::Chroma420) {
                    continue;
                }
                let planes = planes(w, h, depth);
                let (cw, ch) = if format == ChromaFormat::Chroma420 {
                    (w.div_ceil(2), h.div_ceil(2))
                } else {
                    (w, h)
                };
                let chroma = [1, 2].map(|c| planes[c][..cw * ch].to_vec());
                let source = Planes16 {
                    y: &planes[0],
                    chroma: (format != ChromaFormat::Monochrome)
                        .then_some((&chroma[0], &chroma[1])),
                    bit_depth: depth,
                };
                for (speed, qp, most) in [
                    (SpeedPreset::Fastest, 0, 1.5),
                    (SpeedPreset::Fastest, 30, 30.0),
                    (SpeedPreset::Fastest, 51, 120.0),
                    (SpeedPreset::Fast, 0, 1.5),
                    (SpeedPreset::Fast, 30, 30.0),
                    (SpeedPreset::Fast, 51, 120.0),
                    (SpeedPreset::Medium, 0, 1.5),
                    (SpeedPreset::Medium, 30, 30.0),
                    (SpeedPreset::Medium, 51, 120.0),
                    (SpeedPreset::Thorough, 0, 1.5),
                    (SpeedPreset::Thorough, 30, 30.0),
                    (SpeedPreset::Thorough, 51, 120.0),
                    (SpeedPreset::Slow, 0, 1.5),
                    (SpeedPreset::Slow, 30, 30.0),
                    (SpeedPreset::Slow, 51, 120.0),
                ] {
                    let options = CodingOptions::new(format, false);
                    let encode = |threads| {
                        let config = EncoderConfig {
                            qp,
                            speed,
                            threads,
                            ..Default::default()
                        };
                        encode_picture16_with(w as u32, h as u32, source, &options, &config)
                            .unwrap()
                            .annex_b()
                    };
                    let stream = encode(1);
                    assert_eq!(stream, encode(5));
                    // Without in-loop filters, the decoder has the samples the encoder predicted from.
                    let options = DecodeOptions::new().with_skip_loop_filters(true);
                    let frame = decode_picture(&stream, options).unwrap();
                    // The other presets code 4:4:4 with the other engine.
                    let fast = matches!(speed, SpeedPreset::Fastest | SpeedPreset::Fast)
                        || format != ChromaFormat::Chroma444;
                    let planes_here = if source.chroma.is_some() { 3 } else { 1 };
                    lossy::DECODED.with_borrow(|decoded| {
                        for c in 0..if fast { planes_here } else { 0 } {
                            let half = usize::from(c > 0 && format == ChromaFormat::Chroma420);
                            let stride = w.next_multiple_of(CTB) >> half;
                            let width = frame.widths[c] as usize;
                            for (y, line) in frame.planes[c].chunks(width).enumerate() {
                                assert!(
                                    line == &decoded[c][y * stride..][..width],
                                    "{w}x{h} {depth} {format:?} {speed:?} {qp}: plane {c}, line {y}"
                                );
                            }
                        }
                    });
                    let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
                    let stride = frame.widths[0] as usize;
                    let (mut sum, mut count) = (0.0, 0.0);
                    for y in 0..h {
                        for x in 0..w {
                            let a = f64::from(frame.planes[0][y * stride + x]);
                            sum += (a - f64::from(planes[0][y * w + x])).powi(2);
                            count += 1.0;
                        }
                    }
                    let error = (sum / count).sqrt() / f64::from(1 << (depth - 8));
                    assert!(
                        error < most,
                        "{w}x{h} {depth} {format:?} {speed:?} {qp}: {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn black_and_white_stay_exact_in_coarse_pictures() {
        for v in [0, 255] {
            let y = vec![v; 96 * 64];
            let planes = Planes16 {
                y: &y,
                chroma: None,
                bit_depth: 8,
            };
            let options = CodingOptions::new(ChromaFormat::Monochrome, false);
            for qp in 30..=51 {
                let config = EncoderConfig {
                    qp,
                    ..Default::default()
                };
                let picture = encode_picture16_with(96, 64, planes, &options, &config).unwrap();
                let frame = decode_picture(&picture.annex_b(), DecodeOptions::default()).unwrap();
                assert!(frame.planes[0].iter().all(|&s| s == v), "{v} at QP {qp}");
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
