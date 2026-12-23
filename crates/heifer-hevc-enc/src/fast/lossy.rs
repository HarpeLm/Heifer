//! Pictures with loss, for [`SpeedPreset::Fastest`](crate::SpeedPreset::Fastest).
//!
//! Sizes and modes of the blocks are decided from the source, for all rows at once; rows are then
//! predicted from what was decoded, transformed, quantized and coded in one pass, each two tree
//! blocks behind the one above. Nothing is coded twice, and since the in-loop filters do not take
//! part in intra prediction, they are left to the decoder: deblocking is on, SAO is off.

use super::coder::ResidualTools;
use super::intra::{Around, Refs, predict, smooths};
use super::transform::{forward, forward_dst, inverse, inverse_dst, satd8};
use super::*;

/// Costs count squared errors in units of `(quantization step / 64)²`: the Lagrangian is then the
/// same for every QP.
const FRACTION: u32 = 6;

/// The Lagrangian: the cost of a bit.
const BIT: u32 = 310;

/// Added to 1/64 levels before they are cut to whole ones: a dead zone of about a third.
const ROUND: u32 = 21;

/// Estimated bits of a level that is not zero, in quarters, besides those of its magnitude.
const LEVEL_BITS: u32 = 6;

/// Bits below which a block of 32×32, or of 16×16 samples is not split.
const ENOUGH_32: u32 = 80;
const ENOUGH_16: u32 = 60;

/// The mean logarithm of the variance below which 32×32 blocks are tried before smaller ones.
const FLAT: f64 = 6.2;

/// 8×8 blocks that cost fewer bits than this are not split.
const SMALL_FROM: u32 = 60;

/// What the split costs besides the four blocks.
const SMALL_BITS: u32 = 14;

/// The cost of a bit of the mode, in 1/64 of the quantization step.
const MODE_BIT: u32 = 32;

/// What hiding a sign pays for a level that comes or saves for one that goes, in 1/64 of a level.
const HIDE: i32 = 16;

/// Encodes a 4:2:0, 4:4:4 or monochrome picture whose planes were checked by the caller.
pub(crate) fn encode_lossy(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
) -> EncodedPicture {
    let (w, h) = (width as usize, height as usize);
    let chroma_format = options.chroma_format.idc();
    let half = u32::from(chroma_format == 1);
    let rows = h.div_ceil(CTB);
    let params = StreamParams {
        width: width.next_multiple_of(CTB as u32),
        height: height.next_multiple_of(CTB as u32),
        output_width: width.next_multiple_of(1 + half),
        output_height: height.next_multiple_of(1 + half),
        chroma_format,
        bit_depth: planes.bit_depth,
        qp: i32::from(config.qp),
        full_range: config.full_range,
        colour: config.colour,
        lossless: false,
        inter: false,
        reorder_pics: 0,
        wpp: rows > 1,
        log2_ctb: LOG2_CTB,
        tu_depth: 0,
        range_tools: RangeTools::default(),
        sao: false,
        transform_skip: false,
        qp_delta_depth: 0,
        // One less in 4:2:0: the modes are chosen for luma only, which costs chroma quality.
        chroma_qp_offset: chroma_qp_offset(&planes, w, options) - i32::from(chroma_format == 1),
    };
    let mut src = vec![Plane::padded(planes.y, w, h, CTB)];
    if let Some((cb, cr)) = planes.chroma {
        let (w, h) = (w.div_ceil(1 << half), h.div_ceil(1 << half));
        src.extend([cb, cr].map(|p| Plane::padded(p, w, h, CTB >> half)));
    }
    let columns = src[0].width / CTB;
    let mut picture = Picture {
        width: src[0].width,
        height: rows * CTB,
        src,
        half: half as usize,
        bit_depth: planes.bit_depth,
        qp: params.qp,
        chroma_offset: params.chroma_qp_offset,
        qps: Vec::new(),
        energies: Vec::new(),
        initial: Contexts::new(params.qp),
    };
    picture.adapt_qps(config.threads);
    let starts: Vec<OnceLock<Contexts>> = (0..=rows).map(|_| OnceLock::new()).collect();
    let _ = starts[0].set(picture.initial);
    let edges: Vec<OnceLock<Edge>> = (0..rows * columns).map(|_| OnceLock::new()).collect();
    let substreams = code_rows(
        (picture.width, rows),
        config.threads,
        Scratch::default,
        |y| picture.decide_row(y),
        |y, decided, depths, scratch| {
            let above = (y > 0).then(|| &edges[(y - 1) * columns..][..columns]);
            let here = &edges[y * columns..][..columns];
            let (start, next) = (&starts[y], &starts[y + 1]);
            picture.code_row((y, decided, depths), (start, above), (next, here), scratch)
        },
    );
    encoded(&params, &substreams)
}

/// The last lines of the planes of a coded tree block, for the row below.
type Edge = [[u16; CTB]; 3];

/// Buffers that a thread keeps from row to row.
#[derive(Default)]
struct Scratch {
    bytes: Vec<u8>,
    /// The decoded samples of the row, below the last line of the row above.
    decoded: [Vec<u16>; 3],
}

struct Picture<'a> {
    width: usize,
    height: usize,
    src: Vec<Plane<'a>>,
    /// 1 when chroma has half the width and height.
    half: usize,
    bit_depth: u8,
    qp: i32,
    chroma_offset: i32,
    /// The QP of each coding tree block.
    qps: Vec<i32>,
    /// How busy each coding tree block is: the mean logarithm of the variance of its
    /// 8×8 blocks.
    energies: Vec<f64>,
    initial: Contexts,
}

/// Quantization with a QP, for blocks of a size.
#[derive(Clone, Copy)]
struct Quantizer {
    scale: u32,
    /// Shift of the scaled coefficients to 1/64 of a level.
    shift: u32,
    back: i32,
    back_shift: u32,
}

impl Quantizer {
    /// `qp` includes the offset of the bit depth.
    fn new(qp: i32, log2: u32, bit_depth: u8) -> Self {
        const SCALE: [u32; 6] = [26214, 23302, 20560, 18396, 16384, 14564];
        const BACK: [i32; 6] = [40, 45, 51, 57, 64, 72];
        let (period, rest) = (qp as u32 / 6, qp as usize % 6);
        let depth = u32::from(bit_depth);
        Self {
            scale: SCALE[rest],
            shift: 14 + period + 15 - depth - log2 - FRACTION,
            back: (16 * BACK[rest]) << period,
            back_shift: depth + log2 - 5,
        }
    }

    /// The magnitude of a coefficient in 1/64 of a level.
    #[inline(always)]
    fn exact(&self, c: i32) -> u32 {
        (c.unsigned_abs() * self.scale) >> self.shift
    }

    #[inline(always)]
    fn restore(&self, level: i16) -> i32 {
        let v = i32::from(level).wrapping_mul(self.back);
        ((v + (1 << (self.back_shift - 1))) >> self.back_shift).clamp(-32768, 32767)
    }
}

impl Picture<'_> {
    /// The QP of each tree block: lower where the picture is smooth, higher where it is busy, as
    /// in the other presets.
    fn adapt_qps(&mut self, threads: usize) {
        let plane = &self.src[0];
        let columns = self.width / CTB;
        let shift = self.bit_depth - 8;
        let energies = for_rows(
            self.height / CTB,
            threads,
            || (),
            |row, ()| {
                let energy = |x: usize, y: usize| {
                    let (mut sum, mut squares) = (0u32, 0u32);
                    for y in y..y + 8 {
                        for &v in &plane.samples[y * self.width + x..][..8] {
                            let v = u32::from(v >> shift);
                            sum += v;
                            squares += v * v;
                        }
                    }
                    let variance = f64::from(squares) / 64.0 - f64::from(sum).powi(2) / 4096.0;
                    (2.0 * variance + 58.5).log2()
                };
                (0..columns)
                    .map(|c| {
                        let (x, y) = (c * CTB, row * CTB);
                        let windows = (0..16).map(|i| energy(x + i % 4 * 8, y + i / 4 * 8));
                        windows.sum::<f64>() / 16.0
                    })
                    .collect::<Vec<_>>()
            },
        )
        .concat();
        let mean = energies.iter().sum::<f64>() / energies.len() as f64;
        self.qps = energies
            .iter()
            .map(|e| {
                let delta = (1.4 * (e - mean)).round() as i32;
                (self.qp + delta.clamp(-8, 8)).clamp(0, 51)
            })
            .collect();
        self.energies = energies;
    }

    /// The QPs of the three planes for a luma QP, with the offset of the bit depth.
    fn plane_qps(&self, qp: i32) -> [i32; 3] {
        let c = (qp + self.chroma_offset).max(-6 * (i32::from(self.bit_depth) - 8));
        let c = match self.half {
            1 if c >= 30 => crate::transform::chroma_qp(c),
            _ => c.min(51),
        };
        [qp, c, c].map(|qp| qp + 6 * (i32::from(self.bit_depth) - 8))
    }

    fn decide_row(&self, row: usize) -> Decided {
        Decided::new(self.width, row * CTB, |x, modes, units| {
            let at = row * (self.width / CTB) + x / CTB;
            let quantizers = self.quantizers(self.qps[at])[0];
            let flat = self.energies[at] < FLAT;
            self.decide((x, row * CTB), flat, &quantizers, modes, units);
        })
    }

    /// Codes a row of coding tree blocks; returns its substream.
    fn code_row(
        &self,
        (row, decided, depths): (usize, &Decided, &Depths),
        (start, above): (&OnceLock<Contexts>, Option<&[OnceLock<Edge>]>),
        (next, edges): (&OnceLock<Contexts>, &[OnceLock<Edge>]),
        scratch: &mut Scratch,
    ) -> Vec<u8> {
        let _contexts = Release(next, || self.initial);
        let _edges: Vec<_> = edges.iter().map(|e| Release(e, || [[0; CTB]; 3])).collect();
        let y0 = row * CTB;
        let Decided {
            modes, units, ends, ..
        } = decided;
        let Scratch { bytes, decoded } = scratch;
        let columns = self.width / CTB;
        for (c, plane) in decoded.iter_mut().enumerate().take(self.src.len()) {
            let half = if c > 0 { self.half } else { 0 };
            plane.resize((self.width >> half) * ((CTB >> half) + 1), 0);
        }
        // What the next tree block needs of the row above, once it is there.
        let wait = |x: usize, decoded: &mut [Vec<u16>; 3]| {
            let Some(edge) = above.and_then(|a| a.get(x)) else {
                return;
            };
            let lines = edge.wait();
            for (c, (plane, line)) in decoded.iter_mut().zip(lines).enumerate() {
                if c < self.src.len() {
                    let n = if c > 0 { CTB >> self.half } else { CTB };
                    plane[x * n..][..n].copy_from_slice(&line[..n]);
                }
            }
        };
        wait(0, decoded);
        if columns > 1 {
            wait(1, decoded);
        }
        let mut coder = Coder::new(*start.wait(), std::mem::take(bytes));
        let (mut levels, mut exact) = ([[[0; 16]; 64]; 3], [[0; 16]; 64]);
        let mut qp = self.qp;
        let mut from = 0;
        for (i, &end) in ends.iter().enumerate() {
            if i > 0 {
                wait(i + 1, decoded);
            }
            let mut rest = units[from..end].iter();
            from = end;
            let target = self.qps[row * columns + i];
            let mut block = Block {
                quantizers: self.quantizers(target),
                delta: Some(target - qp),
                modes,
                decoded,
                levels: &mut levels,
                exact: &mut exact,
                y0,
            };
            let at = (i * CTB, y0);
            let mut code = |coder: &mut Coder, unit: &Unit| self.code_unit(coder, unit, &mut block);
            depths.code_tree(&mut coder, at, LOG2_CTB, &mut rest, &mut code);
            if block.delta.is_none() {
                qp = target;
            }
            let mut edge = [[0; CTB]; 3];
            for (c, line) in edge.iter_mut().enumerate().take(self.src.len()) {
                let half = if c > 0 { self.half } else { 0 };
                let (n, stride) = (CTB >> half, self.width >> half);
                line[..n].copy_from_slice(&decoded[c][n * stride + i * n..][..n]);
            }
            let _ = edges[i].set(edge);
            if i == 1 {
                let _ = next.set(coder.contexts);
            }
            if i + 1 < columns || y0 + CTB < self.height {
                coder.go_on();
            }
        }
        *bytes = coder.finish();
        let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 64);
        escape(bytes, &mut out);
        out
    }

    /// Per plane, the quantizers of blocks of 4 to 32 samples.
    fn quantizers(&self, qp: i32) -> [[Quantizer; 4]; 3] {
        self.plane_qps(qp)
            .map(|qp| [2, 3, 4, 5].map(|log2| Quantizer::new(qp, log2, self.bit_depth)))
    }

    /// Chooses how to code a coding tree block.
    fn decide(
        &self,
        (x, y): (usize, usize),
        flat: bool,
        quantizers: &[Quantizer; 4],
        modes: &mut Modes,
        units: &mut Vec<Unit>,
    ) {
        let first = units.len();
        // Flat areas stop at the first blocks tried.
        let mut whole = (u32::MAX, 0);
        if flat {
            whole = self.try_block::<32, 16>(x, y, &quantizers[3], modes);
        }
        let mut split = 0;
        if whole.0 > ENOUGH_32 * BIT {
            for k in 0..4 {
                let (x, y) = (x + (k & 1) * 16, y + (k >> 1) * 16);
                split += self.decide16(x, y, quantizers, modes, units);
            }
            // Where a quarter was split, the whole never wins.
            if !flat && units.len() == first + 4 {
                whole = self.try_block::<32, 16>(x, y, &quantizers[3], modes);
            }
        }
        if whole.0 <= split || split == 0 {
            units.truncate(first);
            units.push(Unit::new(x, y, 5, whole.1));
            modes.set(x, y, 32, whole.1);
        }
    }

    /// Chooses how to code 16×16 samples; returns their cost.
    fn decide16(
        &self,
        x: usize,
        y: usize,
        quantizers: &[Quantizer; 4],
        modes: &mut Modes,
        units: &mut Vec<Unit>,
    ) -> u32 {
        let first = units.len();
        let (whole, mode) = self.try_block::<16, 8>(x, y, &quantizers[2], modes);
        if whole > ENOUGH_16 * BIT {
            let mut split = 0;
            for k in 0..4 {
                let (x, y) = (x + (k & 1) * 8, y + (k >> 1) * 8);
                let (cost, mode) = self.try_block::<8, 4>(x, y, &quantizers[1], modes);
                modes.set(x, y, 8, mode);
                let mut unit = Unit::new(x, y, 3, mode);
                split += self.try_small(&mut unit, cost, &quantizers[0], modes);
                units.push(unit);
            }
            if split < whole {
                return split;
            }
        }
        units.truncate(first);
        units.push(Unit::new(x, y, 4, mode));
        modes.set(x, y, 16, mode);
        whole
    }

    /// Splits the 8×8 unit, of cost `cost`, into 4×4 blocks if that is better; returns its cost.
    fn try_small(
        &self,
        unit: &mut Unit,
        cost: u32,
        quantizer: &Quantizer,
        modes: &mut Modes,
    ) -> u32 {
        if cost < SMALL_FROM * BIT {
            return cost;
        }
        let p = &self.src[0];
        let mode = unit.blocks[0].mode;
        let mut blocks = unit.blocks;
        let mut split = SMALL_BITS * BIT;
        for (k, block) in blocks.iter_mut().enumerate() {
            let (x, y) = (unit.x + (k & 1) * 4, unit.y + (k >> 1) * 4);
            let at = y * p.width + x;
            let mut refs = Refs::EMPTY;
            let around = Around::new(x, y, 4, self.width);
            refs.read(&p.samples, p.width, at, 4, around, self.bit_depth);
            let likely = modes.likely(x, y);
            let mut best = (u32::MAX, 0);
            let mut attempt = |mode: u8| {
                let pred = self.predicted::<4>(0, &refs, mode);
                let mut r = [[0i32; 4]; 4];
                for (j, (r, p)) in r.iter_mut().zip(&pred).enumerate() {
                    let row = &self.src[0].samples[at + j * self.width..][..4];
                    for ((r, &s), &p) in r.iter_mut().zip(row).zip(p) {
                        *r = i32::from(s) - i32::from(p);
                    }
                }
                let bits = if likely.contains(&mode) { 3 } else { 6 };
                let c = forward_dst(&r, self.bit_depth);
                let cost = rate_distortion(&c, quantizer) + bits * BIT;
                if cost < best.0 {
                    best = (cost, mode);
                }
            };
            for mode in [0, 1, 10, 26] {
                attempt(mode);
            }
            if ![0, 1, 10, 26].contains(&mode) {
                attempt(mode);
            }
            block.mode = best.1;
            modes.set(x, y, 4, best.1);
            split += best.0;
            if split >= cost {
                modes.set(unit.x, unit.y, 8, mode);
                return cost;
            }
        }
        unit.four = true;
        unit.blocks = blocks;
        split
    }

    /// The prediction of a block of plane `c` by `mode`, from references smoothed as it needs.
    #[inline(always)]
    fn predicted<const N: usize>(&self, c: usize, refs: &Refs, mode: u8) -> [[u16; N]; N] {
        let max = (1 << self.bit_depth) - 1;
        let mut pred = [[0u16; N]; N];
        predict(refs, mode, c == 0 && N < 32, max, &mut pred);
        if (2..18).contains(&mode) {
            let turned = pred;
            for (j, row) in pred.iter_mut().enumerate() {
                for (i, p) in row.iter_mut().enumerate() {
                    *p = turned[i][j];
                }
            }
        }
        pred
    }

    /// The best mode of a block by its Hadamard cost, and its estimated cost.
    #[inline(never)]
    fn try_block<const N: usize, const H: usize>(
        &self,
        x: usize,
        y: usize,
        quantizer: &Quantizer,
        modes: &Modes,
    ) -> (u32, u8) {
        let p = &self.src[0];
        let at = y * p.width + x;
        let mut refs = Refs::EMPTY;
        let around = Around::new(x, y, N, self.width);
        refs.read(&p.samples, p.width, at, N, around, self.bit_depth);
        let mut smoothed = Refs::EMPTY;
        if N < 32 || !refs.strong(self.bit_depth, &mut smoothed) {
            refs.smooth(N, &mut smoothed);
        }
        let mut source = [[[0i16; N]; N]; 2];
        for j in 0..N {
            let row = &p.samples[at + j * p.width..][..N];
            for i in 0..N {
                source[0][j][i] = row[i] as i16;
                source[1][i][j] = row[i] as i16;
            }
        }
        let likely = modes.likely(x, y);
        // One step of the quantizer is worth this many bits of mode.
        let bit = (1u32 << (quantizer.shift + FRACTION)) / quantizer.scale;
        let bit = (bit >> (15 - u32::from(self.bit_depth) - N.ilog2())) * MODE_BIT / 64;
        let mut best = (u32::MAX, 0, [[0i16; N]; N]);
        let mut attempt = |mode: u8| {
            let refs = if smooths(mode, N) { &smoothed } else { &refs };
            let mut pred = [[0u16; N]; N];
            predict(refs, mode, N < 32, (1 << self.bit_depth) - 1, &mut pred);
            let mut r = source[usize::from((2..18).contains(&mode))];
            for (r, &p) in r.as_flattened_mut().iter_mut().zip(pred.as_flattened()) {
                *r -= p as i16;
            }
            let mut cost = match likely.iter().position(|&m| m == mode) {
                Some(0) => 2 * bit,
                Some(_) => 3 * bit,
                None => 6 * bit,
            };
            // Of 8 bits, for sums that fit.
            let deeper = self.bit_depth - 8;
            let (mut block, mut buffer) = ([0; 64], [0; 64]);
            for rows in r.chunks_exact(8) {
                for i in (0..N).step_by(8) {
                    for (b, r) in block.chunks_exact_mut(8).zip(rows) {
                        for (b, r) in b.iter_mut().zip(&r[i..i + 8]) {
                            *b = r >> deeper;
                        }
                    }
                    cost += satd8(&mut block, &mut buffer) << deeper;
                }
            }
            if cost < best.0 {
                best = (cost, mode, r);
            }
        };
        attempt(0);
        attempt(1);
        let angle = direction(&source[0]);
        attempt(angle);
        if N < 32 {
            for mode in [angle - 2, angle + 2] {
                if (2..=34).contains(&mode) {
                    attempt(mode);
                }
            }
            for mode in likely {
                if mode > 1 && mode.abs_diff(angle) > 2 {
                    attempt(mode);
                }
            }
        }
        let (_, mode, r) = best;
        let bits = if likely.contains(&mode) { 3 } else { 6 } + 3;
        let c = forward::<N, H>(&r.map(|row| row.map(i32::from)), self.bit_depth);
        (rate_distortion(&c, quantizer) + bits * BIT, mode)
    }

    fn code_unit(&self, coder: &mut Coder, unit: &Unit, block: &mut Block<'_>) {
        if unit.log2 == 3 {
            coder.bin(ctx::PART_MODE, !unit.four);
        }
        code_modes(coder, unit, block.modes);
        let colour = self.src.len() == 3;
        // In 4:2:0 the chroma of four 4×4 blocks is one block.
        let blocks = if unit.four { 4 } else { 1 };
        let chroma_blocks = if self.half == 1 { 1 } else { blocks };
        if colour {
            for _ in 0..chroma_blocks {
                coder.bin(ctx::INTRA_CHROMA_PRED_MODE, false);
            }
        }
        let log2 = unit.log2 - u8::from(unit.four);
        let log2_chroma = if self.half == 1 { unit.log2 - 1 } else { log2 };
        let mut coded = [[false; 3]; 4];
        for (c, _) in self.src.iter().enumerate() {
            let (log2, blocks) = if c == 0 {
                (log2, blocks)
            } else {
                (log2_chroma, chroma_blocks)
            };
            for k in 0..blocks {
                let (x, y) = (unit.x + (k & 1) * 4, unit.y + (k >> 1) * 4);
                let at = (c, x, y, unit.blocks[k].mode);
                coded[k][c] = match log2 {
                    2 => self.code_block::<4, 2>(at, k, block),
                    3 => self.code_block::<8, 4>(at, k, block),
                    4 => self.code_block::<16, 8>(at, k, block),
                    _ => self.code_block::<32, 16>(at, k, block),
                };
            }
        }
        let any = [1, 2].map(|c| coded.iter().any(|k| k[c]));
        if colour {
            any.iter().for_each(|&any| coder.bin(ctx::CBF_CHROMA, any));
        }
        for k in 0..blocks {
            let mut chroma = any;
            if k > 0 || chroma_blocks > 1 {
                chroma = [coded[k][1], coded[k][2]];
            }
            if chroma_blocks > 1 {
                for c in 0..2 {
                    if any[c] {
                        coder.bin(ctx::CBF_CHROMA + 1, chroma[c]);
                    }
                }
            }
            coder.bin(ctx::CBF_LUMA + usize::from(!unit.four), coded[k][0]);
            if coded[k][0] || chroma.contains(&true) {
                if let Some(delta) = block.delta.take() {
                    code_qp_delta(coder, delta);
                }
            }
            if coded[k][0] {
                let scan = scan_of(unit.blocks[k].mode, log2);
                code_levels(coder, &block.levels[0][k..], log2, true, scan);
            }
            // One block of chroma comes after the last one of luma.
            let k = if chroma_blocks == blocks {
                k
            } else if k == 3 {
                0
            } else {
                continue;
            };
            for c in 1..3 {
                if coded[k][c] {
                    let scan = self.chroma_scan(unit.blocks[k].mode, log2_chroma);
                    code_levels(coder, &block.levels[c][k..], log2_chroma, false, scan);
                }
            }
        }
    }

    /// The scan of the levels of a chroma block: 8×8 blocks of 4:2:0 are always diagonal
    /// (§7.4.9.11).
    fn chroma_scan(&self, mode: u8, log2: u8) -> ScanType {
        scan_of(mode, log2 + self.half as u8)
    }

    /// Predicts, transforms, quantizes and decodes the block of plane `c` of the unit at `(x, y)`,
    /// whose levels go from the 4×4 block `first` of the buffer on; returns whether it has levels.
    #[inline(never)]
    fn code_block<const N: usize, const H: usize>(
        &self,
        (c, x, y, mode): (usize, usize, usize, u8),
        first: usize,
        block: &mut Block<'_>,
    ) -> bool {
        let half = if c > 0 { self.half } else { 0 };
        let stride = self.width >> half;
        let decoded = &mut block.decoded[c];
        let at = (((y - block.y0) >> half) + 1) * stride + (x >> half);
        let mut sharp = Refs::EMPTY;
        let around = Around::new(x, y, N << half, self.width);
        sharp.read(decoded, stride, at, N, around, self.bit_depth);
        let mut smoothed = Refs::EMPTY;
        let refs = if (c == 0 || self.half == 0) && smooths(mode, N) {
            if N < 32 || c > 0 || !sharp.strong(self.bit_depth, &mut smoothed) {
                sharp.smooth(N, &mut smoothed);
            }
            &smoothed
        } else {
            &sharp
        };
        let max = (1 << self.bit_depth) - 1;
        let pred = self.predicted::<N>(c, refs, mode);
        let src = &self.src[c];
        let from = (y >> half) * stride + (x >> half);
        let mut r = [[0i32; N]; N];
        for (j, (r, p)) in r.iter_mut().zip(&pred).enumerate() {
            let row = &src.samples[from + j * stride..][..N];
            for ((r, &s), &p) in r.iter_mut().zip(row).zip(p) {
                *r = i32::from(s) - i32::from(p);
            }
        }
        let quantizer = block.quantizers[c][N.ilog2() as usize - 2];
        // No weight of the transform is above 90, so this bounds the coefficients. Below a level,
        // as in flat areas, the prediction stands.
        let sum: u32 = r.as_flattened().iter().map(|v| v.unsigned_abs()).sum();
        let scale = 2 * N.ilog2() + u32::from(self.bit_depth) - 3;
        let bound = ((u64::from(sum) * 90 * 90) >> scale) + 2;
        if bound < 1 << 15 && quantizer.exact(bound as i32) + ROUND < 1 << FRACTION {
            for (j, p) in pred.iter().enumerate() {
                decoded[at + j * stride..][..N].copy_from_slice(p);
            }
            return false;
        }
        // 4×4 luma blocks use the DST, of which only that size exists.
        let mut coefficients = [[0; N]; N];
        if c == 0 && N == 4 {
            let mut four = [[0; 4]; 4];
            four.as_flattened_mut().copy_from_slice(r.as_flattened());
            let four = forward_dst(&four, self.bit_depth);
            coefficients
                .as_flattened_mut()
                .copy_from_slice(four.as_flattened());
        } else {
            coefficients = forward::<N, H>(&r, self.bit_depth);
        }
        let mut levels = [[0i16; N]; N];
        let mut exact = [[0u16; N]; N];
        for ((l, e), &c) in levels
            .as_flattened_mut()
            .iter_mut()
            .zip(exact.as_flattened_mut())
            .zip(coefficients.as_flattened())
        {
            let x = quantizer.exact(c);
            *e = x.min(65535) as u16;
            let level = ((x + ROUND) >> FRACTION).min(32767) as i32;
            *l = if c < 0 { -level } else { level } as i16;
        }
        let any = levels.as_flattened().iter().fold(0, |a, l| a | l) != 0;
        if any {
            let out = &mut block.levels[c][first..][..N * N / 16];
            let fine = &mut block.exact[..N * N / 16];
            to_blocks(&levels, out);
            to_blocks(&exact, fine);
            let log2 = N.ilog2() as u8;
            let scan = if c == 0 {
                scan_of(mode, log2)
            } else {
                self.chroma_scan(mode, log2)
            };
            for (k, (block, fine)) in out.iter_mut().zip(fine).enumerate() {
                let (j, i) = (k / (N / 4) * 4, k % (N / 4) * 4);
                let negative = |p: usize| coefficients[j + p / 4][i + p % 4] < 0;
                if let Some((p, level)) = hide_sign(block, fine, scan, negative) {
                    block[p] = level;
                    levels[j + p / 4][i + p % 4] = level;
                }
            }
            // The extent of the levels.
            let (mut width, mut height) = (0, 0);
            let mut columns = [0i16; N];
            for (j, row) in levels.iter().enumerate() {
                let mut any = 0;
                for (c, l) in columns.iter_mut().zip(row) {
                    *c |= l;
                    any |= l;
                }
                if any != 0 {
                    height = j + 1;
                }
            }
            for (i, &c) in columns.iter().enumerate() {
                if c != 0 {
                    width = i + 1;
                }
            }
            let plane = c;
            let c = levels.map(|row| row.map(|l| quantizer.restore(l)));
            if plane == 0 && N == 4 {
                let mut four = [[0; 4]; 4];
                four.as_flattened_mut().copy_from_slice(c.as_flattened());
                let four = inverse_dst(&four, self.bit_depth);
                r.as_flattened_mut().copy_from_slice(four.as_flattened());
            } else {
                r = inverse::<N, H>(&c, (width, height), self.bit_depth);
            }
        } else {
            r = [[0; N]; N];
        }
        for (j, (r, p)) in r.iter().zip(&pred).enumerate() {
            let row = &mut decoded[at + j * stride..][..N];
            for ((d, &r), &p) in row.iter_mut().zip(r).zip(p) {
                *d = (i32::from(p) + r).clamp(0, max) as u16;
            }
        }
        any
    }
}

/// What the units of a tree block share.
struct Block<'a> {
    quantizers: [[Quantizer; 4]; 3],
    /// The change of QP, until it is coded.
    delta: Option<i32>,
    modes: &'a Modes,
    decoded: &'a mut [Vec<u16>; 3],
    levels: &'a mut [Levels; 3],
    /// The magnitudes of a block of coefficients in 1/64 of a level.
    exact: &'a mut [[u16; 16]; 64],
    /// First line of the row.
    y0: usize,
}

/// The angular mode along the main direction of a block, from the gradients of its samples.
fn direction<const N: usize>(s: &[[i16; N]; N]) -> u8 {
    let (mut xx, mut yy, mut xy) = (0i32, 0i32, 0i32);
    for (a, b) in s.iter().zip(&s[1..]) {
        for i in 0..N - 1 {
            let gx = i32::from(a[i + 1]) - i32::from(a[i]) + i32::from(b[i + 1]) - i32::from(b[i]);
            let gy = i32::from(b[i]) - i32::from(a[i]) + i32::from(b[i + 1]) - i32::from(a[i + 1]);
            let (gx, gy) = (gx >> 1, gy >> 1);
            xx += gx * gx;
            yy += gy * gy;
            xy += gx * gy;
        }
    }
    // The gradient is across the edges: turn it by a quarter to get (dx, dy) along them.
    let angle = 0.5 * (2.0 * xy as f32).atan2((xx - yy) as f32);
    let (dy, dx) = (angle.cos(), -angle.sin());
    // Vertical modes predict from (angle / 32) samples to the right per line, going up.
    let nearest = |tangent: f32| {
        let t = (tangent.abs() * 32.0) as i32;
        let steps = [2, 5, 9, 13, 17, 21, 26, 32];
        let k = (0..8)
            .filter(|&k| 2 * t > steps[k] + if k > 0 { steps[k - 1] } else { 0 })
            .count();
        k as i32 * if tangent < 0.0 { -1 } else { 1 }
    };
    if dy.abs() >= dx.abs() {
        (26 - nearest(dx / dy)) as u8
    } else {
        (10 + nearest(dy / dx)) as u8
    }
}

/// Sign data hiding (§7.4.9.11): the change of one level that gives a 4×4 block the parity that
/// the sign of its first level asks for, if it needs one.
#[inline(always)]
fn hide_sign(
    block: &[i16; 16],
    exact: &[u16; 16],
    scan: ScanType,
    negative: impl Fn(usize) -> bool,
) -> Option<(usize, i16)> {
    let coded = coder::mask(block, scan);
    if coded == 0 {
        return None;
    }
    let (first, last) = (coded.trailing_zeros(), 31 - coded.leading_zeros());
    if last - first <= 3 {
        return None;
    }
    let raster = heifer_hevc_dec::scan::sub_raster(scan);
    let place = |n: u32| usize::from(raster[n as usize & 15] & 15);
    let odd = block.iter().fold(0, |a, &l| a ^ l) & 1 != 0;
    if odd == (block[place(first)] < 0) {
        return None;
    }
    let mut best = (i32::MAX, 0, 0);
    for n in first..=last {
        let p = place(n);
        let level = i32::from(block[p].unsigned_abs());
        let rest = i32::from(exact[p]) - (level << FRACTION);
        let (step, mut cost) = if rest > 0 {
            (1, -2 * rest)
        } else {
            (-1, 2 * rest)
        };
        if level == 0 {
            // A new level costs bits.
            cost += HIDE;
        } else if level == 1 && step < 0 {
            if n == first || n == last {
                continue;
            }
            cost -= HIDE;
        }
        if cost < best.0 {
            best = (cost, p, level + step);
        }
    }
    let (_, p, level) = best;
    Some((p, if negative(p) { -level } else { level } as i16))
}

/// Estimated cost of coding coefficients: their squared error once quantized, and their bits.
#[inline(always)]
fn rate_distortion<const N: usize>(c: &[[i32; N]; N], quantizer: &Quantizer) -> u32 {
    let (mut error, mut bits) = (0u32, 0u32);
    for &c in c.as_flattened() {
        let x = quantizer.exact(c).min(1 << 14);
        let level = (x + ROUND) >> FRACTION;
        let e = x as i32 - (level << FRACTION) as i32;
        error += (e * e) as u32;
        // In half bits.
        let coded = u32::from(level != 0);
        bits += coded * LEVEL_BITS / 2 + 4 * (32 - level.leading_zeros());
    }
    error + bits * BIT / 2
}

/// `cu_qp_delta_abs` and its sign.
fn code_qp_delta(coder: &mut Coder, delta: i32) {
    let v = delta.unsigned_abs();
    for i in 0..v.min(5) {
        coder.bin(ctx::CU_QP_DELTA_ABS + usize::from(i > 0), true);
    }
    if v < 5 {
        coder.bin(ctx::CU_QP_DELTA_ABS + usize::from(v > 0), false);
    } else {
        // Exponential Golomb of order 0.
        let rest = v - 5 + 1;
        let n = rest.ilog2();
        coder.bypass((1 << (n + 1)) - 2, n + 1);
        coder.bypass(rest - (1 << n), n);
    }
    if v > 0 {
        coder.bypass(u32::from(delta < 0), 1);
    }
}

/// The residual coding of the coder, compiled for the tools of these pictures.
#[inline(never)]
fn code_levels(coder: &mut Coder, levels: &[[i16; 16]], log2: u8, luma: bool, scan: ScanType) {
    coder.residual(levels, log2 - 2, luma, scan, ResidualTools::default(), true);
}
