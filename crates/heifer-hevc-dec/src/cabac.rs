//! CABAC: context-adaptive binary arithmetic coding (H.265 §9.3).
//!
//! Almost every syntax element below the slice header is coded as a sequence of binary
//! decisions ("bins"). Each bin is decoded either:
//! - with a **context** ([`ContextModel`]): an adaptive probability estimate of the bin being
//!   0 or 1, updated after every use; or
//! - in **bypass** mode: probability 1/2, used for nearly random bits (signs, suffixes);
//! - with the **terminate** procedure, for `end_of_slice_segment_flag` and similar.
//!
//! The arithmetic engine keeps a 9-bit interval (`range`) and the current position in it
//! (`offset`). Probabilities are represented by 64 states per context, with fixed transition
//! and range tables shared with H.264.

use crate::Error;
use std::hint::select_unpredictable;

/// `rangeTabLps[pStateIdx][qRangeIdx]` (Table 9-52).
#[rustfmt::skip]
pub const RANGE_TAB_LPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240], [128, 167, 197, 227], [128, 158, 187, 216], [123, 150, 178, 205],
    [116, 142, 169, 195], [111, 135, 160, 185], [105, 128, 152, 175], [100, 122, 144, 166],
    [95, 116, 137, 158], [90, 110, 130, 150], [85, 104, 123, 142], [81, 99, 117, 135],
    [77, 94, 111, 128], [73, 89, 105, 122], [69, 85, 100, 116], [66, 80, 95, 110],
    [62, 76, 90, 104], [59, 72, 86, 99], [56, 69, 81, 94], [53, 65, 77, 89],
    [51, 62, 73, 85], [48, 59, 69, 80], [46, 56, 66, 76], [43, 53, 63, 72],
    [41, 50, 59, 69], [39, 48, 56, 65], [37, 45, 54, 62], [35, 43, 51, 59],
    [33, 41, 48, 56], [32, 39, 46, 53], [30, 37, 43, 50], [29, 35, 41, 48],
    [27, 33, 39, 45], [26, 31, 37, 43], [24, 30, 35, 41], [23, 28, 33, 39],
    [22, 27, 32, 37], [21, 26, 30, 35], [20, 24, 29, 33], [19, 23, 27, 31],
    [18, 22, 26, 30], [17, 21, 25, 28], [16, 20, 23, 27], [15, 19, 22, 25],
    [14, 18, 21, 24], [14, 17, 20, 23], [13, 16, 19, 22], [12, 15, 18, 21],
    [12, 14, 17, 20], [11, 14, 16, 19], [11, 13, 15, 18], [10, 12, 15, 17],
    [10, 12, 14, 16], [9, 11, 13, 15], [9, 11, 12, 14], [8, 10, 12, 14],
    [8, 9, 11, 13], [7, 9, 11, 12], [7, 9, 10, 12], [7, 8, 10, 11],
    [6, 8, 9, 11], [6, 7, 9, 10], [6, 7, 8, 9], [2, 2, 2, 2],
];

/// `transIdxLps[pStateIdx]` (Table 9-53): next state after a least probable symbol.
#[rustfmt::skip]
pub const TRANS_IDX_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12,
    13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21, 21, 22, 22, 23, 24,
    24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33,
    33, 33, 34, 34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

/// Everything [`ArithmeticDecoder::decode_packed`] needs to know about a packed context
/// (`state << 1 | mps`), in one load: the four ranges of the least probable symbol in bytes 0 to
/// 3, then the next context after the most and after the least probable symbol.
static CONTEXT: [u64; 128] = {
    let mut t = [0u64; 128];
    let mut state = 0;
    while state < 64 {
        let mut mps = 0;
        while mps < 2 {
            let r = RANGE_TAB_LPS[state];
            // Most probable symbol: one state up, at most 62.
            let up = if state + 1 > 62 { 62 } else { state + 1 };
            // Least probable symbol: TRANS_IDX_LPS, and the MPS flips at state 0.
            let down = TRANS_IDX_LPS[state] as usize;
            let new_mps = if state == 0 { 1 - mps } else { mps };
            t[(state << 1) | mps] = u64::from_le_bytes([
                r[0],
                r[1],
                r[2],
                r[3],
                ((up << 1) | mps) as u8,
                ((down << 1) | new_mps) as u8,
                ((state << 1) | mps) as u8,
                0,
            ]);
            mps += 1;
        }
        state += 1;
    }
    t
};

/// One context variable: a probability state and the value of the most probable symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextModel {
    /// `pStateIdx` (0..=62; 63 is reserved for the terminate procedure).
    pub state: u8,
    /// `valMps`: the most probable bin value.
    pub mps: u8,
}

impl ContextModel {
    #[inline(always)]
    pub(crate) fn pack(self) -> u8 {
        ((self.state & 63) << 1) | (self.mps & 1)
    }

    #[inline(always)]
    pub(crate) fn unpack(v: u8) -> Self {
        Self {
            state: (v >> 1) & 63,
            mps: v & 1,
        }
    }

    /// Initializes a context from its `initValue` and the slice QP (§9.3.2.2).
    pub fn new(init_value: u8, slice_qp_y: i32) -> Self {
        let slope_idx = i32::from(init_value >> 4);
        let offset_idx = i32::from(init_value & 15);
        let m = slope_idx * 5 - 45;
        let n = (offset_idx << 3) - 16;
        let pre_ctx_state = (((m * slice_qp_y.clamp(0, 51)) >> 4) + n).clamp(1, 126);
        if pre_ctx_state <= 63 {
            Self {
                state: (63 - pre_ctx_state) as u8,
                mps: 0,
            }
        } else {
            Self {
                state: (pre_ctx_state - 64) as u8,
                mps: 1,
            }
        }
    }

    /// State update after coding `bin` (§9.3.4.3.2.2).
    #[inline]
    pub fn update(&mut self, bin: u8) {
        if bin == self.mps {
            self.state = (self.state + 1).min(62);
        } else {
            if self.state == 0 {
                self.mps = 1 - self.mps;
            }
            self.state = TRANS_IDX_LPS[usize::from(self.state)];
        }
    }
}

/// Position of `ivlCurrRange` and `ivlOffset` (9 bits each) inside the fields of
/// [`ArithmeticDecoder`]: at the top, so that leading zeros are the renormalization shift. The
/// bits below are read ahead, at least 24 of them between two calls.
const SHIFT: u32 = 55;

/// Exact 40-bit fixed-point reciprocals `ceil(2^40 / r)` for `r in 256..=511`.
///
/// For any `r in 256..=511` and `0 <= v < (r << PEEK)` (`PEEK = 22`),
/// `(v * INV_RANGE[r - 256]) >> 40 == v / r` exactly without integer division:
/// the overestimate is at most `v * (r - 1) / (r * 2^40) < (511 * 2^22 * 510) / (r * 2^40) < 1 / r`.
static INV_RANGE: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut i = 0u64;
    while i < 256 {
        let r = 256 + i;
        t[i as usize] = (1u64 << 40).div_ceil(r);
        i += 1;
    }
    t
};

/// Bypass bins that can be decoded together: with the 9 bits of the offset, they fit in 32.
const PEEK: u32 = 22;

/// The leading zeros of a range of 6 to 510, by its 6 high bits: 6 for those below 8.
const RANGE_SHIFT: [u8; 64] = {
    let mut t = [6; 64];
    let mut i = 1;
    while i < 64 {
        t[i as usize] = (i as u8).leading_zeros() as u8 - 2;
        i += 1;
    }
    t
};

/// The shift that brings a scaled range back to 9 bits.
#[inline(always)]
fn shift_of(range: u64) -> u32 {
    // Without `lzcnt`, x86-64 has only `bsr`, which takes 8 operations on many processors of AMD.
    if cfg!(all(target_arch = "x86_64", not(target_feature = "lzcnt"))) {
        u32::from(RANGE_SHIFT[(range >> 58) as usize])
    } else {
        range.leading_zeros()
    }
}

/// The arithmetic decoding engine (§9.3.4.3).
///
/// Reads RBSP data (emulation prevention bytes already removed). Bits past the end of the
/// data are read as zeros, as can legitimately happen at the very end of a slice; reading far
/// beyond is reported as an error by [`ArithmeticDecoder::check_overrun`].
///
/// Both are kept scaled by `1 << SHIFT`, with the stream bits read ahead below `ivlOffset`: data
/// is fetched 32 bits at a time and renormalization is a single shift.
#[derive(Debug, Clone)]
pub struct ArithmeticDecoder<'a> {
    data: &'a [u8],
    /// Next byte of `data` to fetch.
    next: usize,
    /// `ivlCurrRange << SHIFT`.
    range: u64,
    /// `ivlOffset << SHIFT`, plus the bits read ahead.
    value: u64,
    /// 23 minus the number of bits read ahead: a 32-bit word is fetched when it reaches `0`.
    bits_needed: i32,
}

impl<'a> ArithmeticDecoder<'a> {
    /// Initializes the engine at the start of `data` (§9.3.2.5): reads 9 bits.
    pub fn new(data: &'a [u8]) -> Result<Self, Error> {
        let mut d = Self {
            data,
            next: 0,
            range: 510 << SHIFT,
            value: 0,
            bits_needed: -32,
        };
        d.value = d.fetch_u32() << 32;
        d.value |= d.fetch_u32();
        if d.value >= d.range {
            return Err(Error::Invalid("CABAC initial offset must be < 510"));
        }
        Ok(d)
    }

    /// Next 32 bits (big-endian), zero-padded past the end of the data.
    #[inline(always)]
    fn fetch_u32(&mut self) -> u64 {
        let word = if let Some(chunk) = self.data.get(self.next..self.next + 4) {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        } else {
            let b0 = self.data.get(self.next).copied().unwrap_or(0);
            let b1 = self.data.get(self.next + 1).copied().unwrap_or(0);
            let b2 = self.data.get(self.next + 2).copied().unwrap_or(0);
            u32::from_be_bytes([b0, b1, b2, 0])
        };
        self.next += 4;
        u64::from(word)
    }

    /// Number of bits of the data consumed by `ivlOffset` so far.
    fn bit_position(&self) -> usize {
        (self.next * 8).saturating_sub((23 - self.bits_needed) as usize)
    }

    /// Reads more data ahead when needed.
    #[inline(always)]
    fn refill(&mut self) {
        if self.bits_needed >= 0 {
            self.value |= self.fetch_u32() << (self.bits_needed & 31);
            self.bits_needed -= 32;
        }
    }

    /// Loads the precomputed [`CONTEXT`] entry for a packed `(state << 1) | mps` context.
    #[inline(always)]
    pub(crate) fn context_entry(state_mps: u8) -> u64 {
        CONTEXT[usize::from(state_mps & 127)]
    }

    /// Extracts the packed `(state << 1) | mps` context stored in a [`CONTEXT`] entry.
    #[inline(always)]
    pub(crate) fn entry_state_mps(entry: u64) -> u8 {
        (entry >> 48) as u8
    }

    /// Decodes one bin using a preloaded [`CONTEXT`] entry, updating `*entry` in-place.
    ///
    /// Both candidate next entries (`CONTEXT[next_mps]` and `CONTEXT[next_lps]`) are loaded
    /// before the value compare so L1 load latency overlaps with the arithmetic critical path
    /// in tight single-context loops.
    #[inline(always)]
    pub(crate) fn decode_entry(&mut self, entry: &mut u64) -> u8 {
        let e = *entry;
        let entry_mps = CONTEXT[usize::from((e >> 32) as u8 & 127)];
        let entry_lps = CONTEXT[usize::from((e >> 40) as u8 & 127)];
        // The 2 bits below the top one, times 8, choose the range.
        let lps = u64::from((e >> ((self.range >> 58) & 24)) as u8) << SHIFT;
        let range = self.range - lps;
        let shift_mps = shift_of(range);
        let shift_lps = shift_of(lps);
        let range_mps = range << (shift_mps & 63);
        let range_lps = lps << (shift_lps & 63);
        // Not a branch: these bins are often close to random.
        let (below, is_mps) = self.value.overflowing_sub(range);
        let value = select_unpredictable(is_mps, self.value, below);
        let shift = select_unpredictable(is_mps, shift_mps, shift_lps);
        *entry = select_unpredictable(is_mps, entry_mps, entry_lps);
        let bin = ((e >> 48) as u8 & 1) ^ u8::from(!is_mps);
        self.range = select_unpredictable(is_mps, range_mps, range_lps);
        self.value = value << (shift & 63);
        self.bits_needed += shift as i32;
        self.refill();
        bin
    }

    /// Decodes one bin with a context packed into `state_mps = (state << 1) | mps`.
    #[inline(always)]
    pub(crate) fn decode_packed(&mut self, state_mps: &mut u8) -> u8 {
        let sm = *state_mps & 127;
        let entry = CONTEXT[usize::from(sm)];
        // The 2 bits below the top one, times 8, choose the range.
        let lps = u64::from((entry >> ((self.range >> 58) & 24)) as u8) << SHIFT;
        let range = self.range - lps;
        // Not a branch: these bins are often close to random.
        let (below, is_mps) = self.value.overflowing_sub(range);
        let value = select_unpredictable(is_mps, self.value, below);
        let range = select_unpredictable(is_mps, range, lps);
        *state_mps = (entry >> select_unpredictable(is_mps, 32, 40)) as u8;
        let bin = (sm & 1) ^ u8::from(!is_mps);
        // Shift the range back to 9 bits: none or one bit after the most probable symbol, up to
        // seven after the least probable one.
        let shift = shift_of(range);
        self.range = range << (shift & 63);
        self.value = value << (shift & 63);
        self.bits_needed += shift as i32;
        self.refill();
        bin
    }

    /// Decodes one bin with a context (`DecodeDecision`, §9.3.4.3.2).
    ///
    /// Branchless: context-coded bins are often close to random, so a branch between the most
    /// and least probable symbol would be mispredicted often. Both outcomes are computed and
    /// one is selected with a mask; the next state comes from one table lookup, and the range is
    /// renormalized by its leading zeros.
    #[inline(always)]
    pub fn decode(&mut self, ctx: &mut ContextModel) -> u8 {
        let mut packed = ctx.pack();
        let bin = self.decode_packed(&mut packed);
        *ctx = ContextModel::unpack(packed);
        bin
    }

    /// The branching form of [`decode`](Self::decode), kept to check it against.
    #[cfg(test)]
    pub(crate) fn decode_reference(&mut self, ctx: &mut ContextModel) -> u8 {
        let state = usize::from(ctx.state);
        let q_range = (self.range >> (SHIFT + 6)) & 3;
        let lps = u64::from(RANGE_TAB_LPS[state][q_range as usize]) << SHIFT;
        self.range -= lps;
        let bin = if self.value < self.range {
            // Most probable symbol.
            ctx.state = (ctx.state + 1).min(62);
            ctx.mps
        } else {
            // Least probable symbol.
            self.value -= self.range;
            self.range = lps;
            let bin = 1 - ctx.mps;
            if ctx.state == 0 {
                ctx.mps = bin;
            }
            ctx.state = TRANS_IDX_LPS[state];
            bin
        };
        while self.range >> SHIFT < 256 {
            self.range <<= 1;
            self.value <<= 1;
            self.bits_needed += 1;
            self.refill();
        }
        bin
    }

    /// Decodes one equiprobable bin (`DecodeBypass`, §9.3.4.3.4).
    #[inline(always)]
    pub fn decode_bypass(&mut self) -> u8 {
        // Halving the range rather than doubling the offset, which fills its field.
        let half = self.range >> 1;
        let bit = self.value >= half;
        self.value = (self.value - if bit { half } else { 0 }) << 1;
        self.bits_needed += 1;
        self.refill();
        u8::from(bit)
    }

    /// The next [`PEEK`] bypass bins, most significant first, without consuming them.
    ///
    /// Each bypass bin doubles the offset and subtracts the range if it fits: one step of a long
    /// division, done here at once.
    #[inline(always)]
    fn peek_bypass(&self) -> u32 {
        let v = self.value >> (SHIFT - PEEK);
        let r = ((self.range >> SHIFT) as usize).wrapping_sub(256) & 255;
        ((v * INV_RANGE[r]) >> 40) as u32
    }

    /// Consumes the first `n <= PEEK` of the `bins` returned by [`peek_bypass`](Self::peek_bypass).
    #[inline(always)]
    fn consume_bypass(&mut self, bins: u32, n: u32) {
        let taken = u64::from(bins >> (PEEK - n)) * (self.range >> n);
        self.value = (self.value - taken) << n;
        self.bits_needed += n as i32;
        self.refill();
    }

    /// Decodes `n` bypass bins as an unsigned integer, most significant first (`n <= 32`).
    #[inline]
    pub fn decode_bypass_bits(&mut self, n: u32) -> u32 {
        let high = self.decode_bypass_run(n.saturating_sub(16));
        (high << 16.min(n)) | self.decode_bypass_run(n.min(16))
    }

    /// [`decode_bypass_bits`](Self::decode_bypass_bits) for `n <= 16`.
    #[inline(always)]
    pub(crate) fn decode_bypass_run(&mut self, n: u32) -> u32 {
        let bins = self.peek_bypass();
        self.consume_bypass(bins, n);
        bins >> (PEEK - n)
    }

    /// The `max_bins` of [`decode_short_remaining`](Self::decode_short_remaining) for levels of
    /// `log2_range` bits (`log2TransformRange`, 15 to 22).
    ///
    /// The limited binarization of §9.3.3.12 differs only once the prefix has all its
    /// `32 - log2_range` ones. With fewer, there are at most this many bins at `rice` 0, and with
    /// as many, always more. No limit is needed at 15, the only range without
    /// `extended_precision_processing_flag`.
    pub(crate) const fn max_short_remaining(log2_range: u32) -> u32 {
        let bins = 2 * (32 - log2_range) - 3;
        if bins < PEEK { bins } else { PEEK }
    }

    /// Decodes `coeff_abs_level_remaining` (§9.3.3.11) when it has at most `max_bins` bins, as
    /// nearly all do: a unary prefix, then a Rice or Exp-Golomb suffix. `max_bins` comes from
    /// [`max_short_remaining`](Self::max_short_remaining).
    #[inline(always)]
    pub(crate) fn decode_short_remaining(&mut self, rice: u32, max_bins: u32) -> Option<u32> {
        let bins = self.peek_bypass();
        let prefix = (!(bins << (32 - PEEK))).leading_zeros();
        // The Rice suffix has `rice` bits; a prefix above 3 adds one bit each.
        let escape = prefix.saturating_sub(3);
        let n = prefix + 1 + rice + escape;
        if n > max_bins {
            return None;
        }
        self.consume_bypass(bins, n);
        let suffix = (bins >> (PEEK - n)) & ((1 << (rice + escape)) - 1);
        let base = if prefix <= 3 {
            prefix
        } else {
            (1 << escape) + 2
        };
        Some((base << rice) + suffix)
    }

    /// Decodes a unary `1`-terminated-by-`0` bypass run (up to `max` ones), returning
    /// `max + 1` if more than `max` consecutive ones appear.
    pub(crate) fn decode_bypass_unary_capped(&mut self, max: u32) -> u32 {
        let mut count = 0;
        while count <= max && self.decode_bypass() == 1 {
            count += 1;
        }
        count
    }

    /// Aligns the range before aligned bypass decoding (§9.3.4.3.6):
    /// `ivlCurrRange` is set to 256, so the following bypass bins read the
    /// bitstream one bit at a time. Used for `coeff_sign_flag` and
    /// `coeff_abs_level_remaining` when `cabac_bypass_alignment_enabled_flag`
    /// is set and `escapeDataPresent` is true.
    ///
    /// The offset and the read position are left untouched. The top bit of the
    /// scaled offset is dropped, matching the reference decoder's aligned shift
    /// register: when the range is 256, the first aligned bin is the bit below
    /// it. Repeated calls before a bypass run are no-ops.
    #[inline(always)]
    pub fn align_bypass(&mut self) {
        self.range = 256 << SHIFT;
        self.value &= self.range - 1;
    }

    /// Decodes a terminating bin (`DecodeTerminate`, §9.3.4.3.5), used for
    /// `end_of_slice_segment_flag`, `end_of_subset_one_bit` and `pcm_flag`.
    ///
    /// When it returns 1, the arithmetic decoding of the substream is finished; use
    /// [`ArithmeticDecoder::aligned_position_after_terminate`] to find the following data.
    pub fn decode_terminate(&mut self) -> u8 {
        self.range -= 2 << SHIFT;
        if self.value >= self.range {
            1
        } else {
            let shift = self.range.leading_zeros();
            self.range <<= shift;
            self.value <<= shift;
            self.bits_needed += shift as i32;
            self.refill();
            0
        }
    }

    /// After a terminating bin equal to 1: byte position of the data that follows, i.e. after
    /// the `rbsp_stop_one_bit` / alignment bits (for PCM samples or the next substream).
    ///
    /// When the terminating bin is decoded, the last bit read by the engine is the last bit
    /// written by the encoder's flush, i.e. the stop bit (§9.3.4.3.5). The following data
    /// starts at the next byte boundary.
    pub fn aligned_position_after_terminate(&self) -> usize {
        self.bit_position().div_ceil(8)
    }

    /// Returns an error if the engine read clearly beyond the end of the data.
    pub fn check_overrun(&self) -> Result<(), Error> {
        if self.bit_position() > self.data.len() * 8 + 16 {
            Err(Error::UnexpectedEof)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The branchless decode gives the same bins, contexts and engine state as the branching
    /// form of the specification.
    #[test]
    fn branchless_decode_matches_reference() {
        let mut seed = 0x1234_5678_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..2000 {
            let data: Vec<u8> = (0..256).map(|_| next() as u8).collect();
            let Ok(mut a) = ArithmeticDecoder::new(&data) else {
                continue;
            };
            let mut b = a.clone();
            let mut ctxs: Vec<ContextModel> = (0..8)
                .map(|_| ContextModel {
                    state: (next() % 63) as u8,
                    mps: (next() & 1) as u8,
                })
                .collect();
            let mut ctxs_b = ctxs.clone();
            for _ in 0..1500 {
                let i = (next() % 8) as usize;
                assert_eq!(a.decode(&mut ctxs[i]), b.decode_reference(&mut ctxs_b[i]));
                assert_eq!(ctxs[i], ctxs_b[i]);
                assert_eq!(
                    (a.range, a.value, a.bits_needed, a.next),
                    (b.range, b.value, b.bits_needed, b.next)
                );
            }
        }
    }

    #[test]
    fn context_init_examples() {
        // initValue 154 is "equiprobable": m = 0, n = 64 -> preCtxState 64 -> state 0, MPS 1.
        assert_eq!(
            ContextModel::new(154, 26),
            ContextModel { state: 0, mps: 1 }
        );
        // initValue 139 (split_cu_flag ctx 0) at QP 22: slope 8 -> m = -5; offset 11 -> n = 72.
        // preCtxState = ((-5 * 22) >> 4) + 72 = -7 + 72 = 65 -> state 1, MPS 1.
        assert_eq!(
            ContextModel::new(139, 22),
            ContextModel { state: 1, mps: 1 }
        );
        // QP is clipped to 0..=51 and the state to 1..=126.
        assert_eq!(ContextModel::new(0, -10), ContextModel::new(0, 0));
        assert_eq!(ContextModel::new(0, 0), ContextModel { state: 62, mps: 0 });
    }

    #[test]
    fn state_transitions() {
        let mut c = ContextModel { state: 0, mps: 0 };
        c.update(1); // LPS at state 0 flips the MPS.
        assert_eq!(c, ContextModel { state: 0, mps: 1 });
        c.update(1);
        assert_eq!(c.state, 1);
        let mut c = ContextModel { state: 62, mps: 1 };
        c.update(1);
        assert_eq!(c.state, 62, "MPS state saturates at 62");
        c.update(0);
        assert_eq!(c.state, 38);
    }

    #[test]
    fn rejects_invalid_initial_offset() {
        assert!(ArithmeticDecoder::new(&[0xFF, 0x80]).is_err()); // 511
        assert!(ArithmeticDecoder::new(&[0x00, 0x00]).is_ok());
    }

    #[test]
    fn align_bypass_drops_the_scaled_offset_top_bit() {
        // Initial offset 0b1100_1010_0101_1010 has its top bit set. Aligning
        // drops it, like the reference decoder's 15-bit aligned shift register,
        // and the following bypass bins are the remaining 15 bits of the
        // offset, MSB first, then the next stream bits.
        let data = [0xCA, 0x5A, 0xA5, 0x00];
        let mut d = ArithmeticDecoder::new(&data).unwrap();
        d.align_bypass();
        let expected = [
            1, 0, 0, 1, 0, 1, 0, 0, 1, 0, 1, 1, 0, 1, 0, // 0x4A5A, bits 14..0
            1, // 0xA5, bit 7
        ];
        for (i, &want) in expected.iter().enumerate() {
            assert_eq!(d.decode_bypass(), want, "aligned bypass bin {i}");
        }
        // Re-aligning during a bypass run is a no-op.
        d.align_bypass();
        assert_eq!(d.decode_bypass(), 0, "0xA5, bit 6");
    }

    /// Reading `coeff_abs_level_remaining` at once gives the same value and engine state as
    /// reading it bin by bin.
    #[test]
    fn short_remaining_matches_bins() {
        let mut seed = 0x2545_F491_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut long = 0;
        for _ in 0..500 {
            // Mostly ones, for long prefixes too.
            let data: Vec<u8> = (0..512).map(|_| (next() | next()) as u8).collect();
            let Ok(mut a) = ArithmeticDecoder::new(&data) else {
                continue;
            };
            for _ in 0..200 {
                // Between two values, the range changes.
                a.decode(&mut ContextModel {
                    state: (next() % 63) as u8,
                    mps: (next() & 1) as u8,
                });
                let rice = next() % 30;
                let mut b = a.clone();
                let prefix = b.decode_bypass_unary_capped(32);
                let extra = prefix.saturating_sub(3);
                let Some(got) = a.decode_short_remaining(rice, PEEK) else {
                    assert!(prefix + 1 + rice + extra > PEEK);
                    long += 1;
                    continue;
                };
                let suffix =
                    (0..rice + extra).fold(0, |v, _| (v << 1) | u32::from(b.decode_bypass()));
                let base = if prefix <= 3 {
                    prefix
                } else {
                    (1 << extra) + 2
                };
                assert_eq!(got, (base << rice) + suffix);
                assert_eq!(
                    (a.range, a.value, a.bits_needed, a.next),
                    (b.range, b.value, b.bits_needed, b.next)
                );
            }
        }
        assert!(long > 0);
    }

    #[test]
    fn packed_and_bypass_helpers_match_reference() {
        let mut seed = 0x9E37_79B9_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..500 {
            let data: Vec<u8> = (0..512).map(|_| next() as u8).collect();
            let Ok(mut a) = ArithmeticDecoder::new(&data) else {
                continue;
            };
            let mut b = a.clone();
            let mut ctxs: Vec<ContextModel> = (0..4)
                .map(|_| ContextModel {
                    state: (next() % 63) as u8,
                    mps: (next() & 1) as u8,
                })
                .collect();
            let mut packed: Vec<u8> = ctxs.iter().map(|m| m.pack()).collect();
            for _ in 0..80 {
                let i = (next() % 4) as usize;
                assert_eq!(
                    a.decode_packed(&mut packed[i]),
                    b.decode_reference(&mut ctxs[i])
                );
                assert_eq!(ContextModel::unpack(packed[i]), ctxs[i]);
                let n = next() % 33;
                let ref_bits =
                    (0..n).fold(0u32, |acc, _| (acc << 1) | u32::from(b.decode_bypass()));
                assert_eq!(a.decode_bypass_bits(n), ref_bits);
                assert_eq!(
                    (a.range, a.value, a.bits_needed, a.next),
                    (b.range, b.value, b.bits_needed, b.next)
                );
            }
            let mut c = b.clone();
            let max = 6;
            let got_u = c.decode_bypass_unary_capped(max);
            let mut ref_u = 0;
            while b.decode_bypass() == 1 {
                ref_u += 1;
                if ref_u > max {
                    break;
                }
            }
            assert_eq!(got_u, ref_u);
            assert_eq!(
                (c.range, c.value, c.bits_needed, c.next),
                (b.range, b.value, b.bits_needed, b.next)
            );
        }
    }

    /// `INV_RANGE` gives the exact quotient `v / r` for every `r in 256..=511` and every
    /// `0 <= v < (r << PEEK)`.
    #[test]
    fn inv_range_reciprocal_is_exact_across_all_ranges() {
        for r in 256u64..=511 {
            let inv = INV_RANGE[(r - 256) as usize];
            let rem = inv * r - (1u64 << 40);
            let v_max = (r << PEEK) - 1;
            assert!(
                v_max * rem < (1u64 << 40),
                "reciprocal overestimate too large for r={r}"
            );
            for q in [
                0u64,
                1,
                2,
                1 << (PEEK - 1),
                (1 << PEEK) - 2,
                (1 << PEEK) - 1,
            ] {
                for v in [q * r, q * r + r - 1] {
                    assert_eq!((v * inv) >> 40, v / r, "mismatch at r={r}, v={v}");
                }
            }
        }
    }

    #[test]
    fn decode_entry_matches_reference() {
        let mut seed = 0x517C_C1B7_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..500 {
            let data: Vec<u8> = (0..128).map(|_| next() as u8).collect();
            let Ok(mut a) = ArithmeticDecoder::new(&data) else {
                continue;
            };
            let mut b = a.clone();
            let mut ctx = ContextModel {
                state: (next() % 63) as u8,
                mps: (next() & 1) as u8,
            };
            let mut entry = ArithmeticDecoder::context_entry(ctx.pack());
            for _ in 0..200 {
                assert_eq!(a.decode_entry(&mut entry), b.decode_reference(&mut ctx));
                assert_eq!(
                    ContextModel::unpack(ArithmeticDecoder::entry_state_mps(entry)),
                    ctx
                );
                assert_eq!(
                    (a.range, a.value, a.bits_needed, a.next),
                    (b.range, b.value, b.bits_needed, b.next)
                );
            }
        }
    }
}
