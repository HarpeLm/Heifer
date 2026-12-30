//! The palette mode of screen content coding (§7.3.8.13): a coding unit whose samples are entries
//! of a small table of colours, or coded one by one.

use super::{PaletteSamples, Parser, Sink, TransformBlock};
use crate::Error;
use crate::contexts::ctx;

/// The colour of a palette entry: Y, Cb and Cr.
pub(super) type Colour = [u16; 3];

/// Samples of a coding unit, at most: palettes stop at the size of a transform block.
const SAMPLES: usize = 32 * 32;

/// The place of position `pos` of the traverse scan (§6.5.8) in a block of `n`×`n` samples: a row
/// from left to right, the next one from right to left.
fn place(pos: usize, n: usize) -> usize {
    let (y, x) = (pos / n, pos % n);
    y * n + if y % 2 == 0 { x } else { n - 1 - x }
}

impl Parser<'_, '_> {
    /// The palette predictor at the start of a slice, of a tile and of some rows of CTBs
    /// (§9.3.2.3).
    pub(super) fn reset_palette_predictor(&mut self) {
        self.palette_predictor.clear();
        if let Some(palette) = &self.sps.scc_extension.palette {
            let own = self.pps.scc_extension.palette_initializers.as_ref();
            let entries = own.unwrap_or(&palette.initializers);
            self.palette_predictor.extend_from_slice(entries);
        }
    }

    /// A value of 0 to `c_max`, 1 at least, in truncated binary (§9.3.3.6).
    fn truncated_binary(&mut self, c_max: u32) -> u32 {
        let k = (c_max + 1).ilog2();
        let short = (1 << (k + 1)) - (c_max + 1);
        let v = self.engine.decode_bypass_bits(k);
        if v < short {
            v
        } else {
            (v << 1 | u32::from(self.bypass())) - short
        }
    }

    /// The new entries of a palette: which ones of the predictor are used again, then the others.
    /// The predictor is changed for the next palette (8-79).
    fn palette_entries(
        &mut self,
        max_size: usize,
        max_predictor: usize,
    ) -> Result<Vec<Colour>, Error> {
        let mut palette: Vec<Colour> = Vec::with_capacity(max_size);
        let mut left: Vec<Colour> = Vec::new();
        let mut next = 0;
        while next < self.palette_predictor.len() && palette.len() < max_size {
            // palette_predictor_run: 1 ends the list, more skips that many entries less one.
            let run = self.eg_bypass(0)? as usize;
            if run == 1 {
                break;
            }
            let used = next.saturating_add(run.saturating_sub(1));
            let entry = *(self.palette_predictor.get(used))
                .ok_or(Error::Invalid("palette_predictor_run out of range"))?;
            left.extend_from_slice(&self.palette_predictor[next..used]);
            palette.push(entry);
            next = used + 1;
        }
        left.extend_from_slice(&self.palette_predictor[next..]);
        if palette.len() < max_size {
            let first = palette.len();
            let new = self.eg_bypass(0)? as usize;
            if new > max_size - first {
                return Err(Error::Invalid("num_signalled_palette_entries out of range"));
            }
            palette.resize(first + new, [0; 3]);
            let depths = [self.sps.bit_depth_luma, self.sps.bit_depth_chroma];
            let comps = if self.sps.chroma_array_type() == 0 {
                1
            } else {
                3
            };
            for c in 0..comps {
                for entry in &mut palette[first..] {
                    let bits = u32::from(depths[usize::from(c > 0)]);
                    entry[c] = self.engine.decode_bypass_bits(bits) as u16;
                }
            }
        }
        self.palette_predictor.clear();
        self.palette_predictor.extend_from_slice(&palette);
        self.palette_predictor.append(&mut left);
        self.palette_predictor.truncate(max_predictor);
        Ok(palette)
    }

    /// `PaletteRunMinus1`, `max` at most, from the prefix and the suffix (7-85, 7-86).
    fn palette_run(&mut self, copy_above: bool, idx_idc: u32, max: usize) -> usize {
        let max = max as u32;
        let first = match idx_idc {
            0 => 0,
            1 | 2 => 1,
            _ => 2,
        };
        let contexts = if copy_above {
            [5, 6, 6, 7, 7]
        } else {
            [first, 3, 3, 4, 4]
        };
        let c_max = max.ilog2() + 1;
        let mut prefix = 0;
        while prefix < c_max {
            let bin = match contexts.get(prefix as usize) {
                Some(inc) => self.flag(ctx::PALETTE_RUN_PREFIX + inc),
                None => self.bypass() == 1,
            };
            if !bin {
                break;
            }
            prefix += 1;
        }
        if prefix < 2 {
            return prefix as usize;
        }
        let offset = 1u32 << (prefix - 1);
        let last = (max - offset).min(offset - 1);
        let suffix = if last > 0 {
            self.truncated_binary(last)
        } else {
            0
        };
        (offset + suffix) as usize
    }

    /// The index of each sample of a block of `n`×`n`, in the first values of `map`, before
    /// `palette_transpose_flag`, which is returned. `max_index` is `MaxPaletteIndex`.
    fn palette_indices(
        &mut self,
        n: usize,
        max_index: usize,
        escape: bool,
        map: &mut [u8; SAMPLES],
    ) -> Result<bool, Error> {
        let total = n * n;
        let (mut idc, mut final_copy, mut transpose) = (vec![0], false, false);
        if max_index > 0 {
            let rice = 3 + ((max_index as u32 + 1) >> 3);
            let engine = self.engine.clone();
            let (engine, count) = Self::coeff_abs_level_remaining(engine, rice, None);
            self.engine = engine;
            let count = count? as usize + 1;
            if count > total {
                return Err(Error::Invalid("num_palette_indices_minus1 out of range"));
            }
            idc.resize(count, 0);
            for (i, v) in idc.iter_mut().enumerate() {
                let c_max = max_index - usize::from(i > 0);
                if c_max > 0 {
                    *v = self.truncated_binary(c_max as u32);
                }
            }
            final_copy = self.flag(ctx::COPY_ABOVE_PALETTE_INDICES_FLAG);
            transpose = self.flag(ctx::PALETTE_TRANSPOSE_FLAG);
        }
        if escape {
            self.delta_qp()?;
            if !self.cu_transquant_bypass {
                self.chroma_qp_offset();
            }
        }
        let (mut pos, mut used, mut copied) = (0, 0, false);
        while pos < total {
            let at = place(pos, n);
            let remaining = idc.len() - used;
            let copy = max_index > 0
                && pos >= n
                && !copied
                && if remaining > 0 && pos < total - 1 {
                    self.flag(ctx::COPY_ABOVE_PALETTE_INDICES_FLAG)
                } else {
                    remaining == 0
                };
            let (mut index, mut coded) = (0, 0);
            if !copy {
                coded = *idc
                    .get(used)
                    .ok_or(Error::Invalid("a palette run without an index"))?;
                used += 1;
                index = coded as u8;
                if max_index > 0 && pos > 0 {
                    // The index cannot be the one that would have made the last run longer.
                    let other = if copied { at - n } else { place(pos - 1, n) };
                    index += u8::from(index >= map[other]);
                }
            }
            let (left, remaining) = (total - pos - 1, idc.len() - used);
            let mut run = left;
            if max_index > 0 && (remaining > 0 || copy != final_copy) {
                let max = left
                    .checked_sub(remaining + usize::from(final_copy))
                    .ok_or(Error::Invalid("palette runs longer than the block"))?;
                run = if max > 0 {
                    self.palette_run(copy, coded, max)
                } else {
                    0
                };
            }
            for pos in pos..=pos + run {
                let at = place(pos, n);
                map[at] = if copy { map[at - n] } else { index };
            }
            pos += run + 1;
            copied = copy;
        }
        Ok(transpose)
    }

    /// `palette_coding()`: reads a coding unit and emits its samples.
    #[inline(never)]
    pub(super) fn palette_coding(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        sink: &mut impl Sink,
    ) -> Result<(), Error> {
        let Some(mode) = &self.sps.scc_extension.palette else {
            return Err(Error::Invalid("palette mode is not enabled"));
        };
        let limits = (mode.max_size, mode.max_predictor_size);
        let palette = self.palette_entries(usize::from(limits.0), usize::from(limits.1))?;
        // palette_escape_val_present_flag
        let escape = palette.is_empty() || self.bypass() == 1;
        let max_index = palette.len() + usize::from(escape) - 1;
        let n = 1usize << log2_size;
        let mut map = [0u8; SAMPLES];
        let transpose = self.palette_indices(n, max_index, escape, &mut map)?;
        let is_escape = |index: u8| escape && usize::from(index) == max_index;

        let chroma_type = self.sps.chroma_array_type();
        let bypass = self.cu_transquant_bypass;
        let mut values = [0u32; SAMPLES];
        let mut coded = [false; SAMPLES];
        for c in 0..if chroma_type == 0 { 1 } else { 3 } {
            let (depth, (sw, sh)) = if c == 0 {
                (self.sps.bit_depth_luma, (1, 1))
            } else {
                (self.sps.bit_depth_chroma, self.sps.chroma_subsampling())
            };
            let (sw, sh) = (sw as usize, sh as usize);
            // How far apart the samples of this component are in the map.
            let (step_x, step_y) = if transpose { (sh, sw) } else { (sw, sh) };
            let (width, height) = (n / sw, n / sh);
            if escape {
                for at in (0..n * n).map(|pos| place(pos, n)) {
                    let (x, y) = (at % n, at / n);
                    if !is_escape(map[at]) || x % step_x != 0 || y % step_y != 0 {
                        continue;
                    }
                    let value = if bypass {
                        self.engine.decode_bypass_bits(u32::from(depth))
                    } else {
                        self.eg_bypass(3)?
                    };
                    if value >> (depth + 1) != 0 {
                        return Err(Error::Invalid("palette_escape_val out of range"));
                    }
                    let (x, y) = (x / step_x, y / step_y);
                    let (x, y) = if transpose { (y, x) } else { (x, y) };
                    values[y * width + x] = value;
                }
            }
            for i in 0..width * height {
                let (x, y) = (i % width * sw, i / width * sh);
                let index = map[if transpose { x * n + y } else { y * n + x }];
                coded[i] = is_escape(index);
                if !coded[i] {
                    values[i] = u32::from(palette[usize::from(index)][c]);
                }
            }
            let tb = TransformBlock {
                c_idx: c as u8,
                x: x0 / sw as u32,
                y: y0 / sh as u32,
                log2_size,
                intra_mode: 1,
                inter: false,
                qp_y: self.current_qp_y(),
                cu_qp_offset: [0, self.cu_qp_offset.0, self.cu_qp_offset.1][c],
                res_scale_val: 0,
                coeffs: None,
                scaled: false,
                coeff_bounds: (0, 0),
                transform_skip: false,
                transquant_bypass: bypass,
                explicit_rdpcm: None,
            };
            let samples = PaletteSamples {
                width,
                values: &values[..width * height],
                coded: &coded[..width * height],
            };
            sink.palette(&tb, &samples);
        }
        Ok(())
    }
}
