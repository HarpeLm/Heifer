//! Pictures with loss, for [`SpeedPreset::Fastest`](crate::SpeedPreset::Fastest).
//!
//! Sizes and modes of the blocks are decided from the source, for all rows at once; rows are then
//! predicted from what was decoded, transformed, quantized and coded in one pass, each two tree
//! blocks behind the one above. Nothing is coded twice, and since the in-loop filters do not take
//! part in intra prediction, they are left to the decoder: deblocking is on, SAO is off.

use super::coder::ResidualTools;
use super::intra::{Around, Refs, predict, smooths};
use super::transform::{forward, inverse, satd8};
use super::*;

/// Costs count squared errors in units of `(quantization step / 64)²`: the Lagrangian is then the
/// same for every QP.
const FRACTION: u32 = 6;

/// The Lagrangian: the cost of a bit.
const BIT: u32 = 310;

/// Added to 1/64 levels before they are cut to whole ones: a dead zone of about a third.
const ROUND: u32 = 21;

/// Estimated bits of a level that is not zero, in quarters, besides those of its magnitude.
const LEVEL_BITS: u32 = 12;

/// The cost of a bit of the mode, in 1/64 of the quantization step.
const MODE_BIT: u32 = 32;

/// What hiding a sign pays for a level that comes or saves for one that goes, in 1/64 of a level.
const HIDE: i32 = 16;

/// Encodes a 4:2:0, 4:4:4 or monochrome picture whose planes were checked by the caller.
pub(crate) fn encode_lossy(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    chroma_format: u8,
    config: &EncoderConfig,
) -> EncodedPicture {
    let (w, h) = (width as usize, height as usize);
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
        qps: Vec::new(),
        initial: Contexts::new(params.qp),
    };
    picture.qps = picture.adapted_qps(config.threads);
    let starts: Vec<OnceLock<Contexts>> = (0..=rows).map(|_| OnceLock::new()).collect();
    let _ = starts[0].set(picture.initial);
    let edges: Vec<OnceLock<Edge>> = (0..rows * columns).map(|_| OnceLock::new()).collect();
    let substreams = for_rows(rows, config.threads, Scratch::default, |y, scratch| {
        let above = (y > 0).then(|| &edges[(y - 1) * columns..][..columns]);
        let here = &edges[y * columns..][..columns];
        picture.row(y, (&starts[y], above), (&starts[y + 1], here), scratch)
    });
    encoded(&params, &substreams)
}

/// The last line of a coded tree block, for the row below.
struct Edge {
    lines: [[u16; CTB]; 3],
    depths: [u8; CTB / 8],
}

/// Lets the next row go on if this one panicked: see [`Release`].
struct ReleaseEdges<'a>(&'a [OnceLock<Edge>]);

impl Drop for ReleaseEdges<'_> {
    fn drop(&mut self) {
        for edge in self.0 {
            edge.get_or_init(|| Edge {
                lines: [[0; CTB]; 3],
                depths: [0; CTB / 8],
            });
        }
    }
}

struct ReleaseContexts<'a>(&'a OnceLock<Contexts>, Contexts);

impl Drop for ReleaseContexts<'_> {
    fn drop(&mut self) {
        self.0.get_or_init(|| self.1);
    }
}

/// Buffers that a thread keeps from row to row.
#[derive(Default)]
struct Scratch {
    units: Vec<Unit>,
    ends: Vec<usize>,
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
    /// The QP of each coding tree block.
    qps: Vec<i32>,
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
    fn adapted_qps(&self, threads: usize) -> Vec<i32> {
        let plane = &self.src[0];
        let columns = self.width / CTB;
        if columns * self.height == CTB {
            return vec![self.qp];
        }
        let shift = self.bit_depth - 8;
        let energies = for_rows(
            self.height / CTB,
            threads,
            || (),
            |row, ()| {
                let energy = |x: usize, y: usize| {
                    let (mut sum, mut squares) = (0u32, 0u32);
                    for y in y..y + 16 {
                        for &v in &plane.samples[y * self.width + x..][..16] {
                            let v = u32::from(v >> shift);
                            sum += v;
                            squares += v * v;
                        }
                    }
                    let variance = f64::from(squares) / 256.0 - f64::from(sum).powi(2) / 65536.0;
                    (variance + 1.0).ln()
                };
                (0..columns)
                    .map(|c| {
                        let (x, y) = (c * CTB, row * CTB);
                        let four = [(x, y), (x + 16, y), (x, y + 16), (x + 16, y + 16)];
                        four.map(|(x, y)| energy(x, y)).iter().sum::<f64>() / 4.0
                    })
                    .collect::<Vec<_>>()
            },
        )
        .concat();
        let mean = energies.iter().sum::<f64>() / energies.len() as f64;
        energies
            .iter()
            .map(|e| {
                let delta = (1.2 * (e - mean)).round() as i32;
                (self.qp + delta.clamp(-8, 8)).clamp(0, 51)
            })
            .collect()
    }

    /// The QPs of the three planes for a luma QP, with the offset of the bit depth.
    fn plane_qps(&self, qp: i32) -> [i32; 3] {
        // The parameter sets lower the QP of chroma by 2.
        let c = (qp - 2).max(-6 * (i32::from(self.bit_depth) - 8));
        let c = match self.half {
            1 if c >= 30 => crate::transform::chroma_qp(c),
            _ => c.min(51),
        };
        [qp, c, c].map(|qp| qp + 6 * (i32::from(self.bit_depth) - 8))
    }

    /// Decides and codes a row of coding tree blocks; returns its substream.
    fn row(
        &self,
        row: usize,
        (start, above): (&OnceLock<Contexts>, Option<&[OnceLock<Edge>]>),
        (next, edges): (&OnceLock<Contexts>, &[OnceLock<Edge>]),
        scratch: &mut Scratch,
    ) -> Vec<u8> {
        let _release = (ReleaseContexts(next, self.initial), ReleaseEdges(edges));
        let y0 = row * CTB;
        let mut modes = Modes::new(self.width, y0);
        let Scratch {
            units,
            ends,
            bytes,
            decoded,
        } = scratch;
        units.clear();
        ends.clear();
        let columns = self.width / CTB;
        for x in 0..columns {
            let quantizers = self.quantizers(self.qps[row * columns + x])[0];
            self.decide(x * CTB, y0, &quantizers, &mut modes, units);
            ends.push(units.len());
        }
        let mut depths = Depths::new(self.width, y0, units);
        for (c, plane) in decoded.iter_mut().enumerate().take(self.src.len()) {
            let half = if c > 0 { self.half } else { 0 };
            plane.resize((self.width >> half) * ((CTB >> half) + 1), 0);
        }
        // What the next tree block needs of the row above, once it is there.
        let wait = |x: usize, decoded: &mut [Vec<u16>; 3], depths: &mut Depths| {
            let Some(edge) = above.and_then(|a| a.get(x)) else {
                return;
            };
            let edge = edge.wait();
            for (c, (plane, line)) in decoded.iter_mut().zip(&edge.lines).enumerate() {
                if c < self.src.len() {
                    let n = if c > 0 { CTB >> self.half } else { CTB };
                    plane[x * n..][..n].copy_from_slice(&line[..n]);
                }
            }
            depths.depths[x * (CTB / 8)..][..CTB / 8].copy_from_slice(&edge.depths);
        };
        wait(0, decoded, &mut depths);
        if columns > 1 {
            wait(1, decoded, &mut depths);
        }
        let mut coder = Coder::new(*start.wait(), std::mem::take(bytes));
        let mut qp = self.qp;
        let mut from = 0;
        for (i, &end) in ends.iter().enumerate() {
            if i > 0 {
                wait(i + 1, decoded, &mut depths);
            }
            let mut rest = units[from..end].iter();
            from = end;
            let target = self.qps[row * columns + i];
            let mut block = Block {
                quantizers: self.quantizers(target),
                delta: Some(target - qp),
                modes: &modes,
                decoded,
                y0,
            };
            let at = (i * CTB, y0);
            let mut code = |coder: &mut Coder, unit: &Unit| self.code_unit(coder, unit, &mut block);
            depths.code_tree(&mut coder, at, LOG2_CTB, &mut rest, &mut code);
            if block.delta.is_none() {
                qp = target;
            }
            let mut edge = Edge {
                lines: [[0; CTB]; 3],
                depths: [0; CTB / 8],
            };
            for (c, line) in edge.lines.iter_mut().enumerate().take(self.src.len()) {
                let half = if c > 0 { self.half } else { 0 };
                let (n, stride) = (CTB >> half, self.width >> half);
                line[..n].copy_from_slice(&decoded[c][n * stride + i * n..][..n]);
            }
            let last = depths.stride * (CTB / 8) + i * (CTB / 8);
            edge.depths
                .copy_from_slice(&depths.depths[last..][..CTB / 8]);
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
        x: usize,
        y: usize,
        quantizers: &[Quantizer; 4],
        modes: &mut Modes,
        units: &mut Vec<Unit>,
    ) {
        let first = units.len();
        let (whole, mode) = self.try_block::<32, 16>(x, y, &quantizers[3], modes);
        let mut split = 0;
        for k in 0..4 {
            let (x, y) = (x + (k & 1) * 16, y + (k >> 1) * 16);
            let first = units.len();
            let (whole, mode) = self.try_block::<16, 8>(x, y, &quantizers[2], modes);
            let mut four = 0;
            for k in 0..4 {
                let (x, y) = (x + (k & 1) * 8, y + (k >> 1) * 8);
                let (cost, mode) = self.try_block::<8, 4>(x, y, &quantizers[1], modes);
                four += cost;
                modes.set(x, y, 8, mode);
                units.push(Unit::new(x, y, 3, mode));
            }
            split += four.min(whole);
            if whole <= four {
                units.truncate(first);
                units.push(Unit::new(x, y, 4, mode));
                modes.set(x, y, 16, mode);
            }
        }
        if whole <= split {
            units.truncate(first);
            units.push(Unit::new(x, y, 5, mode));
            modes.set(x, y, 32, mode);
        }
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
            for rows in r.chunks_exact(8) {
                for i in (0..N).step_by(8) {
                    let mut block = [[0; 8]; 8];
                    for (b, r) in block.iter_mut().zip(rows) {
                        for (b, r) in b.iter_mut().zip(&r[i..i + 8]) {
                            *b = r >> deeper;
                        }
                    }
                    cost += satd8(&block) << deeper;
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
        if colour {
            coder.bin(ctx::INTRA_CHROMA_PRED_MODE, false);
        }
        let mode = unit.blocks[0].mode;
        let mut levels = [[[0; 16]; 64]; 3];
        let mut coded = [false; 3];
        let log2_chroma = unit.log2 - self.half as u8;
        for c in 0..self.src.len() {
            let log2 = if c == 0 { unit.log2 } else { log2_chroma };
            let levels = &mut levels[c];
            let at = (c, unit.x, unit.y, mode);
            coded[c] = match log2 {
                2 => self.code_block::<4, 2>(at, block, levels),
                3 => self.code_block::<8, 4>(at, block, levels),
                4 => self.code_block::<16, 8>(at, block, levels),
                _ => self.code_block::<32, 16>(at, block, levels),
            };
        }
        if colour {
            coder.bin(ctx::CBF_CHROMA, coded[1]);
            coder.bin(ctx::CBF_CHROMA, coded[2]);
        }
        coder.bin(ctx::CBF_LUMA + 1, coded[0]);
        if coded.contains(&true) {
            if let Some(delta) = block.delta.take() {
                code_qp_delta(coder, delta);
            }
        }
        for (c, coded) in coded.iter().enumerate() {
            if *coded {
                let log2 = if c == 0 { unit.log2 } else { log2_chroma };
                let scan = if c == 0 || self.half == 0 {
                    scan_of(mode, log2)
                } else {
                    // 4×4 blocks only in 4:2:0 (§7.4.9.11).
                    scan_of(mode, log2 + 1)
                };
                code_levels(coder, &levels[c], log2, c == 0, scan);
            }
        }
    }

    /// Predicts, transforms, quantizes and decodes the block of plane `c` of the unit at `(x, y)`;
    /// returns whether it has levels.
    #[inline(never)]
    fn code_block<const N: usize, const H: usize>(
        &self,
        (c, x, y, mode): (usize, usize, usize, u8),
        block: &mut Block<'_>,
        out: &mut Levels,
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
        let coefficients = forward::<N, H>(&r, self.bit_depth);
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
            to_blocks(&levels, &mut out[..]);
            let mut fine = [[0; 16]; 64];
            to_blocks(&exact, &mut fine);
            let scan = if c == 0 || self.half == 0 {
                scan_of(mode, N.ilog2() as u8)
            } else {
                scan_of(mode, N.ilog2() as u8 + 1)
            };
            for (k, (block, fine)) in out[..N * N / 16].iter_mut().zip(&fine).enumerate() {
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
            let c = levels.map(|row| row.map(|l| quantizer.restore(l)));
            r = inverse::<N, H>(&c, (width, height), self.bit_depth);
        } else {
            r = [[0; N]; N];
        }
        for (j, (r, p)) in r.iter().zip(&pred).enumerate() {
            let row = &mut decoded[at + j * stride..][..N];
            for ((d, &r), &p) in row.iter_mut().zip(r).zip(p) {
                *d = (i32::from(p) + r).clamp(0, i32::from(max)) as u16;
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
