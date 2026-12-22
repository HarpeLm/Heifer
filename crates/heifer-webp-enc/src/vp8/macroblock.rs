//! The choice of the modes and coefficients of each macroblock, row by row.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use heifer_webp_dec::vp8::predict::{chroma8, luma16};
use heifer_webp_dec::vp8::tables::{BlockMode, SubMode, ZIGZAG};
use heifer_webp_dec::vp8::transform::{idct_add, idct_dc_add, iwht};

use super::convert::{BLACK, Planes, WHITE, visible};
use super::modes::{MODE_COSTS, sub_candidates};
use super::quant::{Lanes, Quantized, Quantizer, Steps, dequantize, fdct, fwht, round, trellis};
use super::tokens::{CHROMA, TokenBuffer, TokenCosts, Y_AFTER_Y2, Y_WITH_DC, Y2};
use super::whole::{Neighbours, to_lanes};

/// How hard the modes are searched.
#[derive(Debug, Clone, Copy)]
pub struct Effort {
    /// Candidates of each kind that are fully quantized and costed.
    pub luma: usize,
    pub sub: usize,
    /// Tries the ten 4×4 modes instead of the first eight.
    pub all_sub_modes: bool,
    pub chroma: usize,
    /// Weighs the error of each level against its bits.
    pub trellis: bool,
    pub quantizers: Quantizers,
}

/// Segments whose quantizer is tried on a macroblock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantizers {
    Planned,
    /// The second one too, when the plan nearly chose it.
    Close,
    /// The planned one and the second one.
    Two,
}

/// Segments of a macroblock from the adaptive quantization.
#[derive(Debug, Clone, Copy, Default)]
pub struct Planned {
    pub segment: u8,
    /// The next best one.
    pub second: u8,
    /// It is nearly as good.
    pub close: bool,
}

/// Everything the decisions depend on, besides the neighbours. It does not change during a pass:
/// that is what makes the output independent of the number of threads.
pub struct Pass<'a> {
    pub source: &'a Planes,
    /// Quantizer of each segment, and bits its number costs in the segment map.
    pub quantizers: [Quantizer; 4],
    pub segment_bits: [f32; 4],
    pub segment_map: &'a [Planned],
    /// Cost of a bit in each macroblock, in squared error of the luma coefficients (four times
    /// that of the pixels).
    pub lambda_map: &'a [f32],
    pub costs: &'a TokenCosts,
    /// Weight of the chroma error against that of luma.
    pub chroma_weight: f32,
    pub effort: Effort,
    /// Weight of the bits of 4×4 modes, over one to have fewer of them.
    pub mode_weight: f32,
    /// Only predicts whole macroblocks from their mean, and writes no skip flag: under 3.5 bits a
    /// macroblock.
    pub single_mode: bool,
}

impl Pass<'_> {
    /// Leaves the first mode only, the mean, when there must be a single one.
    fn restrict(&self, scores: &mut [f32; 4]) {
        if self.single_mode {
            scores[1..].fill(f32::INFINITY);
        }
    }
}

/// The modes of a macroblock, for the first partition.
#[derive(Clone, Copy, Default)]
pub struct MbInfo {
    pub luma: Luma,
    pub chroma: BlockMode,
    /// No coefficient at all. The tokens then say nothing of it, but with a single mode.
    pub skip: bool,
    pub segment: u8,
}

#[derive(Clone, Copy)]
pub enum Luma {
    Whole(BlockMode),
    Split([SubMode; 16]),
}

impl Default for Luma {
    fn default() -> Self {
        Self::Whole(BlockMode::Dc)
    }
}

/// What a row of macroblocks leaves to the one below: 16 luma and 8 + 8 chroma pixels, then the
/// contexts, for each macroblock.
struct Border([AtomicU64; 5]);

/// Contexts below or right of a macroblock: 4×4 modes and whether blocks have coefficients.
#[derive(Clone, Copy, Default)]
struct Contexts {
    modes: [u8; 4],
    luma: [bool; 4],
    chroma: [[bool; 2]; 2],
    y2: bool,
}

impl Contexts {
    fn pack(&self) -> u64 {
        let mut v = u64::from(self.y2);
        for &c in self.chroma.as_flattened().iter().chain(&self.luma) {
            v = v << 1 | u64::from(c);
        }
        for m in self.modes {
            v = v << 4 | u64::from(m);
        }
        v
    }

    fn unpack(v: u64) -> Self {
        let bit = |i: u32| v >> i & 1 != 0;
        Self {
            modes: std::array::from_fn(|i| (v >> (12 - 4 * i) & 15) as u8),
            luma: std::array::from_fn(|i| bit(19 - i as u32)),
            chroma: [[bit(23), bit(22)], [bit(21), bit(20)]],
            y2: bit(24),
        }
    }
}

/// Progress of the rows of one pass, and the pixels and contexts they pass down.
pub struct Wavefront {
    first_row: usize,
    borders: Vec<Border>,
    done: Vec<AtomicUsize>,
}

impl Wavefront {
    pub fn new(mb_w: usize, mb_h: usize) -> Self {
        let line = [0x7F7F_7F7F_7F7F_7F7F; 4];
        Self {
            first_row: 0,
            borders: (0..mb_w)
                .map(|_| {
                    Border(
                        [
                            line[0],
                            line[1],
                            line[2],
                            line[3],
                            Contexts::default().pack(),
                        ]
                        .map(AtomicU64::new),
                    )
                })
                .collect(),
            done: (0..mb_h).map(|_| AtomicUsize::new(0)).collect(),
        }
    }

    /// For a row coded on its own: the source stands for the reconstruction above it.
    pub fn below_source(source: &Planes, mb_y: usize) -> Self {
        let mut out = Self::new(source.mb_w, 1);
        out.first_row = mb_y;
        if mb_y > 0 {
            let line = |plane: &[u8], size: usize, word: usize| {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(
                    &plane[(mb_y * size - 1) * source.mb_w * size + word * 8..][..8],
                );
                AtomicU64::new(u64::from_le_bytes(bytes))
            };
            for (mb_x, border) in out.borders.iter_mut().enumerate() {
                border.0[0] = line(&source.y, 16, 2 * mb_x);
                border.0[1] = line(&source.y, 16, 2 * mb_x + 1);
                border.0[2] = line(&source.uv[0], 8, mb_x);
                border.0[3] = line(&source.uv[1], 8, mb_x);
            }
        }
        out
    }

    /// Waits until the row above `mb_y` has finished `count` macroblocks.
    fn wait(&self, mb_y: usize, count: usize) {
        if mb_y == self.first_row {
            return;
        }
        let above = mb_y - self.first_row - 1;
        let mut spins = 0;
        while self.done[above].load(Ordering::Acquire) < count {
            spins += 1;
            if spins < 200 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// Unblocks the rows below when this one ends, even by a panic, which then reaches the caller
/// instead of leaving the other threads waiting.
struct RowGuard<'a>(&'a AtomicUsize);

impl Drop for RowGuard<'_> {
    fn drop(&mut self) {
        self.0.store(usize::MAX, Ordering::Release);
    }
}

/// Stride of the buffers a macroblock is predicted in: a row above, a column left, and the
/// 4 pixels above and to the right of luma.
const STRIDE: usize = 32;
/// Position of the first pixel in them.
const ORIGIN: usize = STRIDE + 8;
type Luma16 = [u8; STRIDE * 17];
type Chroma8 = [u8; STRIDE * 9];

/// The rows of the reconstruction and the tokens a macroblock row writes.
pub struct RowOutput<'a> {
    pub y: &'a mut [u8],
    pub uv: [&'a mut [u8]; 2],
    pub infos: &'a mut [MbInfo],
    pub tokens: &'a mut TokenBuffer,
}

struct WholeLuma {
    mode: BlockMode,
    y2: Quantized,
    blocks: [Quantized; 16],
    cost: f32,
}

/// Coefficients of the 16 blocks and of their DC, and estimated cost, of each 16×16 mode.
struct WholeCandidates {
    coeffs: [(Lanes<16>, [i16; 16]); 4],
    scores: [f32; 4],
}

/// The cost of 16×16 modes is 1.3 to 2.2 times the estimate, 1.6 most often: 4×4 modes over the
/// first factor are dropped, and those under the second are chosen at once.
const SPLIT_ABOVE: f32 = 2.0;
const SPLIT_BELOW: f32 = 1.4;

enum LumaChoice {
    Whole(WholeLuma),
    Split(SplitLuma),
}

struct Choice {
    luma: LumaChoice,
    /// The reconstruction, for 4×4 modes only.
    split_buf: Luma16,
    chroma: ChromaChoice,
    /// Squared error of the luma coefficients plus `lambda` times the bits.
    cost: f32,
}

impl Choice {
    /// Of a macroblock nobody sees: as few bits as possible.
    fn hidden(y_buf: &Luma16) -> Self {
        Self {
            luma: LumaChoice::Whole(WholeLuma {
                mode: BlockMode::Dc,
                y2: Quantized::default(),
                blocks: [Quantized::default(); 16],
                cost: 0.0,
            }),
            split_buf: *y_buf,
            chroma: ChromaChoice {
                mode: BlockMode::Dc,
                blocks: [Quantized::default(); 8],
                cost: 0.0,
            },
            cost: 0.0,
        }
    }
}

struct SplitLuma {
    cost: f32,
    modes: [SubMode; 16],
    blocks: [Quantized; 16],
}

struct ChromaChoice {
    mode: BlockMode,
    blocks: [Quantized; 8],
    cost: f32,
}

/// Macroblock being coded.
#[derive(Clone, Copy)]
struct Block<'a> {
    pass: &'a Pass<'a>,
    quantizer: &'a Quantizer,
    /// Cost of a bit, in squared error of the luma coefficients (four times that of the pixels).
    lambda: f32,
    /// The same for chroma, against that of luma.
    chroma_lambda: f32,
    luma: [u8; 256],
    /// Some of the luma is black or white: see [`visible`].
    extremes: bool,
    chroma: [[u8; 64]; 2],
    has_above: bool,
    has_left: bool,
    above: Contexts,
    left: Contexts,
}

/// Levels over black of what is almost black, as the dim ends of a glow.
const ALMOST: u8 = 6;
/// Cost of a bit there, against that of other macroblocks: an error of one or two levels shows, and
/// prediction spreads it over all the black that follows.
const DARK_LAMBDA: f32 = 0.35;

/// Levels between the chroma samples of a macroblock in a flat area or a slow gradient.
const FLAT_CHROMA: u8 = 3;
/// Cost of a bit for chroma there: prediction spreads a wrong tint over all that follows.
const FLAT_CHROMA_LAMBDA: f32 = 0.35;

/// Encodes row `mb_y`.
pub fn encode_row(pass: &Pass<'_>, wavefront: &Wavefront, mb_y: usize, mut out: RowOutput<'_>) {
    let done = &wavefront.done[mb_y - wavefront.first_row];
    let guard = RowGuard(done);
    let source = pass.source;
    let mb_w = source.mb_w;
    let width = mb_w * 16;
    let mut y_buf: Luma16 = [129; STRIDE * 17];
    let mut uv_buf: [Chroma8; 2] = [[129; STRIDE * 9]; 2];
    let mut left = Contexts::default();
    if mb_y == 0 {
        y_buf[..STRIDE].fill(127);
        uv_buf[0][..STRIDE].fill(127);
        uv_buf[1][..STRIDE].fill(127);
    }
    for mb_x in 0..mb_w {
        wavefront.wait(mb_y, (mb_x + 2).min(mb_w));
        let load = |x: usize, i: usize| wavefront.borders[x].0[i].load(Ordering::Relaxed);
        y_buf[ORIGIN - STRIDE..][..8].copy_from_slice(&load(mb_x, 0).to_le_bytes());
        y_buf[ORIGIN - STRIDE + 8..][..8].copy_from_slice(&load(mb_x, 1).to_le_bytes());
        for (c, buf) in uv_buf.iter_mut().enumerate() {
            buf[ORIGIN - STRIDE..][..8].copy_from_slice(&load(mb_x, 2 + c).to_le_bytes());
        }
        let right: [u8; 4] = if mb_x + 1 < mb_w {
            let next = load(mb_x + 1, 0).to_le_bytes();
            [next[0], next[1], next[2], next[3]]
        } else {
            // The last pixel above, repeated.
            [y_buf[ORIGIN - STRIDE + 15]; 4]
        };
        // The lower rows of 4×4 blocks also take them from above the macroblock (§12.3).
        for row in 0..4 {
            y_buf[ORIGIN - STRIDE + 16 + row * 4 * STRIDE..][..4].copy_from_slice(&right);
        }

        let mb = mb_y * mb_w + mb_x;
        let planned = pass.segment_map[mb];
        let mut block = Block {
            pass,
            quantizer: &pass.quantizers[usize::from(planned.segment & 3)],
            lambda: pass.lambda_map[mb],
            chroma_lambda: 1.0,
            luma: [0; 256],
            extremes: false,
            chroma: [[0; 64]; 2],
            has_above: mb_y > 0,
            has_left: mb_x > 0,
            above: Contexts::unpack(load(mb_x, 4)),
            left,
        };
        for (i, row) in block.luma.chunks_exact_mut(16).enumerate() {
            row.copy_from_slice(&source.y[(mb_y * 16 + i) * width + mb_x * 16..][..16]);
        }
        let extreme = |v: &u8| u8::from(*v <= BLACK) | u8::from(*v >= WHITE);
        block.extremes = block.luma.iter().map(extreme).fold(0, |a, b| a | b) != 0;
        let most = block.luma.iter().fold(0, |a, &b| b.max(a));
        let dark = most <= BLACK + ALMOST;
        if dark && block.luma.iter().any(|v| *v != most) {
            block.lambda *= DARK_LAMBDA;
        }
        for (plane, from) in block.chroma.iter_mut().zip(&source.uv) {
            for (i, row) in plane.chunks_exact_mut(8).enumerate() {
                row.copy_from_slice(&from[(mb_y * 8 + i) * width / 2 + mb_x * 8..][..8]);
            }
        }
        let range = |plane: &[u8; 64]| {
            let ends = |(low, high): (u8, u8), &v: &u8| (low.min(v), high.max(v));
            let (low, high) = plane.iter().fold((u8::MAX, 0), ends);
            high - low
        };
        if !dark && block.chroma.iter().all(|plane| range(plane) <= FLAT_CHROMA) {
            block.chroma_lambda = FLAT_CHROMA_LAMBDA;
        }

        let hidden = source.coverage[mb] == 0.0;
        let mut choice = if hidden {
            Choice::hidden(&y_buf)
        } else {
            block.decide(&y_buf, &uv_buf)
        };
        let mut segment = planned.segment;
        let try_second = match pass.effort.quantizers {
            Quantizers::Planned => false,
            Quantizers::Close => planned.close,
            Quantizers::Two => true,
        };
        if !hidden && try_second && planned.second != segment {
            let bits = |s: u8| block.lambda * pass.segment_bits[usize::from(s & 3)];
            let quantizer = &pass.quantizers[usize::from(planned.second & 3)];
            let other = Block { quantizer, ..block };
            let tried = other.decide(&y_buf, &uv_buf);
            if tried.cost + bits(planned.second) < choice.cost + bits(segment) {
                (choice, segment) = (tried, planned.second);
                block = other;
            }
        }
        let (info, below) = block.commit(choice, &mut y_buf, &mut uv_buf, out.tokens, &mut left);
        out.infos[mb_x] = MbInfo { segment, ..info };

        // Reconstruction, the border for the row below, and the left column of the next one.
        for i in 0..16 {
            out.y[i * width + mb_x * 16..][..16]
                .copy_from_slice(&y_buf[ORIGIN + i * STRIDE..][..16]);
        }
        for (plane, buf) in out.uv.iter_mut().zip(&uv_buf) {
            for i in 0..8 {
                plane[i * width / 2 + mb_x * 8..][..8]
                    .copy_from_slice(&buf[ORIGIN + i * STRIDE..][..8]);
            }
        }
        let word = |buf: &[u8], at: usize| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&buf[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let last_y = ORIGIN + 15 * STRIDE;
        let last_uv = ORIGIN + 7 * STRIDE;
        let values = [
            word(&y_buf, last_y),
            word(&y_buf, last_y + 8),
            word(&uv_buf[0], last_uv),
            word(&uv_buf[1], last_uv),
            below.pack(),
        ];
        for (slot, value) in wavefront.borders[mb_x].0.iter().zip(values) {
            slot.store(value, Ordering::Relaxed);
        }
        for i in 0..17 {
            y_buf[i * STRIDE + 7] = y_buf[i * STRIDE + 23];
        }
        for buf in &mut uv_buf {
            for i in 0..9 {
                buf[i * STRIDE + 7] = buf[i * STRIDE + 15];
            }
        }
        done.store(mb_x + 1, Ordering::Release);
    }
    drop(guard);
}

/// Quick estimate of what a block costs: a coefficient is either dropped, or coded for bits that
/// grow with its position and its level. In 1/256 of a squared AC step.
#[derive(Clone, Copy)]
struct Estimator {
    /// Turns coefficients into 16ths of a step, times 4096.
    scale: [i16; 2],
    /// Cost of coding a coefficient of zero, by diagonal.
    fixed: [i16; 7],
    /// Cost of each step, over 16.
    slope: i16,
    /// Squared error the estimates count in.
    unit: f32,
}

/// Bits of a coefficient for each diagonal before its own, and for each step of its value.
const POSITION_BITS: f32 = 0.6;
const STEP_BITS: f32 = 2.2;

impl Estimator {
    fn new(steps: &Steps, lambda: f32) -> Self {
        let unit = steps.step_f[1] * steps.step_f[1] / 256.0;
        let bit = lambda / unit;
        Self {
            scale: steps.step.map(|s| (16 * 4096 / s.max(4)) as i16),
            // The error left by rounding is a twelfth of a squared step.
            fixed: std::array::from_fn(|d| {
                (21.0 + bit * POSITION_BITS * d as f32).min(1000.0) as i16
            }),
            slope: (bit * STEP_BITS).min(31.0) as i16,
            unit,
        }
    }

    #[inline(always)]
    fn estimate<const N: usize>(&self, coeffs: &Lanes<N>, from: usize) -> [f32; N] {
        let mut sum = [0i16; N];
        for (k, row) in coeffs.iter().enumerate().skip(from) {
            let scale = i32::from(self.scale[usize::from(k > 0)]);
            let fixed = self.fixed[(k / 4 + k % 4).min(6)];
            for (sum, &c) in sum.iter_mut().zip(row) {
                let v = ((i32::from(c.abs()) * scale) >> 12) as i16;
                let near = v.min(16);
                let cost = (near * near).min(fixed + ((v.min(1000) * self.slope) >> 4));
                *sum = sum.saturating_add(cost);
            }
        }
        sum.map(|s| f32::from(s) * self.unit)
    }
}

/// A candidate estimated this many times over the best one is not worth costing.
const HOPELESS: f32 = 1.3;

/// Calls `f` with the lowest `scores`, at most `count` of them, lowest first.
#[inline]
fn best_of<const M: usize>(scores: [f32; M], count: usize, mut f: impl FnMut(usize)) {
    let mut left = scores;
    let mut limit = f32::INFINITY;
    for _ in 0..count.min(M) {
        let mut best = 0;
        for (i, &s) in left.iter().enumerate() {
            if s < left[best] {
                best = i;
            }
        }
        if left[best] >= limit {
            return;
        }
        limit = limit.min(left[best] * HOPELESS);
        left[best] = f32::INFINITY;
        f(best);
    }
}

/// The coefficients of block `n` by zigzag position.
#[inline(always)]
fn lane<const N: usize>(coeffs: &Lanes<N>, n: usize) -> impl Fn(usize) -> i16 {
    move |k| coeffs[usize::from(ZIGZAG[k & 15] & 15)][n]
}

impl Block<'_> {
    /// Chooses the modes and coefficients. The buffers hold the neighbours.
    fn decide(&self, y_buf: &Luma16, uv_buf: &[Chroma8; 2]) -> Choice {
        let candidates = self.whole_candidates(y_buf);
        let estimate = candidates.scores.iter().fold(f32::MAX, |a, &b| a.min(b));
        let mut split_buf = *y_buf;
        let (above, below) = if self.pass.effort.trellis {
            (SPLIT_ABOVE, SPLIT_BELOW)
        } else {
            // Both costs are estimates.
            (1.0, 1.0)
        };
        let limit = estimate * above;
        let split = if self.pass.effort.all_sub_modes {
            self.choose_split::<16>(&mut split_buf, limit)
        } else {
            self.choose_split::<8>(&mut split_buf, limit)
        };
        // The 16×16 modes are only costed when the 4×4 ones have not clearly won.
        let luma = match split {
            Some(split) if split.cost < estimate * below => LumaChoice::Split(split),
            split => {
                let whole = self.choose_whole(&candidates);
                match split {
                    Some(split) if split.cost < whole.cost => LumaChoice::Split(split),
                    _ => LumaChoice::Whole(whole),
                }
            }
        };
        let luma_cost = match &luma {
            LumaChoice::Whole(whole) => whole.cost,
            LumaChoice::Split(split) => split.cost,
        };
        let chroma = self.choose_chroma(uv_buf);
        Choice {
            luma,
            split_buf,
            cost: luma_cost + chroma.cost * self.pass.chroma_weight,
            chroma,
        }
    }

    /// Records the tokens of `choice` and reconstructs it in the buffers. Returns the contexts of
    /// the macroblock below, and updates those of the next one.
    fn commit(
        &self,
        choice: Choice,
        y_buf: &mut Luma16,
        uv_buf: &mut [Chroma8; 2],
        tokens: &mut TokenBuffer,
        left: &mut Contexts,
    ) -> (MbInfo, Contexts) {
        let chroma = choice.chroma;
        let mut below = self.above;
        let mut skip = chroma.blocks.iter().all(|b| !b.nonzero);
        let coded = |skip: bool| !skip || self.pass.single_mode;
        let luma = match choice.luma {
            LumaChoice::Split(split) => {
                *y_buf = choice.split_buf;
                skip &= split.blocks.iter().all(|b| !b.nonzero);
                if coded(skip) {
                    for (n, block) in split.blocks.iter().enumerate() {
                        let (x, y) = (n % 4, n / 4);
                        let ctx = usize::from(below.luma[x]) + usize::from(left.luma[y]);
                        tokens.block(Y_WITH_DC, ctx, 0, &block.levels);
                        below.luma[x] = block.nonzero;
                        left.luma[y] = block.nonzero;
                    }
                }
                for i in 0..4 {
                    below.modes[i] = split.modes[12 + i] as u8;
                    left.modes[i] = split.modes[4 * i + 3] as u8;
                }
                Luma::Split(split.modes)
            }
            LumaChoice::Whole(whole) => {
                self.reconstruct_whole(y_buf, &whole);
                skip &= !whole.y2.nonzero && whole.blocks.iter().all(|b| !b.nonzero);
                if coded(skip) {
                    let ctx = usize::from(below.y2) + usize::from(left.y2);
                    tokens.block(Y2, ctx, 0, &whole.y2.levels);
                    for (n, block) in whole.blocks.iter().enumerate() {
                        let (x, y) = (n % 4, n / 4);
                        let ctx = usize::from(below.luma[x]) + usize::from(left.luma[y]);
                        tokens.block(Y_AFTER_Y2, ctx, 1, &block.levels);
                        below.luma[x] = block.nonzero;
                        left.luma[y] = block.nonzero;
                    }
                }
                // Untouched by macroblocks with 4×4 modes, which have no such block.
                below.y2 = whole.y2.nonzero;
                left.y2 = whole.y2.nonzero;
                let mode = whole.mode.as_sub_mode() as u8;
                below.modes = [mode; 4];
                left.modes = [mode; 4];
                Luma::Whole(whole.mode)
            }
        };

        self.reconstruct_chroma(uv_buf, &chroma);
        if !coded(skip) {
            below.luma = [false; 4];
            left.luma = [false; 4];
            below.chroma = [[false; 2]; 2];
            left.chroma = [[false; 2]; 2];
        } else {
            for (n, block) in chroma.blocks.iter().enumerate() {
                let (c, x, y) = (n / 4, n % 2, n / 2 % 2);
                let ctx = usize::from(below.chroma[c][x]) + usize::from(left.chroma[c][y]);
                tokens.block(CHROMA, ctx, 0, &block.levels);
                below.chroma[c][x] = block.nonzero;
                left.chroma[c][y] = block.nonzero;
            }
        }
        let info = MbInfo {
            luma,
            chroma: chroma.mode,
            skip,
            segment: 0,
        };
        (info, below)
    }

    /// Coefficients and estimated cost of every 16×16 mode. `buf` holds the neighbours.
    fn whole_candidates(&self, buf: &Luma16) -> WholeCandidates {
        let quantizer = self.quantizer;
        let mut out = WholeCandidates {
            coeffs: [([[0; 16]; 16], [0; 16]); 4],
            scores: [0.0; 4],
        };
        let y1 = Estimator::new(&quantizer.y1, self.lambda);
        let y2_dc = Estimator::new(&quantizer.y2, self.lambda * 4.0);
        let source = to_lanes(&[&self.luma]);
        let neighbours =
            Neighbours::new(&[&buf[..]], ORIGIN, STRIDE, self.has_above, self.has_left);
        for (m, mode) in BlockMode::ALL.into_iter().enumerate() {
            let (coeffs, y2) = &mut out.coeffs[m];
            *coeffs = neighbours.residual(&source, mode);
            if self.extremes {
                let source = source.as_flattened();
                for (c, &src) in coeffs.as_flattened_mut().iter_mut().zip(source) {
                    *c = visible(src, *c);
                }
            }
            fdct(coeffs);
            *y2 = fwht(&coeffs[0]);
            let ac: f32 = y1.estimate(coeffs, 1).iter().sum();
            let dc = y2_dc.estimate(&y2.map(|v| [v]), 0)[0];
            out.scores[m] = ac + dc * 0.25 + self.lambda * MODE_COSTS.luma[m];
        }
        self.pass.restrict(&mut out.scores);
        out
    }

    /// Best 16×16 mode.
    fn choose_whole(&self, candidates: &WholeCandidates) -> WholeLuma {
        let quantizer = self.quantizer;
        let mut best: Option<WholeLuma> = None;
        best_of(candidates.scores, self.pass.effort.luma, |m| {
            let (coeffs, y2) = &candidates.coeffs[m];
            if !self.pass.effort.trellis {
                best = Some(WholeLuma {
                    mode: BlockMode::ALL[m],
                    y2: round(|k| y2[usize::from(ZIGZAG[k & 15])], 0, &quantizer.y2, 0.0),
                    blocks: std::array::from_fn(|n| round(lane(coeffs, n), 1, &quantizer.y1, 0.0)),
                    cost: candidates.scores[m],
                });
                return;
            }
            // The error of these coefficients is four times smaller once spread over the blocks.
            let y2 = trellis(
                |k| y2[usize::from(ZIGZAG[k & 15])],
                0,
                usize::from(self.above.y2) + usize::from(self.left.y2),
                &quantizer.y2,
                &self.pass.costs.0[Y2],
                self.lambda * 4.0,
            );
            let mut cost = y2.cost * 0.25 + self.lambda * MODE_COSTS.luma[m];
            let (mut above, mut left) = (self.above.luma, self.left.luma);
            let mut blocks = [Quantized::default(); 16];
            for (n, block) in blocks.iter_mut().enumerate() {
                let (x, y) = (n % 4, n / 4);
                *block = trellis(
                    lane(coeffs, n),
                    1,
                    usize::from(above[x]) + usize::from(left[y]),
                    &quantizer.y1,
                    &self.pass.costs.0[Y_AFTER_Y2],
                    self.lambda,
                );
                above[x] = block.nonzero;
                left[y] = block.nonzero;
                cost += block.cost;
            }
            if best.as_ref().is_none_or(|b| cost < b.cost) {
                best = Some(WholeLuma {
                    mode: BlockMode::ALL[m],
                    y2,
                    blocks,
                    cost,
                });
            }
        });
        best.expect("at least one candidate")
    }

    fn reconstruct_whole(&self, buf: &mut Luma16, whole: &WholeLuma) {
        let quantizer = self.quantizer;
        luma16(
            buf,
            ORIGIN,
            STRIDE,
            whole.mode,
            self.has_above,
            self.has_left,
        );
        let dc = iwht(&dequantize(&whole.y2.levels, &quantizer.y2));
        for (n, block) in whole.blocks.iter().enumerate() {
            let pos = ORIGIN + n / 4 * 4 * STRIDE + n % 4 * 4;
            if block.nonzero {
                let mut coeffs = dequantize(&block.levels, &quantizer.y1);
                coeffs[0] = dc[n];
                idct_add(&coeffs, buf, pos, STRIDE);
            } else if dc[n] != 0 {
                idct_dc_add(dc[n], buf, pos, STRIDE);
            }
        }
    }

    /// Best 4×4 modes when they cost less than `limit`, leaving the reconstruction in `buf`.
    ///
    /// Only the first `N` modes of [`SubMode::ALL`] are tried.
    #[inline(always)]
    fn choose_split<const N: usize>(&self, buf: &mut Luma16, limit: f32) -> Option<SplitLuma> {
        let steps = &self.quantizer.y1;
        let costs = &self.pass.costs.0[Y_WITH_DC];
        let estimator = Estimator::new(steps, self.lambda);
        if self.pass.single_mode {
            return None;
        }
        let bit = self.lambda * self.pass.mode_weight;
        let mut total = bit * MODE_COSTS.split;
        let mut out = SplitLuma {
            cost: 0.0,
            modes: [SubMode::Dc; 16],
            blocks: [Quantized::default(); 16],
        };
        let (mut above, mut left) = (self.above, self.left);
        for n in 0..16 {
            if total >= limit * (n + 6).min(16) as f32 / 16.0 {
                return None;
            }
            let (x, y) = (n % 4, n / 4);
            let pos = ORIGIN + (y * STRIDE + x) * 4;
            let predicted = sub_candidates(buf, pos, STRIDE);
            let mut coeffs: Lanes<N> = [[0; N]; 16];
            for (k, row) in coeffs.iter_mut().enumerate() {
                // Transposed, as the transform wants them.
                let (i, j) = (k % 4, k / 4);
                let src = i16::from(self.luma[(y * 4 + i) * 16 + x * 4 + j]);
                for (c, &p) in row.iter_mut().zip(&predicted[i * 4 + j]) {
                    *c = src - i16::from(p);
                }
                if self.extremes {
                    for c in row {
                        *c = visible(src, *c);
                    }
                }
            }
            fdct(&mut coeffs);
            let mode_costs =
                &MODE_COSTS.sub[usize::from(above.modes[x])][usize::from(left.modes[y])];
            let mut scores = estimator.estimate(&coeffs, 0);
            for (score, bits) in scores.iter_mut().zip(mode_costs) {
                *score += bit * bits;
            }
            let ctx = usize::from(above.luma[x]) + usize::from(left.luma[y]);
            let mut best = (f32::INFINITY, 0, Quantized::default());
            best_of(scores, self.pass.effort.sub, |m| {
                let block = if self.pass.effort.trellis {
                    trellis(lane(&coeffs, m), 0, ctx, steps, costs, self.lambda)
                } else {
                    round(lane(&coeffs, m), 0, steps, scores[m] - bit * mode_costs[m])
                };
                let cost = block.cost + bit * mode_costs[m];
                if cost < best.0 {
                    best = (cost, m, block);
                }
            });
            let (mut cost, m, mut block) = best;
            let reconstruct = |buf: &mut Luma16, block: &Quantized| {
                for i in 0..4 {
                    let row: [u8; 4] = std::array::from_fn(|j| predicted[i * 4 + j][m]);
                    buf[pos + i * STRIDE..][..4].copy_from_slice(&row);
                }
                if block.nonzero {
                    idct_add(&dequantize(&block.levels, steps), buf, pos, STRIDE);
                }
            };
            reconstruct(buf, &block);
            if self.extremes && self.pass.effort.trellis && block.nonzero {
                // The ringing of black and white costs nothing beyond them. With less to correct,
                // the bits serve the other pixels.
                let mut target: Lanes<1> = [[0]; 16];
                let mut moved = 0;
                for (k, target) in target.iter_mut().enumerate() {
                    let (i, j) = (k % 4, k / 4);
                    let src = i16::from(self.luma[(y * 4 + i) * 16 + x * 4 + j]);
                    let error = src - i16::from(buf[pos + i * STRIDE + j]);
                    let beyond = error - visible(src, error);
                    moved |= beyond;
                    target[0] = src - beyond - i16::from(predicted[i * 4 + j][m]);
                }
                if moved != 0 {
                    fdct(&mut target);
                    let mut again = trellis(lane(&target, 0), 0, ctx, steps, costs, self.lambda);
                    again.cost += bit * mode_costs[m];
                    if again.cost < cost {
                        (cost, block) = (again.cost, again);
                        reconstruct(buf, &block);
                    }
                }
            }
            total += cost;
            out.modes[n] = SubMode::ALL[m];
            out.blocks[n] = block;
            above.luma[x] = block.nonzero;
            left.luma[y] = block.nonzero;
            above.modes[x] = m as u8;
            left.modes[y] = m as u8;
        }
        out.cost = total;
        (total < limit).then_some(out)
    }

    fn choose_chroma(&self, bufs: &[Chroma8; 2]) -> ChromaChoice {
        let steps = &self.quantizer.uv;
        // In units of the chroma error.
        let lambda = self.lambda * self.chroma_lambda / self.pass.chroma_weight;
        let mut candidates = [[[0i16; 8]; 16]; 4];
        let mut scores = [0f32; 4];
        let estimator = Estimator::new(steps, lambda);
        let source = to_lanes(&[&self.chroma[0], &self.chroma[1]]);
        let planes = [&bufs[0][..], &bufs[1][..]];
        let neighbours = Neighbours::new(&planes, ORIGIN, STRIDE, self.has_above, self.has_left);
        for (m, mode) in BlockMode::ALL.into_iter().enumerate() {
            let coeffs = &mut candidates[m];
            *coeffs = neighbours.residual(&source, mode);
            fdct(coeffs);
            let sum: f32 = estimator.estimate(coeffs, 0).iter().sum();
            scores[m] = sum + lambda * MODE_COSTS.chroma[m];
        }
        self.pass.restrict(&mut scores);
        let mut best: Option<ChromaChoice> = None;
        best_of(scores, self.pass.effort.chroma, |m| {
            if !self.pass.effort.trellis {
                best = Some(ChromaChoice {
                    mode: BlockMode::ALL[m],
                    blocks: std::array::from_fn(|n| round(lane(&candidates[m], n), 0, steps, 0.0)),
                    cost: scores[m],
                });
                return;
            }
            let (mut above, mut left) = (self.above.chroma, self.left.chroma);
            let mut cost = lambda * MODE_COSTS.chroma[m];
            let mut blocks = [Quantized::default(); 8];
            for (n, block) in blocks.iter_mut().enumerate() {
                let (c, x, y) = (n / 4, n % 2, n / 2 % 2);
                let ctx = usize::from(above[c][x]) + usize::from(left[c][y]);
                *block = trellis(
                    lane(&candidates[m], n),
                    0,
                    ctx,
                    steps,
                    &self.pass.costs.0[CHROMA],
                    lambda,
                );
                above[c][x] = block.nonzero;
                left[c][y] = block.nonzero;
                cost += block.cost;
            }
            if best.as_ref().is_none_or(|b| cost < b.cost) {
                best = Some(ChromaChoice {
                    mode: BlockMode::ALL[m],
                    blocks,
                    cost,
                });
            }
        });
        best.expect("at least one candidate")
    }

    fn reconstruct_chroma(&self, bufs: &mut [Chroma8; 2], choice: &ChromaChoice) {
        for (buf, blocks) in bufs.iter_mut().zip(choice.blocks.chunks_exact(4)) {
            chroma8(
                buf,
                ORIGIN,
                STRIDE,
                choice.mode,
                self.has_above,
                self.has_left,
            );
            for (n, block) in blocks.iter().enumerate() {
                if block.nonzero {
                    let pos = ORIGIN + n / 2 * 4 * STRIDE + n % 2 * 4;
                    idct_add(
                        &dequantize(&block.levels, &self.quantizer.uv),
                        buf,
                        pos,
                        STRIDE,
                    );
                }
            }
        }
    }
}
