//! Reconstruction and loop filtering of a row of macroblocks.
//!
//! Rows are worked on in parallel, each one two macroblocks behind the row above. What a row needs
//! from the one above goes through a [`Border`]: the last line before filtering, for prediction,
//! and the last 4 lines after filtering, which the row filters again along its top edge.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::filter::{self, Edges, RowPixels};
use super::parse::{Luma, Macroblock, Row};
use super::predict::{chroma8, luma4, luma16};
use super::transform::{idct_add, idct_dc_add};

/// Lines of the row above that the filter of a row changes or reads.
pub(super) const OVERLAP: usize = 4;

/// Layout of the pixels of the macroblock being predicted: luma, then U and V side by side, each
/// with the line above and the column to the left.
const STRIDE: usize = 32;
const LUMA: usize = STRIDE + 1;
const CHROMA: [usize; 2] = [18 * STRIDE + 1, 18 * STRIDE + 17];
const WORK_LEN: usize = 26 * STRIDE;

/// The bottom of a macroblock, written by its row and read by the row below. Plain memory accesses
/// would do, as `progress` orders them, but only atomics can say so without `unsafe`.
#[derive(Default)]
struct BorderBlock {
    /// Last line before the loop filter: 16 luma pixels, 8 U, 8 V.
    unfiltered: [AtomicU64; 4],
    /// Last 4 lines after the loop filter, in the same order.
    filtered: [[AtomicU64; 4]; OVERLAP],
}

/// The bottom of a row of macroblocks. Reused for a later row once the row below is done.
pub(super) struct Border {
    blocks: Vec<BorderBlock>,
    /// Steps done since the first row, `mb_width` per row: it only grows, whatever row uses it.
    progress: AtomicUsize,
}

impl Border {
    pub(super) fn new(mb_width: usize) -> Self {
        Self {
            blocks: std::iter::repeat_with(BorderBlock::default)
                .take(mb_width)
                .collect(),
            progress: AtomicUsize::new(0),
        }
    }
}

fn store(to: &AtomicU64, px: &[u8]) {
    to.store(
        u64::from_le_bytes(*px.first_chunk().expect("8 pixels")),
        Ordering::Relaxed,
    );
}

fn load(px: &mut [u8], from: &AtomicU64) {
    px[..8].copy_from_slice(&from.load(Ordering::Relaxed).to_le_bytes());
}

/// The picture lines a row of macroblocks writes once they are final: from 4 lines (luma and
/// chroma) above its own to 4 lines before its end.
pub(super) struct Band<'p> {
    pub(super) planes: [&'p mut [u8]; 3],
    /// Picture width in luma and in chroma pixels.
    pub(super) widths: [usize; 2],
}

/// What reconstructing a row needs to know about the picture and the rows around.
pub(super) struct RowContext<'b> {
    pub(super) mb_y: usize,
    pub(super) mb_width: usize,
    pub(super) simple_filter: bool,
    /// Bottom of the row above: `None` for the first row.
    pub(super) above: Option<&'b Border>,
    /// Bottom of this row, to fill.
    pub(super) below: &'b Border,
}

/// Buffers of a thread that reconstructs rows.
pub(super) struct Reconstructor {
    work: [u8; WORK_LEN],
    /// The row, after the 4 lines above it, and after 1 macroblock of padding on the left.
    planes: [Vec<u8>; 3],
    strides: [usize; 2],
}

impl Reconstructor {
    pub(super) fn new(mb_width: usize) -> Self {
        let strides = [(mb_width + 1) * 16, (mb_width + 1) * 8];
        let chroma = vec![0; strides[1] * (OVERLAP + 8)];
        Self {
            work: [0; WORK_LEN],
            planes: [vec![0; strides[0] * (OVERLAP + 16)], chroma.clone(), chroma],
            strides,
        }
    }

    /// Reconstructs and filters `row`, and writes the lines that are final to `band`. `stopped`
    /// is polled while waiting for the row above; returns early if it says so.
    pub(super) fn row(
        &mut self,
        ctx: &RowContext<'_>,
        row: &Row,
        band: Band<'_>,
        stopped: impl Fn() -> bool,
    ) {
        let mut coeffs = &row.coeffs[..];
        let mut above_done = 0;
        for (x, mb) in row.macroblocks.iter().enumerate() {
            if let Some(above) = ctx.above {
                // The pixels above and to the right, and the filtered bottom of the block above,
                // which its right neighbour changes.
                let needed = (ctx.mb_y - 1) * ctx.mb_width + (x + 2).min(ctx.mb_width);
                let mut spins = 0;
                while above_done < needed {
                    above_done = above.progress.load(Ordering::Acquire);
                    if above_done < needed {
                        if stopped() {
                            return;
                        }
                        spins += 1;
                        if spins < 200 {
                            std::hint::spin_loop();
                        } else {
                            std::thread::yield_now();
                        }
                    }
                }
            }
            self.load_edges(ctx, x);
            coeffs = self.reconstruct(mb, coeffs, x > 0, ctx.mb_y > 0);
            self.finish(ctx, x, mb);
            ctx.below
                .progress
                .store(ctx.mb_y * ctx.mb_width + x + 1, Ordering::Release);
        }
        self.write(ctx.mb_y, band);
    }

    /// Prepares the pixels around macroblock `x` for its prediction.
    fn load_edges(&mut self, ctx: &RowContext<'_>, x: usize) {
        let work = &mut self.work;
        // Left: the last column of the previous macroblock, still unfiltered in `work`.
        if x == 0 {
            for y in 0..17 {
                work[y * STRIDE] = 129;
            }
            for y in 17..26 {
                work[y * STRIDE] = 129;
                work[y * STRIDE + 16] = 129;
            }
        } else {
            for y in 0..17 {
                work[y * STRIDE] = work[y * STRIDE + 16];
            }
            for y in 17..26 {
                work[y * STRIDE] = work[y * STRIDE + 8];
                work[y * STRIDE + 16] = work[y * STRIDE + 24];
            }
        }
        // Above.
        let Some(above) = ctx.above else {
            work[..STRIDE].fill(127);
            work[17 * STRIDE..18 * STRIDE].fill(127);
            return;
        };
        let [luma0, luma1, u, v] = &above.blocks[x].unfiltered;
        load(&mut work[1..], luma0);
        load(&mut work[9..], luma1);
        load(&mut work[17 * STRIDE + 1..], u);
        load(&mut work[17 * STRIDE + 17..], v);
        // The 4×4 modes also read 4 pixels above and to the right.
        match above.blocks.get(x + 1) {
            Some(next) => load(&mut work[17..], &next.unfiltered[0]),
            None => {
                let last = work[16];
                work[17..21].fill(last);
            }
        }
    }

    /// Predicts `mb` and adds its residual. Returns the coefficients of the next macroblocks.
    fn reconstruct<'c>(
        &mut self,
        mb: &Macroblock,
        mut coeffs: &'c [i16],
        has_left: bool,
        has_above: bool,
    ) -> &'c [i16] {
        let work = &mut self.work;
        let mut add_residual = |work: &mut [u8; WORK_LEN], i: usize, pos: usize| {
            if mb.full >> i & 1 != 0 {
                let (block, rest) = coeffs.split_first_chunk().expect("a parsed block");
                idct_add(block, work, pos, STRIDE);
                coeffs = rest;
            } else if mb.dc_only >> i & 1 != 0 {
                idct_dc_add(coeffs[0], work, pos, STRIDE);
                coeffs = &coeffs[1..];
            }
        };
        let luma_pos = |i: usize| LUMA + (i / 4) * 4 * STRIDE + (i % 4) * 4;
        match &mb.luma {
            Luma::Whole(mode) => {
                luma16(work, LUMA, STRIDE, *mode, has_above, has_left);
                for i in 0..16 {
                    add_residual(work, i, luma_pos(i));
                }
            }
            Luma::Blocks(modes) => {
                // The blocks of the right column all use the pixels above the next macroblock:
                // those to their own right are not decoded yet.
                for y in [4, 8, 12] {
                    work.copy_within(17..21, y * STRIDE + 17);
                }
                for (i, &mode) in modes.iter().enumerate() {
                    luma4(work, luma_pos(i), STRIDE, mode);
                    add_residual(work, i, luma_pos(i));
                }
            }
        }
        for (plane, pos) in CHROMA.into_iter().enumerate() {
            chroma8(work, pos, STRIDE, mb.chroma, has_above, has_left);
            for i in 0..4 {
                let block = pos + (i / 2) * 4 * STRIDE + (i % 2) * 4;
                add_residual(work, 16 + plane * 4 + i, block);
            }
        }
        coeffs
    }

    /// Copies the reconstructed macroblock `x` to the row, filters it, and publishes the pixels
    /// that the row below needs.
    fn finish(&mut self, ctx: &RowContext<'_>, x: usize, mb: &Macroblock) {
        let work = &self.work;
        let [luma_stride, chroma_stride] = self.strides;
        let (luma_x, chroma_x) = ((x + 1) * 16, (x + 1) * 8);
        let luma_pos = OVERLAP * luma_stride + luma_x;
        let chroma_pos = OVERLAP * chroma_stride + chroma_x;
        let [luma, u, v] = &mut self.planes;
        for y in 0..16 {
            luma[luma_pos + y * luma_stride..][..16]
                .copy_from_slice(&work[LUMA + y * STRIDE..][..16]);
        }
        for (plane, from) in [&mut *u, &mut *v].into_iter().zip(CHROMA) {
            for y in 0..8 {
                plane[chroma_pos + y * chroma_stride..][..8]
                    .copy_from_slice(&work[from + y * STRIDE..][..8]);
            }
        }

        let [luma0, luma1, below_u, below_v] = &ctx.below.blocks[x].unfiltered;
        store(luma0, &work[LUMA + 15 * STRIDE..]);
        store(luma1, &work[LUMA + 15 * STRIDE + 8..]);
        store(below_u, &work[CHROMA[0] + 7 * STRIDE..]);
        store(below_v, &work[CHROMA[1] + 7 * STRIDE..]);

        if let Some(above) = ctx.above {
            for (y, line) in above.blocks[x].filtered.iter().enumerate() {
                let start = y * luma_stride + luma_x;
                load(&mut luma[start..], &line[0]);
                load(&mut luma[start + 8..], &line[1]);
                load(&mut u[y * chroma_stride + chroma_x..], &line[2]);
                load(&mut v[y * chroma_stride + chroma_x..], &line[3]);
            }
        }
        let edges = Edges {
            left: x > 0,
            top: ctx.mb_y > 0,
            inside: mb.filter_inside,
        };
        let mut px = RowPixels {
            luma,
            chroma: [u, v],
            luma_stride,
            chroma_stride,
        };
        filter::macroblock(
            &mut px,
            luma_pos,
            chroma_pos,
            ctx.simple_filter,
            mb.filter,
            edges,
        );

        // The next macroblock still changes the right of this one: only the previous is final.
        let last = (x + 1 == ctx.mb_width).then_some(x);
        for x in x.checked_sub(1).into_iter().chain(last) {
            let (luma_x, chroma_x) = ((x + 1) * 16, (x + 1) * 8);
            for (y, line) in ctx.below.blocks[x].filtered.iter().enumerate() {
                let start = (16 + y) * luma_stride + luma_x;
                store(&line[0], &px.luma[start..]);
                store(&line[1], &px.luma[start + 8..]);
                let start = (8 + y) * chroma_stride + chroma_x;
                store(&line[2], &px.chroma[0][start..]);
                store(&line[3], &px.chroma[1][start..]);
            }
        }
    }

    /// Writes the final lines of the row to the picture, without the padding.
    fn write(&self, mb_y: usize, band: Band<'_>) {
        let skipped = if mb_y == 0 { OVERLAP } else { 0 };
        for (i, (plane, out)) in self.planes.iter().zip(band.planes).enumerate() {
            let (stride, width) = (self.strides[i.min(1)], band.widths[i.min(1)]);
            let padding = [16, 8][i.min(1)];
            for (line, out) in (plane.chunks_exact(stride).skip(skipped)).zip(out.chunks_mut(width))
            {
                out.copy_from_slice(&line[padding..][..width]);
            }
        }
    }
}
