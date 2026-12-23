//! CABAC arithmetic encoder and `residual_coding()` of the fast engine.
//!
//! Bins go straight to the arithmetic coder. Renormalization shifts all the bits at once, bypass
//! bins are coded in groups, and carries are propagated into the bytes already written, which is
//! rare enough to cost nothing.

use heifer_hevc_dec::cabac::{RANGE_TAB_LPS, TRANS_IDX_LPS};
use heifer_hevc_dec::contexts::{self, ctx};
use heifer_hevc_dec::scan::{ScanType, scan_order, sub_raster};

/// Per context (`state << 1 | mps`): the four ranges of the least probable symbol, then the next
/// context after the most and after the least probable symbol, one byte each.
static STEP: [u64; 128] = {
    let mut t = [0u64; 128];
    let mut i = 0;
    while i < 128 {
        let (state, mps) = (i >> 1, i & 1);
        let r = RANGE_TAB_LPS[state];
        let up = if state >= 62 { state } else { state + 1 };
        let flipped = if state == 0 { 1 - mps } else { mps };
        t[i] = u64::from_le_bytes([
            r[0],
            r[1],
            r[2],
            r[3],
            (up << 1 | mps) as u8,
            (TRANS_IDX_LPS[state] as usize * 2 + flipped) as u8,
            0,
            0,
        ]);
        i += 1;
    }
    t
};

/// The context variables, with the offsets of [`ctx`]; 256 of them, so that a `u8` indexes them
/// without a bounds check.
#[derive(Clone, Copy)]
pub(crate) struct Contexts {
    pub(super) models: [u8; 256],
    /// `StatCoeff` of the persistent Rice adaptation.
    stat: [u8; 4],
}

const _: () = assert!(ctx::COUNT <= 256);

impl Contexts {
    /// The contexts at the start of an I slice.
    pub(crate) fn new(qp: i32) -> Self {
        let init = contexts::Contexts::new(qp);
        let mut models = [0; 256];
        for (m, c) in models.iter_mut().zip(&init.models) {
            *m = c.state << 1 | c.mps;
        }
        Self {
            models,
            stat: [0; 4],
        }
    }
}

/// The registers of the arithmetic coder: `low` holds `pending` finished bits above its 10-bit
/// register.
#[derive(Clone, Copy)]
struct Engine {
    low: u64,
    range: u32,
    pending: i32,
}

impl Engine {
    /// Moves 32 finished bits to `out`.
    #[inline(always)]
    fn spill(&mut self, out: &mut Vec<u8>) {
        if self.pending >= 32 {
            let shift = self.pending + 10 - 32;
            let word = self.low >> shift;
            self.low &= (1 << shift) - 1;
            self.pending -= 32;
            if word >> 32 != 0 {
                carry(out);
            }
            out.extend_from_slice(&(word as u32).to_be_bytes());
        }
    }

    #[inline(always)]
    fn bin(&mut self, model: &mut u8, bin: u32, out: &mut Vec<u8>) {
        let step = STEP[usize::from(*model & 127)];
        let lps = (step >> (self.range >> 3 & 24)) as u32 & 255;
        let unlikely = (bin ^ u32::from(*model)) & 1;
        let mps = self.range - lps;
        self.low += u64::from(mps & unlikely.wrapping_neg());
        let range = if unlikely != 0 { lps } else { mps };
        *model = (step >> (32 + 8 * unlikely)) as u8;
        let shift = range.leading_zeros() - 23;
        self.range = range << shift;
        self.low <<= shift;
        self.pending += shift as i32;
        self.spill(out);
    }

    /// Up to 22 bypass bins, most significant first.
    #[inline(always)]
    fn bypass(&mut self, value: u32, n: u32, out: &mut Vec<u8>) {
        debug_assert!(n <= 22 && u64::from(value) < 1 << n);
        self.low = (self.low << n) + u64::from(self.range) * u64::from(value);
        self.pending += n as i32;
        self.spill(out);
    }
}

/// Adds one to the number that the bytes written so far form.
#[cold]
fn carry(out: &mut [u8]) {
    for b in out.iter_mut().rev() {
        *b = b.wrapping_add(1);
        if *b != 0 {
            break;
        }
    }
}

/// Range Extensions tools that change how residuals are coded.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ResidualTools {
    /// `persistent_rice_adaptation_enabled_flag`.
    pub(crate) persistent_rice: bool,
    /// `transform_skip_context_enabled_flag`, for blocks without transform.
    pub(crate) single_context: bool,
    /// Blocks bypass the transform.
    pub(crate) bypass: bool,
}

/// Writes the bins of one substream.
#[derive(Clone)]
pub(crate) struct Coder {
    out: Vec<u8>,
    engine: Engine,
    pub(crate) contexts: Contexts,
}

/// Per scan type: a mask of samples in raster order to one in scan order, by its low and its high
/// byte.
static TO_SCAN: [[[u16; 256]; 2]; 3] = {
    let mut t = [[[0; 256]; 2]; 3];
    let scans = [diagonal4(), raster4(false), raster4(true)];
    let mut s = 0;
    while s < 3 {
        let mut n = 0;
        while n < 16 {
            let bit = scans[s][n] as usize;
            let mut byte = 0;
            while byte < 256 {
                if byte >> (bit & 7) & 1 != 0 {
                    t[s][bit >> 3][byte] |= 1 << n;
                }
                byte += 1;
            }
            n += 1;
        }
        s += 1;
    }
    t
};

/// Context increments of `sig_coeff_flag` per scan type, pattern and scan position: patterns 0 to
/// 3 are `prevCsbf`, 4 is that of 4×4 blocks, 5 a single context.
static SIG: [[[u8; 16]; 6]; 3] = {
    let mut t = [[[0; 16]; 6]; 3];
    let map4: [u8; 16] = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8];
    let scans = [diagonal4(), raster4(false), raster4(true)];
    let mut s = 0;
    while s < 3 {
        let mut n = 0;
        while n < 16 {
            let p = scans[s][n];
            let (x, y) = (p & 3, p >> 2);
            t[s][0][n] = if x + y == 0 {
                2
            } else if x + y < 3 {
                1
            } else {
                0
            };
            t[s][1][n] = [2, 1, 0, 0][y as usize];
            t[s][2][n] = [2, 1, 0, 0][x as usize];
            t[s][3][n] = 2;
            t[s][4][n] = map4[p as usize];
            n += 1;
        }
        s += 1;
    }
    t
};

const fn raster4(transposed: bool) -> [u8; 16] {
    let mut out = [0; 16];
    let mut i = 0;
    while i < 16 {
        out[i] = if transposed {
            ((i & 3) << 2 | i >> 2) as u8
        } else {
            i as u8
        };
        i += 1;
    }
    out
}

const fn diagonal4() -> [u8; 16] {
    let mut out = [0; 16];
    let (mut n, mut d) = (0, 0);
    while d < 7 {
        let mut x = 0;
        while x <= d {
            let y = d - x;
            if x < 4 && y < 4 {
                out[n] = (y << 2 | x) as u8;
                n += 1;
            }
            x += 1;
        }
        d += 1;
    }
    out
}

impl Coder {
    /// A coder that writes into `out`, a buffer to reuse.
    pub(crate) fn new(contexts: Contexts, mut out: Vec<u8>) -> Self {
        out.clear();
        Self {
            out,
            engine: Engine {
                low: 0,
                range: 510,
                // The first bit of the register is always 0 and is not written.
                pending: -1,
            },
            contexts,
        }
    }

    /// A bin coded with the context at `index` of [`ctx`].
    #[inline(always)]
    pub(crate) fn bin(&mut self, index: usize, bin: bool) {
        let model = &mut self.contexts.models[index & 255];
        self.engine.bin(model, u32::from(bin), &mut self.out);
    }

    /// Up to 22 bypass bins holding `value`, most significant first.
    #[inline(always)]
    pub(crate) fn bypass(&mut self, value: u32, n: u32) {
        self.engine.bypass(value, n, &mut self.out);
    }

    /// `end_of_slice_segment_flag` equal to 0.
    #[inline]
    pub(crate) fn go_on(&mut self) {
        self.engine.range -= 2;
        if self.engine.range < 256 {
            self.engine.range <<= 1;
            self.engine.low <<= 1;
            self.engine.pending += 1;
            self.engine.spill(&mut self.out);
        }
    }

    /// A terminating bin equal to 1, the stop bit and the padding of the substream; returns its
    /// bytes.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        let e = &mut self.engine;
        e.range -= 2;
        e.low = (e.low + u64::from(e.range)) << 7;
        e.pending += 7;
        e.spill(&mut self.out);
        // The two upper bits of the register, then the stop bit, up to a byte boundary.
        let bits = e.pending as u32 + 3;
        let word = (e.low >> 7 | 1) << (40 - bits);
        if word >> 40 != 0 {
            carry(&mut self.out);
        }
        let bytes = &word.to_be_bytes()[3..];
        self.out
            .extend_from_slice(&bytes[..bits.div_ceil(8) as usize]);
        self.out
    }

    /// `residual_coding()` (§7.3.8.11) of a block of `4 << log2_blocks` samples a side, whose
    /// levels come as 4×4 blocks in raster order, each in raster order. Some level is not zero.
    /// With `hide_signs`, the sign of the last level of a block follows the parity of its levels.
    #[inline(always)]
    pub(crate) fn residual(
        &mut self,
        levels: &[[i16; 16]],
        log2_blocks: u8,
        luma: bool,
        scan: ScanType,
        tools: ResidualTools,
        hide_signs: bool,
    ) {
        let mut e = self.engine;
        let out = &mut self.out;
        let models = &mut self.contexts.models;
        let stat = &mut self.contexts.stat[2 * usize::from(luma) + usize::from(tools.bypass)];
        let width = 1usize << log2_blocks;
        let log2_size = log2_blocks + 2;
        let blocks = scan_order(log2_blocks, scan);
        let raster = sub_raster(scan);
        let mut coded = 0u64;
        for (i, block) in levels[..width * width].iter().enumerate() {
            let any = block.iter().fold(0, |a, &v| a | v) != 0;
            coded |= u64::from(any) << ((i >> log2_blocks) << 3 | (i & (width - 1)));
        }
        let mut last = blocks.len() - 1;
        while last > 0 && coded >> (blocks[last].1 << 3 | blocks[last].0) & 1 == 0 {
            last -= 1;
        }
        let mut greater1_state = 1;
        for i in (0..=last).rev() {
            let (xs, ys) = (usize::from(blocks[i].0), usize::from(blocks[i].1));
            let right = xs + 1 < width && coded >> (ys << 3 | (xs + 1)) & 1 != 0;
            let below = ys + 1 < width && coded >> ((ys + 1) << 3 | xs) & 1 != 0;
            let any = coded >> (ys << 3 | xs) & 1 != 0;
            let flagged = i < last && i > 0;
            if flagged {
                let model = ctx::CODED_SUB_BLOCK_FLAG
                    + usize::from(right | below)
                    + if luma { 0 } else { 2 };
                e.bin(&mut models[model & 255], u32::from(any), out);
                if !any {
                    continue;
                }
            }
            let block = &levels[ys << log2_blocks | xs];
            let sig = mask(block, scan);

            // sig_coeff_flag (§9.3.4.2.5).
            let mut start = 16;
            if i == last {
                start = 31 - (sig | 1).leading_zeros();
                let p = usize::from(raster[start as usize & 15]);
                let (x, y) = (xs << 2 | (p & 3), ys << 2 | p >> 2);
                last_position(&mut e, models, out, (x, y), log2_size, luma, scan);
            }
            let (pattern, base, dc) = if tools.single_context {
                let c = if luma { 42 } else { 43 };
                (5, c, c)
            } else {
                significance(luma, log2_blocks, scan, xs + ys == 0, right, below)
            };
            let base = ctx::SIG_COEFF_FLAG as u8 + base;
            if tools.single_context {
                let mut model = models[usize::from(base)];
                for n in (1..start).rev() {
                    e.bin(&mut model, sig >> n & 1, out);
                }
                models[usize::from(base)] = model;
            } else {
                let table = &SIG[scan as usize][pattern];
                for n in (1..start).rev() {
                    let model = &mut models[usize::from(base + table[n as usize & 15])];
                    e.bin(model, sig >> n & 1, out);
                }
            }
            if start > 0 && !(flagged && sig == 1) {
                let model = &mut models[usize::from(ctx::SIG_COEFF_FLAG as u8 + dc)];
                e.bin(model, sig & 1, out);
            }
            if sig == 0 {
                continue;
            }

            let set = if i == 0 || !luma { 0 } else { 2 };
            let set = set + usize::from(greater1_state == 0);
            greater1_state = code_block(
                &mut e, models, stat, out, block, raster, sig, luma, set, tools, hide_signs,
            );
        }
        self.engine = e;
    }
}

/// The context increments of `sig_coeff_flag` in a 4×4 block (§9.3.4.2.5): the row of [`SIG`],
/// what is added to it, and the increment of the first position. `right` and `below` tell whether
/// the blocks there have levels.
#[inline(always)]
fn significance(
    luma: bool,
    log2_blocks: u8,
    scan: ScanType,
    first: bool,
    right: bool,
    below: bool,
) -> (usize, u8, u8) {
    let chroma = if luma { 0 } else { 27 };
    if log2_blocks == 0 {
        return (4, chroma, chroma);
    }
    let add = match (luma, log2_blocks) {
        (true, 1) if scan == ScanType::Diagonal => 9,
        (true, 1) => 15,
        (true, _) => 21,
        (false, 1) => 27 + 9,
        (false, _) => 27 + 12,
    } + if luma && !first { 3 } else { 0 };
    let pattern = usize::from(right) | usize::from(below) << 1;
    let dc = if first {
        chroma
    } else {
        add + SIG[scan as usize][pattern][0]
    };
    (pattern, add, dc)
}

/// The contexts of `sig_coeff_flag` of the 16 positions of a 4×4 block in scan order.
#[inline(always)]
pub(crate) fn significance_contexts(
    luma: bool,
    log2_blocks: u8,
    scan: ScanType,
    first: bool,
    (right, below): (bool, bool),
) -> [u8; 16] {
    let (pattern, base, dc) = significance(luma, log2_blocks, scan, first, right, below);
    let base = ctx::SIG_COEFF_FLAG as u8 + base;
    let mut models = SIG[scan as usize][pattern].map(|c| c + base);
    models[0] = ctx::SIG_COEFF_FLAG as u8 + dc;
    models
}

/// The nonzero levels of a 4×4 block, as bits in scan order.
#[inline(always)]
pub(crate) fn mask(block: &[i16; 16], scan: ScanType) -> u32 {
    let flags = block.map(|v| u8::from(v != 0));
    // The product gathers the low bits of eight bytes in its high byte.
    let byte = |eight: &[u8]| {
        let bytes = u64::from_le_bytes(eight.try_into().expect("eight bytes"));
        (bytes.wrapping_mul(0x0102_0408_1020_4080) >> 56) as usize
    };
    let order = &TO_SCAN[scan as usize];
    u32::from(order[0][byte(&flags[..8])] | order[1][byte(&flags[8..])])
}

/// The magnitudes and signs of the nonzero levels of a 4×4 block, whose positions in scan order
/// are the bits of `sig`; `set` is `ctxSet`. Returns `greater1Ctx` after them.
#[allow(clippy::too_many_arguments)] // The state of the coder, taken apart to stay in registers.
#[inline(always)]
fn code_block(
    e: &mut Engine,
    models: &mut [u8; 256],
    stat: &mut u8,
    out: &mut Vec<u8>,
    block: &[i16; 16],
    raster: &[u8; 16],
    sig: u32,
    luma: bool,
    set: usize,
    tools: ResidualTools,
    hide_signs: bool,
) -> u8 {
    // In coding order: from the last position to the first.
    let count = sig.count_ones() as usize;
    let mut list = [0u16; 16];
    let mut signs = 0u32;
    let mut rest = sig << 16;
    let mut n = 15u32;
    for v in &mut list[..count] {
        let zeros = rest.leading_zeros();
        n = n.wrapping_sub(zeros);
        let level = block[usize::from(raster[n as usize & 15] & 15)];
        n = n.wrapping_sub(1);
        rest = rest << zeros << 1;
        *v = level.unsigned_abs();
        signs = signs << 1 | u32::from(level < 0);
    }

    // coeff_abs_level_greater1_flag of the first eight, greater2 of the first above 1.
    let base = ctx::COEFF_ABS_LEVEL_GREATER1_FLAG + set * 4 + if luma { 0 } else { 16 };
    let mut state = 1u8;
    let mut first = 16;
    for (k, &v) in list[..count.min(8)].iter().enumerate() {
        let greater = v > 1;
        e.bin(
            &mut models[usize::from(base as u8 + state)],
            u32::from(greater),
            out,
        );
        if greater {
            first = first.min(k);
            state = 0;
        } else if state > 0 && state < 3 {
            state += 1;
        }
    }
    if first < 16 {
        let model = ctx::COEFF_ABS_LEVEL_GREATER2_FLAG + set + if luma { 0 } else { 4 };
        e.bin(
            &mut models[model & 255],
            u32::from(list[first & 15] > 2),
            out,
        );
    }

    let hidden = hide_signs && 31 - sig.leading_zeros() - sig.trailing_zeros() > 3;
    e.bypass(
        signs >> u32::from(hidden),
        count as u32 - u32::from(hidden),
        out,
    );

    // coeff_abs_level_remaining (§9.3.3.11).
    if first == 16 && count <= 8 {
        return state;
    }
    let mut rice = if tools.persistent_rice {
        u32::from(*stat / 4)
    } else {
        0
    };
    let mut first_remaining = tools.persistent_rice;
    for (k, &v) in list[..count].iter().enumerate() {
        let threshold = if k >= 8 {
            1
        } else if k == first {
            3
        } else {
            2
        };
        if v < threshold {
            continue;
        }
        let rem = u32::from(v - threshold);
        let quotient = rem >> rice;
        if quotient < 4 {
            let value = ((1 << (quotient + 1)) - 2) << rice | (rem & ((1 << rice) - 1));
            e.bypass(value, quotient + 1 + rice, out);
        } else {
            let extra = (quotient - 2).ilog2();
            let prefix = 3 + extra;
            e.bypass((1 << (prefix + 1)) - 2, prefix + 1, out);
            e.bypass(rem - (((1 << extra) + 2) << rice), extra + rice, out);
        }
        if first_remaining {
            first_remaining = false;
            let shift = *stat / 4;
            if rem >= 3 << shift {
                *stat += 1;
            } else if 2 * rem < 1 << shift && *stat > 0 {
                *stat -= 1;
            }
        }
        if u32::from(v) > 3 << rice && (tools.persistent_rice || rice < 4) {
            rice += 1;
        }
    }
    state
}

/// `last_sig_coeff_x_prefix` to `last_sig_coeff_y_suffix` of position `(x, y)`.
#[inline(always)]
fn last_position(
    e: &mut Engine,
    models: &mut [u8; 256],
    out: &mut Vec<u8>,
    (x, y): (usize, usize),
    log2_size: u8,
    luma: bool,
    scan: ScanType,
) {
    let (x, y) = if scan == ScanType::Vertical {
        (y, x)
    } else {
        (x, y)
    };
    let (offset, shift) = if luma {
        (
            3 * (log2_size - 2) + ((log2_size - 1) >> 2),
            (log2_size + 1) >> 2,
        )
    } else {
        (15, log2_size - 2)
    };
    let max = 2 * u32::from(log2_size) - 1;
    // Positions 0 to 3 are their own prefix; above, two prefixes per power of two.
    let prefix = |v: usize| {
        if v < 4 {
            v as u32
        } else {
            let log2 = v.ilog2();
            2 * log2 + (v >> (log2 - 1) & 1) as u32
        }
    };
    for (v, base) in [
        (x, ctx::LAST_SIG_COEFF_X_PREFIX),
        (y, ctx::LAST_SIG_COEFF_Y_PREFIX),
    ] {
        let p = prefix(v);
        let base = base + usize::from(offset);
        for k in 0..p {
            e.bin(&mut models[(base + (k as usize >> shift)) & 255], 1, out);
        }
        if p < max {
            e.bin(&mut models[(base + (p as usize >> shift)) & 255], 0, out);
        }
    }
    for v in [x, y] {
        let p = prefix(v);
        if p > 3 {
            let n = (p >> 1) - 1;
            e.bypass(v as u32 & ((1 << n) - 1), n, out);
        }
    }
}

/// Appends `bytes` to `out` with emulation prevention bytes. `bytes` follows and ends with a byte
/// that is not zero.
pub(crate) fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    let mut start = 0;
    let mut i = 2;
    // A sequence to escape has a byte of at most 3 after two zeros: look at every other byte
    // for the zeros.
    while i < bytes.len() {
        if bytes[i - 1] != 0 {
            i += 2;
        } else if bytes[i - 2] == 0 && bytes[i] <= 3 {
            out.extend_from_slice(&bytes[start..i]);
            out.push(3);
            start = i;
            // The zero count starts again at `i`.
            i += 2;
        } else {
            i += 1;
        }
    }
    out.extend_from_slice(&bytes[start..]);
}
