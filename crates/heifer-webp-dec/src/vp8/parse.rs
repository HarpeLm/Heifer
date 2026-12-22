//! Modes and coefficients of the macroblocks (RFC 6386 §10, §11 and §13).

use std::sync::atomic::{AtomicU64, Ordering};

use super::bool_reader::BoolReader;
use super::header::{FilterStrength, Header, PositionProbs, Quantizer};
use super::recon::Progress;
use super::tables::{
    BlockMode, CHROMA_MODE_PROBS, LUMA_MODE_PROBS, SUB_MODE_PROBS, SubMode, ZIGZAG,
};
use super::transform::iwht;
use crate::Error;

/// Luma prediction of a macroblock.
#[derive(Clone, Copy)]
pub(super) enum Luma {
    Whole(BlockMode),
    Blocks([SubMode; 16]),
}

/// What reconstructing a macroblock needs, besides its coefficients.
#[derive(Clone, Copy)]
pub(super) struct Macroblock {
    /// Read from its own partition ahead of the coefficients, like the modes.
    segment: usize,
    /// Whether the macroblock has no coefficients at all.
    skip: bool,
    pub(super) luma: Luma,
    pub(super) chroma: BlockMode,
    /// Bit `i`: block `i` (16 luma, 4 U, then 4 V) has 16 coefficients in the row's list.
    pub(super) full: u32,
    /// Bit `i`: block `i` has only its DC coefficient there.
    pub(super) dc_only: u32,
    pub(super) filter: FilterStrength,
    /// Whether the loop filter also runs on the edges inside the macroblock.
    pub(super) filter_inside: bool,
}

/// The parsed macroblocks of a row, recycled from one row to another.
pub(super) struct Row {
    pub(super) macroblocks: Vec<Macroblock>,
    /// Dequantized coefficients of the blocks that have some, one after the other.
    pub(super) coeffs: Vec<i16>,
}

impl Row {
    pub(super) fn new(mb_width: usize) -> Self {
        let empty = Macroblock {
            segment: 0,
            skip: true,
            luma: Luma::Whole(BlockMode::Dc),
            chroma: BlockMode::Dc,
            full: 0,
            dc_only: 0,
            filter: FilterStrength::default(),
            filter_inside: false,
        };
        Self {
            macroblocks: vec![empty; mb_width],
            // One more block: each is written before knowing whether it is kept.
            coeffs: vec![0; mb_width * 384 + 16],
        }
    }
}

/// Which blocks next to a macroblock have coefficients, one byte (0 or 1) per block.
#[derive(Clone, Copy, Default)]
struct NonZero {
    luma: [u8; 4],
    chroma: [[u8; 2]; 2],
    second: u8,
}

impl NonZero {
    /// A macroblock without coefficients. Its second-order block, if it has none by nature, leaves
    /// the context as it was.
    fn clear(&mut self, has_second: bool) {
        *self = Self {
            second: if has_second { 0 } else { self.second },
            ..Self::default()
        };
    }

    /// One byte per block, except that the second-order one shares the last byte.
    fn pack(self) -> u64 {
        let [[u0, u1], [v0, v1]] = self.chroma;
        let [y0, y1, y2, y3] = self.luma;
        u64::from_le_bytes([y0, y1, y2, y3, u0, u1, v0, v1 | self.second << 1])
    }

    fn unpack(packed: u64) -> Self {
        let [y0, y1, y2, y3, u0, u1, v0, last] = packed.to_le_bytes();
        Self {
            luma: [y0, y1, y2, y3],
            chroma: [[u0, u1], [v0, last & 1]],
            second: last >> 1,
        }
    }
}

/// What a row of macroblocks tells the next one, which may be read by another thread. Reused for a
/// later row once the next one is done.
pub(super) struct Contexts {
    packed: Vec<AtomicU64>,
    progress: Progress,
}

impl Contexts {
    pub(super) fn new(mb_width: usize) -> Self {
        Self {
            packed: std::iter::repeat_with(AtomicU64::default)
                .take(mb_width)
                .collect(),
            progress: Progress::default(),
        }
    }
}

/// Parses the first partition, which can run ahead of the coefficients.
pub(super) struct ModeParser<'a> {
    reader: BoolReader<'a>,
    segment_probs: Option<[u8; 3]>,
    skip_prob: Option<u8>,
    /// Modes of the 4×4 blocks above, over the whole width.
    above: Vec<[SubMode; 4]>,
}

/// Parses the token partitions.
pub(super) struct TokenParser {
    probs: Box<[PositionProbs; 4]>,
    quantizers: [Quantizer; 4],
    filters: [[FilterStrength; 2]; 4],
}

/// The parsers of what follows `header`, and the token partitions.
pub(super) fn parsers(header: Header<'_>) -> (ModeParser<'_>, TokenParser, Vec<BoolReader<'_>>) {
    let mb_width = header.width.div_ceil(16);
    let modes = ModeParser {
        reader: header.modes,
        segment_probs: header.segment_probs,
        skip_prob: header.skip_prob,
        above: vec![[SubMode::Dc; 4]; mb_width],
    };
    let tokens = TokenParser {
        probs: header.probs,
        quantizers: header.quantizers,
        filters: header.filters,
    };
    (modes, tokens, header.tokens)
}

impl ModeParser<'_> {
    /// Reads the modes of the next row of macroblocks (§10 and §11).
    pub(super) fn parse_row(&mut self, row: &mut Row) -> Result<(), Error> {
        // A local copy stays in registers.
        let mut r = self.reader;
        let mut left = [SubMode::Dc; 4];
        for (mb, above) in row.macroblocks.iter_mut().zip(&mut self.above) {
            mb.segment = match self.segment_probs {
                None => 0,
                Some(probs) if r.bool(probs[0]) => 2 + usize::from(r.bool(probs[2])),
                Some(probs) => usize::from(r.bool(probs[1])),
            };
            mb.skip = self.skip_prob.is_some_and(|prob| r.bool(prob));
            mb.luma = luma_modes(&mut r, above, &mut left);
            mb.chroma = chroma_mode(&mut r);
        }
        self.reader = r;
        if r.past_end() {
            return Err(Error::UnexpectedEof);
        }
        Ok(())
    }
}

impl TokenParser {
    /// Reads the coefficients of the row of macroblocks `mb_y`, whose modes are read, from its
    /// partition (§13). `above` comes from the previous row, and `below` is for the next one. Stops
    /// early if `stopped`, polled while waiting for the previous row, says so.
    pub(super) fn parse_row(
        &self,
        reader: &mut BoolReader<'_>,
        mb_y: usize,
        row: &mut Row,
        above: Option<&Contexts>,
        below: &Contexts,
        stopped: impl Fn() -> bool,
    ) -> Result<(), Error> {
        let mut residual = Residual {
            r: *reader,
            coeffs: &mut row.coeffs,
            used: 0,
            full: 0,
            dc_only: 0,
        };
        let mb_width = row.macroblocks.len();
        let mut left = NonZero::default();
        let mut above_done = 0;
        for (x, mb) in row.macroblocks.iter_mut().enumerate() {
            let mut blocks_above = NonZero::default();
            if let Some(above) = above {
                let needed = (mb_y - 1) * mb_width + x + 1;
                if above_done < needed {
                    let Some(done) = above.progress.wait_for(needed, &stopped) else {
                        return Ok(());
                    };
                    above_done = done;
                }
                blocks_above = NonZero::unpack(above.packed[x].load(Ordering::Relaxed));
            }
            let has_second = matches!(mb.luma, Luma::Whole(_));
            (residual.full, residual.dc_only) = (0, 0);
            if mb.skip {
                blocks_above.clear(has_second);
                left.clear(has_second);
            } else {
                let quantizer = &self.quantizers[mb.segment];
                residual.parse(
                    &self.probs,
                    quantizer,
                    has_second,
                    &mut blocks_above,
                    &mut left,
                );
            }
            below.packed[x].store(blocks_above.pack(), Ordering::Relaxed);
            below.progress.publish(mb_y * mb_width + x + 1);
            (mb.full, mb.dc_only) = (residual.full, residual.dc_only);
            mb.filter = self.filters[mb.segment][usize::from(!has_second)];
            mb.filter_inside = !has_second || mb.full | mb.dc_only != 0;
        }
        *reader = residual.r;
        if residual.r.past_end() {
            return Err(Error::UnexpectedEof);
        }
        Ok(())
    }
}

/// Reads the luma modes, and updates those of the neighbouring blocks (§11.2 and §11.3).
fn luma_modes(r: &mut BoolReader<'_>, above: &mut [SubMode; 4], left: &mut [SubMode; 4]) -> Luma {
    if r.bool(LUMA_MODE_PROBS[0]) {
        let mode = match r.bool(LUMA_MODE_PROBS[1]) {
            false if r.bool(LUMA_MODE_PROBS[2]) => BlockMode::V,
            false => BlockMode::Dc,
            true if r.bool(LUMA_MODE_PROBS[3]) => BlockMode::Tm,
            true => BlockMode::H,
        };
        *above = [mode.as_sub_mode(); 4];
        *left = *above;
        return Luma::Whole(mode);
    }
    let mut modes = [SubMode::Dc; 16];
    for (modes, left) in modes.chunks_exact_mut(4).zip(left) {
        for (mode, above) in modes.iter_mut().zip(above.iter_mut()) {
            *mode = sub_mode(r, &SUB_MODE_PROBS[*above as usize][*left as usize]);
            (*above, *left) = (*mode, *mode);
        }
    }
    Luma::Blocks(modes)
}

/// The tree of §11.2 for 4×4 blocks.
#[inline]
fn sub_mode(r: &mut BoolReader<'_>, probs: &[u8; 9]) -> SubMode {
    r.refill();
    if !r.bool_loaded(probs[0]) {
        SubMode::Dc
    } else if !r.bool_loaded(probs[1]) {
        SubMode::Tm
    } else if !r.bool_loaded(probs[2]) {
        SubMode::Ve
    } else if !r.bool_loaded(probs[3]) {
        if !r.bool_loaded(probs[4]) {
            SubMode::He
        } else if !r.bool_loaded(probs[5]) {
            SubMode::Rd
        } else {
            SubMode::Vr
        }
    } else if !r.bool_loaded(probs[6]) {
        SubMode::Ld
    } else if !r.bool_loaded(probs[7]) {
        SubMode::Vl
    } else if !r.bool_loaded(probs[8]) {
        SubMode::Hd
    } else {
        SubMode::Hu
    }
}

fn chroma_mode(r: &mut BoolReader<'_>) -> BlockMode {
    if !r.bool(CHROMA_MODE_PROBS[0]) {
        BlockMode::Dc
    } else if !r.bool(CHROMA_MODE_PROBS[1]) {
        BlockMode::V
    } else if !r.bool(CHROMA_MODE_PROBS[2]) {
        BlockMode::H
    } else {
        BlockMode::Tm
    }
}

/// The coefficients of a row while they are read.
struct Residual<'r, 'a> {
    r: BoolReader<'a>,
    /// Where the coefficients go, and how many are there.
    coeffs: &'r mut [i16],
    used: usize,
    /// Like in the current [`Macroblock`].
    full: u32,
    dc_only: u32,
}

impl Residual<'_, '_> {
    #[inline(always)]
    fn parse(
        &mut self,
        probs: &[PositionProbs; 4],
        quantizer: &Quantizer,
        has_second: bool,
        above: &mut NonZero,
        left: &mut NonZero,
    ) {
        let mut luma_dc = [0; 16];
        let (luma_probs, first) = if has_second {
            let p = &probs[1][0][usize::from((above.second + left.second).min(2))];
            self.r.refill();
            let coded = self.r.bool_loaded(p[0]);
            above.second = u8::from(coded);
            left.second = above.second;
            if coded {
                let mut second = [0; 16];
                tokens(&mut self.r, &probs[1], p, 0, quantizer.luma_dc, &mut second);
                luma_dc = iwht(&second);
            }
            (&probs[0], 1)
        } else {
            (&probs[3], 0)
        };
        for (y, left) in left.luma.iter_mut().enumerate() {
            for (x, above) in above.luma.iter_mut().enumerate() {
                let i = y * 4 + x;
                let context = *above + *left;
                *above = self.block(i, luma_dc[i], luma_probs, context, first, quantizer.luma);
                *left = *above;
            }
        }
        for (plane, (above, left)) in above.chroma.iter_mut().zip(&mut left.chroma).enumerate() {
            for (y, left) in left.iter_mut().enumerate() {
                for (x, above) in above.iter_mut().enumerate() {
                    let i = 16 + plane * 4 + y * 2 + x;
                    let context = *above + *left;
                    *above = self.block(i, 0, &probs[2], context, 0, quantizer.chroma);
                    *left = *above;
                }
            }
        }
    }

    /// Reads block `i`. Returns 1 if it has coded coefficients, else 0.
    #[inline(always)]
    fn block(
        &mut self,
        i: usize,
        dc: i16,
        probs: &PositionProbs,
        context: u8,
        first: usize,
        quantizer: [i32; 2],
    ) -> u8 {
        let p = &probs[first][usize::from(context.min(2))];
        self.r.refill();
        if !self.r.bool_loaded(p[0]) {
            if dc != 0 {
                self.coeffs[self.used] = dc;
                self.dc_only |= 1 << i;
                self.used += 1;
            }
            return 0;
        }
        let Some(out) = self.coeffs[self.used..].first_chunk_mut::<16>() else {
            return 0;
        };
        *out = [0; 16];
        out[0] = dc;
        let end = tokens(&mut self.r, probs, p, first, quantizer, out);
        if end > 1 {
            self.full |= 1 << i;
            self.used += 16;
        } else if out[0] != 0 {
            self.dc_only |= 1 << i;
            self.used += 1;
        }
        1
    }
}

/// Extra bits of the token categories 3 to 6, and the smallest value of each (§13.2).
const LARGE_CATEGORIES: [(i32, &[u8]); 4] = [
    (11, &[173, 148, 140]),
    (19, &[176, 155, 140, 135]),
    (35, &[180, 157, 141, 134, 130]),
    (67, &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129]),
];

/// Reads the tokens of a block from position `n`, and writes the dequantized coefficients in raster
/// order. The block is not empty: the caller has read the first bool of `p`, the probabilities of
/// the first token. Returns the position after the last token.
#[inline(always)]
fn tokens<'p>(
    r: &mut BoolReader<'_>,
    probs: &'p PositionProbs,
    mut p: &'p [u8; 11],
    mut n: usize,
    quantizer: [i32; 2],
    out: &mut [i16; 16],
) -> usize {
    loop {
        // No end of block after a zero.
        while !r.bool_loaded(p[1]) {
            n += 1;
            if n >= 16 {
                return 16;
            }
            p = &probs[n][0];
            r.ensure(3);
        }
        let next = &probs[n + 1];
        let value = if !r.bool_loaded(p[2]) {
            p = &next[1];
            1
        } else {
            let value = large_value(r, p);
            p = &next[2];
            value
        };
        let value = r.signed_loaded(value) * quantizer[usize::from(n > 0)];
        // A corrupt stream can overflow: like libwebp, keep the low bits.
        out[usize::from(ZIGZAG[n])] = value as i16;
        n += 1;
        if n == 16 {
            return 16;
        }
        r.refill();
        if !r.bool_loaded(p[0]) {
            return n;
        }
    }
}

/// Reads the rest of a token that is at least 2, and leaves enough bits for its sign.
#[inline(always)]
fn large_value(r: &mut BoolReader<'_>, p: &[u8; 11]) -> i32 {
    r.ensure(6);
    if !r.bool_loaded(p[3]) {
        if !r.bool_loaded(p[4]) {
            2
        } else {
            3 + i32::from(r.bool_loaded(p[5]))
        }
    } else if !r.bool_loaded(p[6]) {
        if !r.bool_loaded(p[7]) {
            5 + i32::from(r.bool_loaded(159))
        } else {
            let high = i32::from(r.bool_loaded(165));
            7 + 2 * high + i32::from(r.bool_loaded(145))
        }
    } else {
        let high = usize::from(r.bool_loaded(p[8]));
        let low = usize::from(r.bool_loaded(p[9 + high]));
        let (base, extra) = LARGE_CATEGORIES[2 * high + low];
        let extra = extra
            .iter()
            .fold(0, |v, &prob| 2 * v + i32::from(r.bool(prob)));
        r.refill();
        base + extra
    }
}
