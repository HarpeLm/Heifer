//! Lossless pictures: GBR 4:4:4 or one plane, without transform or quantization.
//!
//! The reconstruction is the source, so that every block is decided from the source alone: rows of
//! coding tree blocks are decided on all threads at once, and coded as soon as the contexts of the
//! row above are known.
//!
//! What makes the files small are tools of the Range Extensions that libheif, ffmpeg and Apple's
//! decoder all read:
//!
//! - implicit RDPCM: horizontal and vertical modes predict each sample from its neighbour, in
//!   blocks of any size. Only 32×32 blocks use these modes: ffmpeg does not turn off the smoothing
//!   of the edges of smaller ones, as the standard asks;
//! - cross-component prediction: the residuals of B and R are predicted from those of G;
//! - persistent Rice adaptation, and a single context for all `sig_coeff_flag`.
//!
//! Smaller blocks, with the other modes, serve drawings and text. The DC mode is left out:
//! heifer up to 1.9 does not smooth its edges with implicit RDPCM. The slow presets also try the
//! picture without RDPCM, with every mode in every block.

use std::sync::LazyLock;

use super::coder::ResidualTools;
use super::intra::{Around, Refs, predict, smooths};
use super::*;
use crate::encoder::SpeedPreset;

const HORIZONTAL: u8 = 10;
const VERTICAL: u8 = 26;

/// Modes for blocks below 32×32, the most useful ones first. The horizontal, vertical and DC modes
/// come last, for pictures without implicit RDPCM only: see the module documentation.
const SMALL_MODES: [u8; 35] = [
    0, 18, 34, 2, 9, 11, 25, 27, 6, 14, 22, 30, 8, 12, 24, 28, 3, 4, 5, 7, 13, 15, 16, 17, 19, 20,
    21, 23, 29, 31, 32, 33, 1, 10, 26,
];

/// How far a preset searches the smaller blocks.
struct Search {
    /// Whether tree blocks where they look useless are skipped.
    skip: bool,
    /// How many of [`SMALL_MODES`] are tried in 16×16 blocks, and in smaller ones.
    modes: [usize; 2],
    /// How many modes are compared with B and R, after G.
    full: usize,
}

const FASTEST: Search = Search {
    skip: true,
    modes: [1, 1],
    full: 1,
};
const FAST: Search = Search {
    skip: true,
    modes: [4, 12],
    full: 2,
};
const MEDIUM: Search = Search {
    skip: true,
    modes: [12, 32],
    full: 3,
};
const SLOW: Search = Search {
    skip: false,
    modes: [32, 32],
    full: 4,
};

const TOOLS: ResidualTools = ResidualTools {
    persistent_rice: true,
    single_context: true,
    bypass: true,
};

/// Costs are in 1/16 bit.
const BIT: u32 = 16;

/// Encodes a picture whose planes were checked by the caller.
pub(crate) fn encode_lossless(
    width: u32,
    height: u32,
    rows: &Rows16<'_>,
    mono: bool,
    config: &EncoderConfig,
) -> EncodedPicture {
    let source = Source {
        rows,
        width: width as usize,
        height: height as usize,
        half: 0,
        mono,
    };
    let encode = |search, rdpcm| encode_with(&source, config, search, rdpcm);
    match config.speed {
        SpeedPreset::Fastest => encode(&FASTEST, true),
        SpeedPreset::Fast => encode(&FAST, true),
        SpeedPreset::Medium | SpeedPreset::Thorough => encode(&MEDIUM, true),
        _ => {
            // Costs are estimates: the search of Medium wins at times. Drawings may do better with
            // every mode in every block than with RDPCM.
            let mut best = encode(&MEDIUM, true);
            for rdpcm in [true, false] {
                let other = encode(&SLOW, rdpcm);
                if other.slices[0].len() < best.slices[0].len() {
                    best = other;
                }
            }
            best
        }
    }
}

fn encode_with(
    source: &Source<'_>,
    config: &EncoderConfig,
    search: &'static Search,
    rdpcm: bool,
) -> EncodedPicture {
    let (width, height) = (source.width as u32, source.height as u32);
    let (mono, bit_depth) = (source.mono, source.rows.bit_depth);
    let components = if mono { 1 } else { 3 };
    let rows = source.height.div_ceil(CTB);
    let params = StreamParams {
        width: width.next_multiple_of(CTB as u32),
        height: height.next_multiple_of(CTB as u32),
        output_width: width,
        output_height: height,
        chroma_format: if mono { 0 } else { 3 },
        bit_depth,
        qp: i32::from(config.qp),
        full_range: config.full_range,
        colour: config.colour,
        lossless: true,
        inter: false,
        reorder_pics: 0,
        wpp: rows > 1,
        chroma_qp_offset: 0,
        tc_offset: 0,
        log2_ctb: LOG2_CTB,
        tu_depth: 0,
        range_tools: RangeTools {
            single_context: true,
            implicit_rdpcm: rdpcm,
            persistent_rice: true,
            cross_component: !mono,
        },
        sao: false,
        transform_skip: false,
        qp_delta_depth: 0,
    };
    let picture = Picture {
        width: params.width as usize,
        height: rows * CTB,
        src: &[],
        bit_depth,
        costs: &LEVEL_COSTS,
        initial: Contexts::new(params.qp),
        rdpcm,
        search,
    };
    let starts: Vec<OnceLock<Contexts>> = (0..=rows).map(|_| OnceLock::new()).collect();
    let _ = starts[0].set(picture.initial);
    let substreams = code_rows(
        (picture.width, rows),
        config.threads,
        Scratch::new,
        |y, scratch| {
            let src = scratch.band.load(source, y, components);
            let picture = Picture { src, ..picture };
            Decided::new(picture.width, y * CTB, |x, modes, units| {
                picture.decide(x, y * CTB, modes, units);
            })
        },
        |y, decided, depths, scratch| {
            let Scratch {
                levels,
                bytes,
                band,
            } = scratch;
            let src = band.load(source, y, components);
            let picture = Picture { src, ..picture };
            let contexts = (&starts[y], &starts[y + 1]);
            picture.code_row(y, decided, depths, contexts, (levels, bytes))
        },
    );
    encoded(&params, substreams)
}

/// Estimated cost of a 4×4 block of residuals by the sum of their magnitudes: that of a geometric
/// distribution of this mean.
static LEVEL_COSTS: LazyLock<Vec<u16>> = LazyLock::new(|| {
    (0..4096)
        .map(|sum| {
            let mean = f64::from(sum) / 16.0;
            if sum == 0 {
                return 4;
            }
            let t = ((1.0 + mean * mean).sqrt() - 1.0) / mean;
            let bits = -((1.0 - t) / (1.0 + t)).log2() - mean * t.log2();
            ((16.5 * bits + 1.0) * f64::from(BIT)) as u16
        })
        .collect()
});

#[derive(Clone, Copy)]
struct Picture<'a> {
    width: usize,
    height: usize,
    /// The planes of the row at hand.
    src: &'a [Plane],
    bit_depth: u8,
    costs: &'static [u16],
    initial: Contexts,
    search: &'static Search,
    /// Whether the picture uses implicit RDPCM.
    rdpcm: bool,
}

/// Buffers that a thread keeps from row to row.
struct Scratch {
    levels: Box<[Levels; 3]>,
    bytes: Vec<u8>,
    band: Band,
}

impl Scratch {
    fn new() -> Self {
        Self {
            levels: Box::new([[[0; 16]; 64]; 3]),
            bytes: Vec::new(),
            band: Band::default(),
        }
    }
}

impl Picture<'_> {
    /// Codes a row of coding tree blocks; returns its substream.
    fn code_row(
        &self,
        row: usize,
        decided: &Decided,
        depths: &Depths,
        (start, next): (&OnceLock<Contexts>, &OnceLock<Contexts>),
        (levels, bytes): (&mut Box<[Levels; 3]>, &mut Vec<u8>),
    ) -> Vec<u8> {
        let _release = Release(next, || self.initial);
        let y0 = row * CTB;
        let units = &decided.take_units();
        let Decided { modes, ends, .. } = decided;
        let mut coder = Coder::new(*start.wait(), std::mem::take(bytes));
        let ctbs = ends.len();
        let mut from = 0;
        for (i, &end) in ends.iter().enumerate() {
            let mut rest = units[from..end].iter();
            let mut code =
                |coder: &mut Coder, unit: &Unit| self.code_unit(coder, unit, modes, levels);
            depths.code_tree(&mut coder, (i * CTB, y0), LOG2_CTB, &mut rest, &mut code);
            from = end;
            // With a single block in a row, the next one starts afresh.
            if i == 1 {
                let _ = next.set(coder.contexts);
            }
            if i + 1 < ctbs || y0 + CTB < self.height {
                coder.go_on();
            }
        }
        *bytes = coder.finish();
        let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 64);
        escape(bytes, &mut out);
        out
    }

    /// Chooses how to code a coding tree block.
    fn decide(&self, x: usize, y: usize, modes: &mut Modes, units: &mut Vec<Unit>) {
        let (cost, choice) = if self.rdpcm {
            self.gradients(x, y)
        } else {
            self.small::<CTB>(x, y, modes)
        };
        let first = units.len();
        if (!self.search.skip || self.has_shapes(x, y, cost, choice.mode))
            && self.split(x, y, LOG2_CTB, modes, units) < cost
        {
            return;
        }
        units.truncate(first);
        units.push(Unit {
            x,
            y,
            log2: LOG2_CTB,
            four: false,
            split: false,
            blocks: [choice; 4],
            skips: [false; 4],
            gains: [0; 3],
        });
        modes.set(x, y, CTB, choice.mode);
    }

    /// Whether smaller blocks may beat the 32×32 one of `mode` and of cost `cost`: on every other
    /// 4×4 block of G, a few other modes save a part of the cost.
    fn has_shapes(&self, x: usize, y: usize, cost: u32, mode: u8) -> bool {
        if cost < 100 * BIT {
            return false;
        }
        let steps = self.steps(0, x, y, mode)[0];
        let (mut total, mut saved) = (0, 0);
        let (mut refs, mut source) = (Refs::EMPTY, [[[0; 4]; 4]; 2]);
        for i in 0..32 {
            let (by, bx) = (i / 4 * 4, (i % 4 * 2 + i / 4 % 2) * 4);
            let now = steps[by..by + 4]
                .iter()
                .map(|r| r[bx..bx + 4].iter().map(|v| v.unsigned_abs()).sum::<u16>())
                .sum();
            let now = self.cost_of(now);
            total += now;
            self.refs(0, x + bx, y + by, 4, &mut refs);
            self.source::<4>(0, x + bx, y + by, &mut source);
            let least = [0, 2, 18, 34]
                .map(|mode| {
                    let mut r = [[0; 4]; 4];
                    self.predict(0, &refs, mode, &mut r);
                    let source = &source[usize::from(mode == 2)];
                    for (p, s) in r.as_flattened_mut().iter_mut().zip(source.as_flattened()) {
                        *p = p.abs_diff(*s as u16);
                    }
                    self.cost_of(r.as_flattened().iter().sum())
                })
                .into_iter()
                .fold(u32::MAX, u32::min);
            saved += now.saturating_sub(least + 3 * BIT);
        }
        saved * 25 > total
    }

    /// The samples of a block, and the same transposed for the modes predicted that way.
    #[inline(always)]
    fn source<const N: usize>(&self, c: usize, x: usize, y: usize, out: &mut [[[i16; N]; N]; 2]) {
        let p = &self.src[c];
        for j in 0..N {
            let row = &p.samples[p.at(x, y + j)..][..N];
            for i in 0..N {
                out[0][j][i] = row[i] as i16;
                out[1][i][j] = row[i] as i16;
            }
        }
    }

    /// Decides the four quarters of a block; returns their cost.
    fn split(&self, x: usize, y: usize, log2: u8, modes: &mut Modes, units: &mut Vec<Unit>) -> u32 {
        let half = 1 << (log2 - 1);
        let mut cost = 0;
        for (x, y) in [(x, y), (x + half, y), (x, y + half), (x + half, y + half)] {
            cost += if log2 == 5 {
                self.block::<16>(x, y, modes, units)
            } else {
                self.block::<8>(x, y, modes, units)
            };
        }
        cost
    }

    /// Decides a block of 16×16 or 8×8 samples, whole or split; returns its cost.
    fn block<const N: usize>(
        &self,
        x: usize,
        y: usize,
        modes: &mut Modes,
        units: &mut Vec<Unit>,
    ) -> u32 {
        let log2 = N.trailing_zeros() as u8;
        let (whole, choice) = self.small::<N>(x, y, modes);
        let first = units.len();
        let mut unit = Unit {
            x,
            y,
            log2,
            four: false,
            split: false,
            blocks: [choice; 4],
            skips: [false; 4],
            gains: [0; 3],
        };
        if whole > 12 * BIT {
            let split = if log2 > 3 {
                self.split(x, y, log2, modes, units)
            } else {
                let mut blocks = [choice; 4];
                let mut cost = 0;
                for (k, block) in blocks.iter_mut().enumerate() {
                    let (x, y) = (x + (k & 1) * 4, y + (k >> 1) * 4);
                    let (bits, choice) = self.small::<4>(x, y, modes);
                    cost += bits;
                    *block = choice;
                    modes.set(x, y, 4, choice.mode);
                }
                units.push(Unit {
                    four: true,
                    split: false,
                    blocks,
                    ..unit
                });
                cost
            };
            if split < whole {
                return split;
            }
        }
        units.truncate(first);
        unit.blocks = [choice; 4];
        units.push(unit);
        modes.set(x, y, N, choice.mode);
        whole
    }

    /// The best mode of [`SMALL_MODES`] for a block of `N`×`N` samples, and its cost.
    fn small<const N: usize>(&self, x: usize, y: usize, modes: &Modes) -> (u32, Choice) {
        let components = self.src.len();
        let likely = modes.likely(x, y);
        let mut refs = [Refs::EMPTY; 3];
        let mut smoothed = [Refs::EMPTY; 3];
        let mut source = [[[[0i16; N]; N]; 2]; 3];
        for c in 0..components {
            self.refs(c, x, y, N, &mut refs[c]);
            self.smooth::<N>(c, &refs[c], &mut smoothed[c]);
            self.source(c, x, y, &mut source[c]);
        }
        let residual = |c: usize, mode: u8| {
            let refs = if smooths(mode, N) {
                &smoothed[c]
            } else {
                &refs[c]
            };
            let mut pred = [[0; N]; N];
            self.predict(c, refs, mode, &mut pred);
            let mut out = source[c][usize::from((2..18).contains(&mode))];
            for (r, &p) in out.as_flattened_mut().iter_mut().zip(pred.as_flattened()) {
                *r -= p as i16;
            }
            out
        };
        let less = |r: &[[i16; N]; N], luma: &[[i16; N]; N], shift: u32| {
            let mut r = *r;
            for (r, l) in r.as_flattened_mut().iter_mut().zip(luma.as_flattened()) {
                *r -= l >> shift;
            }
            self.cost_small(&r)
        };
        // The best modes for G, then the best of them with B and R that follow G in full.
        let mut few = [(u32::MAX, 0); 4];
        let tried = if self.rdpcm {
            self.search.modes[usize::from(N < 16)]
        } else {
            SMALL_MODES.len()
        };
        for &mode in &SMALL_MODES[..tried] {
            let bits = match likely.iter().position(|&m| m == mode) {
                Some(0) => 2 * BIT,
                Some(_) => 3 * BIT,
                None => 6 * BIT,
            };
            let cost = self.cost_small(&residual(0, mode)) + bits;
            if cost < few[3].0 {
                few[3] = (cost, mode);
                for i in (0..3).rev() {
                    if cost < few[i].0 {
                        few.swap(i, i + 1);
                    }
                }
            }
            if cost < 2 * BIT + bits {
                break;
            }
        }
        let mut best = (u32::MAX, 0, [0; 2]);
        for &(luma_cost, mode) in &few[..self.search.full] {
            if luma_cost >= best.0 {
                break;
            }
            let luma = residual(0, mode);
            let mut full = [0; 2];
            for (c, full) in (1..components).zip(&mut full) {
                *full = less(&residual(c, mode), &luma, 0);
            }
            let cost = luma_cost + full[0] + full[1];
            if cost < best.0 {
                best = (cost, mode, full);
            }
        }
        let (mut cost, mode, full) = best;
        let mut scales = [0; 2];
        // Too cheap to gain from another scale.
        if full[0] + full[1] > 8 * BIT {
            let luma = residual(0, mode);
            for c in 1..components {
                let chroma = residual(c, mode);
                let least = (full[c - 1] + 2 * BIT, 8)
                    .min((self.cost_small(&chroma), 0))
                    .min((less(&chroma, &luma, 1) + 2 * BIT, 4));
                cost = cost + least.0 - full[c - 1];
                scales[c - 1] = least.1;
            }
        } else {
            scales = [8; 2];
        }
        (cost, Choice { mode, scales })
    }

    #[inline(always)]
    fn smooth<const N: usize>(&self, c: usize, refs: &Refs, out: &mut Refs) {
        if N > 4 && !(N == 32 && c == 0 && refs.strong(self.bit_depth, out)) {
            refs.smooth(N, out);
        }
    }

    #[inline(always)]
    fn predict<const N: usize>(&self, c: usize, refs: &Refs, mode: u8, out: &mut [[u16; N]; N]) {
        // Implicit RDPCM turns the smoothing of the edges off.
        let edges = !self.rdpcm && c == 0 && N < 32;
        predict(refs, mode, edges, (1 << self.bit_depth) - 1, out);
    }

    /// Like [`cost32`](Self::cost32), for smaller blocks.
    #[inline(always)]
    fn cost_small<const N: usize>(&self, r: &[[i16; N]; N]) -> u32 {
        let mut cost = 0;
        for rows in r.chunks_exact(4) {
            for i in (0..N).step_by(4) {
                let sum = rows
                    .iter()
                    .map(|row| row[i..i + 4].iter().map(|v| v.unsigned_abs()).sum::<u16>())
                    .sum();
                cost += self.cost_of(sum);
            }
        }
        cost
    }

    /// The reference samples of a block.
    #[inline(always)]
    fn refs(&self, c: usize, x: usize, y: usize, n: usize, refs: &mut Refs) {
        let p = &self.src[c];
        let around = Around::new(x, y, n, self.width);
        refs.read(&p.samples, p.width, p.at(x, y), n, around, self.bit_depth);
    }

    /// Whether the horizontal or vertical mode leaves no residual in a 32×32 block, as in the flat
    /// areas of screenshots.
    fn is_exact(&self, x: usize, y: usize, mode: u8) -> bool {
        self.src.iter().all(|p| {
            let at = p.at(x, y);
            if mode == HORIZONTAL {
                // Each row repeats the sample to its left.
                x > 0
                    && (0..CTB).all(|j| {
                        let row = &p.samples[at + j * p.width - 1..][..=CTB];
                        row[1..] == row[..CTB]
                    })
            } else {
                let mut rows = p.samples[at..].chunks(p.width).take(CTB);
                y > 0 && {
                    let above = &p.samples[at - p.width..][..CTB];
                    rows.all(|row| &row[..CTB] == above)
                }
            }
        })
    }

    /// The better of the horizontal and vertical modes for a 32×32 block, and its cost.
    fn gradients(&self, x: usize, y: usize) -> (u32, Choice) {
        for mode in [HORIZONTAL, VERTICAL] {
            if self.is_exact(x, y, mode) {
                let cost = 64 * self.src.len() as u32 * self.cost_of(0);
                return (
                    cost,
                    Choice {
                        mode,
                        scales: [0; 2],
                    },
                );
            }
        }
        let less = |mut a: [[i16; CTB]; CTB], b: &[[i16; CTB]; CTB]| {
            for (a, b) in a.as_flattened_mut().iter_mut().zip(b.as_flattened()) {
                *a -= b;
            }
            self.cost32(&a)
        };
        // B and R usually follow G in full: the direction is chosen with that scale.
        let [horizontal, vertical] = [HORIZONTAL, VERTICAL].map(|mode| {
            let [luma, half] = self.steps(0, x, y, mode);
            let mut full = [0; 2];
            for (c, full) in (1..self.src.len()).zip(&mut full) {
                *full = less(self.steps(c, x, y, mode)[0], &luma);
            }
            let cost = self.cost32(&luma);
            (cost + full[0] + full[1], cost, full, mode, luma, half)
        });
        let best = if horizontal.0 <= vertical.0 {
            &horizontal
        } else {
            &vertical
        };
        let &(_, mut cost, full, mode, _, ref half) = best;
        let mut scales = [0; 2];
        for c in 1..self.src.len() {
            let steps = self.steps(c, x, y, mode)[0];
            let least = (full[c - 1], 8)
                .min((self.cost32(&steps), 0))
                .min((less(steps, half), 4));
            cost += least.0;
            scales[c - 1] = least.1;
        }
        (cost, Choice { mode, scales })
    }

    /// Estimated cost of the residuals of a 32×32 block.
    fn cost32(&self, r: &[[i16; CTB]; CTB]) -> u32 {
        let mut cost = 0;
        for rows in r.chunks_exact(4) {
            let mut sums = [0u16; CTB];
            for row in rows {
                for (s, v) in sums.iter_mut().zip(row) {
                    *s += v.unsigned_abs();
                }
            }
            for s in sums.chunks_exact(4) {
                cost += self.cost_of(s[0] + s[1] + s[2] + s[3]);
            }
        }
        cost
    }

    #[inline(always)]
    fn cost_of(&self, sum: u16) -> u32 {
        // Four times the magnitudes take two more bits for each of the 16 samples.
        match self.costs.get(usize::from(sum)) {
            Some(&c) => u32::from(c),
            None => u32::from(self.costs[usize::from(sum >> 4)]) + 64 * BIT,
        }
    }

    /// The residuals of a 32×32 block with implicit RDPCM: the difference of each sample with the
    /// one to its left (above it for the vertical mode). Also the part of them that a scale of 4/8
    /// predicts, when they are those of G.
    #[inline(always)]
    fn steps(&self, c: usize, x: usize, y: usize, mode: u8) -> [[[i16; CTB]; CTB]; 2] {
        let p = &self.src[c];
        let s = &p.samples[..];
        let at = p.at(x, y);
        let mut steps = [[0i16; CTB]; CTB];
        let mut halves = [[0i16; CTB]; CTB];
        let first = 1 << (self.bit_depth - 1);
        if mode == HORIZONTAL {
            // Without samples to the left, the first one above stands for them.
            let edge = if y > 0 { s[at - p.width] } else { first };
            for (j, (out, half)) in steps.iter_mut().zip(&mut halves).enumerate() {
                let row = &s[at + j * p.width..][..CTB];
                let left = if x > 0 { s[at + j * p.width - 1] } else { edge };
                let mut before = [left; CTB];
                before[1..].copy_from_slice(&row[..CTB - 1]);
                for ((o, &a), &b) in out.iter_mut().zip(row).zip(&before) {
                    *o = a as i16 - b as i16;
                }
                for ((h, &a), &b) in half.iter_mut().zip(row).zip(&before) {
                    *h = ((a as i16 - left as i16) >> 1) - ((b as i16 - left as i16) >> 1);
                }
            }
        } else {
            let edge = [if x > 0 { s[at - 1] } else { first }; CTB];
            let top: &[u16] = if y > 0 {
                &s[at - p.width..][..CTB]
            } else {
                &edge
            };
            let mut before = top;
            for (j, (out, half)) in steps.iter_mut().zip(&mut halves).enumerate() {
                let row = &s[at + j * p.width..][..CTB];
                for ((o, &a), &b) in out.iter_mut().zip(row).zip(before) {
                    *o = a as i16 - b as i16;
                }
                for (((h, &a), &b), &t) in half.iter_mut().zip(row).zip(before).zip(top) {
                    *h = ((a as i16 - t as i16) >> 1) - ((b as i16 - t as i16) >> 1);
                }
                before = row;
            }
        }
        [steps, halves]
    }

    fn code_unit(&self, coder: &mut Coder, unit: &Unit, modes: &Modes, levels: &mut [Levels; 3]) {
        coder.bin(ctx::CU_TRANSQUANT_BYPASS_FLAG, true);
        if unit.log2 == 3 {
            coder.bin(ctx::PART_MODE, !unit.four);
        }
        let log2 = unit.log2 - u8::from(unit.four);
        let n = 1usize << log2;
        let blocks = &unit.blocks[..if unit.four { 4 } else { 1 }];
        let place = |k: usize| (unit.x + (k & 1) * n, unit.y + (k >> 1) * n);
        code_modes(coder, unit, modes);
        let components = self.src.len();
        if components == 3 {
            // The modes of B and R are those of G, as cross-component prediction needs.
            for _ in blocks {
                coder.bin(ctx::INTRA_CHROMA_PRED_MODE, false);
            }
        }
        // The levels of the four small blocks follow each other.
        let size = n * n / 16;
        let mut coded = [[false; 3]; 4];
        let exact = self.rdpcm && n == CTB && self.is_exact(unit.x, unit.y, blocks[0].mode);
        for (k, b) in blocks.iter().enumerate().filter(|_| !exact) {
            self.levels(place(k), n, *b, k * size, levels);
            for c in 0..components {
                let levels = levels[c][k * size..][..size].as_flattened();
                coded[k][c] = levels.iter().fold(0, |a, v| a | v) != 0;
            }
        }
        let any = [1, 2].map(|c| coded.iter().any(|k| k[c]));
        if components == 3 {
            any.iter().for_each(|&any| coder.bin(ctx::CBF_CHROMA, any));
        }
        for (k, b) in blocks.iter().enumerate() {
            if unit.four && components == 3 {
                for c in 1..3 {
                    if any[c - 1] {
                        coder.bin(ctx::CBF_CHROMA + 1, coded[k][c]);
                    }
                }
            }
            coder.bin(ctx::CBF_LUMA + usize::from(!unit.four), coded[k][0]);
            for c in 0..components {
                if c > 0 && coded[k][0] {
                    code_scale(coder, c - 1, b.scales[c - 1]);
                }
                if coded[k][c] {
                    let levels = &levels[c][k * size..][..size];
                    code_levels(coder, levels, log2, c == 0, scan_of(b.mode, log2));
                }
            }
        }
    }

    /// Writes the levels of the block of side `n` at `(x, y)` from the 4×4 block `at` of `out`.
    fn levels(
        &self,
        (x, y): (usize, usize),
        n: usize,
        choice: Choice,
        at: usize,
        out: &mut [Levels; 3],
    ) {
        match n {
            4 => self.small_levels::<4>((x, y), choice, at, out),
            8 => self.small_levels::<8>((x, y), choice, at, out),
            16 => self.small_levels::<16>((x, y), choice, at, out),
            _ if !self.rdpcm => self.small_levels::<32>((x, y), choice, at, out),
            _ => {
                let [luma, half] = self.steps(0, x, y, choice.mode);
                to_blocks(&luma, &mut out[0][at..]);
                for c in 1..self.src.len() {
                    let mut steps = self.steps(c, x, y, choice.mode)[0];
                    let base = match choice.scales[c - 1] {
                        0 => None,
                        4 => Some(&half),
                        _ => Some(&luma),
                    };
                    if let Some(base) = base {
                        for (s, b) in steps.as_flattened_mut().iter_mut().zip(base.as_flattened()) {
                            *s -= b;
                        }
                    }
                    to_blocks(&steps, &mut out[c][at..]);
                }
            }
        }
    }

    fn small_levels<const N: usize>(
        &self,
        (x, y): (usize, usize),
        choice: Choice,
        at: usize,
        out: &mut [Levels; 3],
    ) {
        let transposed = (2..18).contains(&choice.mode);
        let mut luma = [[0i16; N]; N];
        let (mut sharp, mut smoothed) = (Refs::EMPTY, Refs::EMPTY);
        for c in 0..self.src.len() {
            self.refs(c, x, y, N, &mut sharp);
            let refs = if smooths(choice.mode, N) {
                self.smooth::<N>(c, &sharp, &mut smoothed);
                &smoothed
            } else {
                &sharp
            };
            let mut pred = [[0u16; N]; N];
            self.predict(c, refs, choice.mode, &mut pred);
            let p = &self.src[c];
            let mut residual = [[0i16; N]; N];
            for (j, out) in residual.iter_mut().enumerate() {
                let row = &p.samples[p.at(x, y + j)..][..N];
                for (i, (o, &s)) in out.iter_mut().zip(row).enumerate() {
                    let predicted = if transposed { pred[i][j] } else { pred[j][i] };
                    *o = s as i16 - predicted as i16;
                }
            }
            if c == 0 {
                luma = residual;
            } else if choice.scales[c - 1] != 0 {
                let scale = i16::from(choice.scales[c - 1]);
                for (r, l) in residual
                    .as_flattened_mut()
                    .iter_mut()
                    .zip(luma.as_flattened())
                {
                    *r -= (scale * l) >> 3;
                }
            }
            to_blocks(&residual, &mut out[c][at..]);
        }
    }
}

/// The residual coding of the coder, compiled for the tools of lossless pictures.
#[inline(never)]
fn code_levels(coder: &mut Coder, levels: &[[i16; 16]], log2: u8, luma: bool, scan: ScanType) {
    coder.residual(levels, log2 - 2, luma, scan, TOOLS, false);
}

/// `cross_comp_pred()` (§7.3.8.12).
fn code_scale(coder: &mut Coder, c: usize, scale: i8) {
    let model = ctx::LOG2_RES_SCALE_ABS_PLUS1 + 4 * c;
    let log2_plus1 = (8 - scale.unsigned_abs().leading_zeros()) as usize;
    for i in 0..log2_plus1 {
        coder.bin(model + i, true);
    }
    if log2_plus1 < 4 {
        coder.bin(model + log2_plus1, false);
    }
    if scale != 0 {
        coder.bin(ctx::RES_SCALE_SIGN_FLAG + c, scale < 0);
    }
}
