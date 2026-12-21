//! Reconstruction and loop filtering of a row of macroblocks.
//!
//! Rows are worked on in parallel, each one two macroblocks behind the row above. What a row needs
//! from the one above goes through a [`Border`]: the last line before filtering, for prediction,
//! and the last 4 lines after filtering, which the row filters again along its top edge.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::filter::{self, Block, Edges, OVERLAP};
use super::parse::{Luma, Macroblock, Row};
use super::predict::{chroma8, luma4, luma16};
use super::transform::{idct_add, idct_dc_add};

/// Layout of the pixels of the macroblock being predicted: luma, then U and V side by side, each
/// with the line above and the column to the left.
const STRIDE: usize = 32;
const LUMA: usize = STRIDE + 1;
const CHROMA: [usize; 2] = [18 * STRIDE + 1, 18 * STRIDE + 17];
const WORK_LEN: usize = 26 * STRIDE;

/// How far the row that writes something for the next one is.
#[derive(Default)]
pub(super) struct Progress {
    /// Macroblocks done since the first row: it only grows, whatever row uses it.
    done: AtomicUsize,
}

impl Progress {
    /// Lets the next row read what was written for the first `done` macroblocks of the picture.
    pub(super) fn publish(&self, done: usize) {
        self.done.store(done, Ordering::Release);
    }

    /// Waits for `needed` macroblocks. Returns how many are done, or `None` if `stopped` says so.
    pub(super) fn wait_for(&self, needed: usize, stopped: impl Fn() -> bool) -> Option<usize> {
        let mut spins = 0;
        loop {
            let done = self.done.load(Ordering::Acquire);
            if done >= needed {
                return Some(done);
            }
            if stopped() {
                return None;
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

/// The bottom of a macroblock, written by its row and read by the row below. Plain memory accesses
/// would do, as `progress` orders them, but only atomics can say so without `unsafe`.
#[derive(Default)]
struct BorderBlock {
    /// Last line before the loop filter: 16 luma pixels, 8 U, 8 V.
    unfiltered: [AtomicU64; 4],
    /// Last 4 lines after the loop filter, in the same order. The filter of the next macroblock
    /// changes the last pixels of this one, so these lines start and end 4 pixels earlier.
    filtered: [[AtomicU64; 4]; OVERLAP],
}

/// The bottom of a row of macroblocks. Reused for a later row once the row below is done.
pub(super) struct Border {
    blocks: Vec<BorderBlock>,
    progress: Progress,
}

impl Border {
    pub(super) fn new(mb_width: usize) -> Self {
        Self {
            // One more for the last 4 pixels of the filtered lines.
            blocks: std::iter::repeat_with(BorderBlock::default)
                .take(mb_width + 1)
                .collect(),
            progress: Progress::default(),
        }
    }
}

fn store(to: &AtomicU64, px: &[u8]) {
    to.store(
        u64::from_le_bytes(*px.first_chunk().expect("8 pixels")),
        Ordering::Relaxed,
    );
}

fn load(from: &AtomicU64) -> [u8; 8] {
    from.load(Ordering::Relaxed).to_le_bytes()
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
    /// The macroblock being filtered.
    filtered: Block,
}

impl Reconstructor {
    pub(super) fn new() -> Self {
        Self {
            work: [0; WORK_LEN],
            filtered: Block {
                luma: [[0; 20]; 20],
                chroma: [[[0; 12]; 12]; 2],
            },
        }
    }

    /// Reconstructs and filters `row`, and writes the lines that are final to `band`. `stopped`
    /// is polled while waiting for the row above; returns early if it says so.
    pub(super) fn row(
        &mut self,
        ctx: &RowContext<'_>,
        row: &Row,
        mut band: Band<'_>,
        stopped: impl Fn() -> bool,
    ) {
        let mut coeffs = &row.coeffs[..];
        let mut above_done = 0;
        for (x, mb) in row.macroblocks.iter().enumerate() {
            if let Some(above) = ctx.above {
                // The pixels above and to the right, and the filtered bottom of the block above,
                // which its right neighbour changes.
                let needed = (ctx.mb_y - 1) * ctx.mb_width + (x + 2).min(ctx.mb_width);
                if above_done < needed {
                    let Some(done) = above.progress.wait_for(needed, &stopped) else {
                        return;
                    };
                    above_done = done;
                }
            }
            self.load_edges(ctx, x);
            coeffs = self.reconstruct(mb, coeffs, x > 0, ctx.mb_y > 0);
            self.filter(ctx, x, mb);
            self.publish(ctx, x);
            self.write(ctx, x, &mut band);
            ctx.below.progress.publish(ctx.mb_y * ctx.mb_width + x + 1);
        }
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
        work[1..9].copy_from_slice(&load(luma0));
        work[9..17].copy_from_slice(&load(luma1));
        work[17 * STRIDE + 1..][..8].copy_from_slice(&load(u));
        work[17 * STRIDE + 17..][..8].copy_from_slice(&load(v));
        // The 4×4 modes also read 4 pixels above and to the right.
        if x + 1 < ctx.mb_width {
            work[17..25].copy_from_slice(&load(&above.blocks[x + 1].unfiltered[0]));
        } else {
            let last = work[16];
            work[17..21].fill(last);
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

    /// Copies the reconstructed macroblock `x` to `self.filtered`, and filters it.
    fn filter(&mut self, ctx: &RowContext<'_>, x: usize, mb: &Macroblock) {
        let (work, px) = (&self.work, &mut self.filtered);
        // The end of the previous macroblock is on the left of this one.
        for row in &mut px.luma {
            row.copy_within(16.., 0);
        }
        for row in px.chroma.as_flattened_mut() {
            row.copy_within(8.., 0);
        }
        for (y, row) in px.luma[OVERLAP..].iter_mut().enumerate() {
            row[OVERLAP..].copy_from_slice(&work[LUMA + y * STRIDE..][..16]);
        }
        for (plane, from) in px.chroma.iter_mut().zip(CHROMA) {
            for (y, row) in plane[OVERLAP..].iter_mut().enumerate() {
                row[OVERLAP..].copy_from_slice(&work[from + y * STRIDE..][..8]);
            }
        }
        if let Some(above) = ctx.above {
            let (block, next) = (&above.blocks[x].filtered, &above.blocks[x + 1].filtered);
            for (y, (line, next)) in block.iter().zip(next).enumerate() {
                let luma = [load(&line[0]), load(&line[1]), load(&next[0])];
                px.luma[y][OVERLAP..].copy_from_slice(&luma.as_flattened()[OVERLAP..][..16]);
                for (plane, i) in px.chroma.iter_mut().zip([2, 3]) {
                    let chroma = [load(&line[i]), load(&next[i])];
                    plane[y][OVERLAP..].copy_from_slice(&chroma.as_flattened()[OVERLAP..][..8]);
                }
            }
        }
        let edges = Edges {
            left: x > 0,
            top: ctx.mb_y > 0,
            inside: mb.filter_inside,
        };
        filter::macroblock(px, ctx.simple_filter, mb.filter, edges);
    }

    /// Gives the row below what it needs from macroblock `x`.
    fn publish(&self, ctx: &RowContext<'_>, x: usize) {
        let (work, px) = (&self.work, &self.filtered);
        let border = &ctx.below.blocks[x];
        let [luma0, luma1, u, v] = &border.unfiltered;
        store(luma0, &work[LUMA + 15 * STRIDE..]);
        store(luma1, &work[LUMA + 15 * STRIDE + 8..]);
        store(u, &work[CHROMA[0] + 7 * STRIDE..]);
        store(v, &work[CHROMA[1] + 7 * STRIDE..]);
        let [u, v] = &px.chroma;
        for (y, line) in border.filtered.iter().enumerate() {
            store(&line[0], &px.luma[16 + y]);
            store(&line[1], &px.luma[16 + y][8..]);
            store(&line[2], &u[8 + y]);
            store(&line[3], &v[8 + y]);
        }
        if x + 1 == ctx.mb_width {
            // No macroblock follows to change the last 4 pixels.
            let end = |row: &[u8]| {
                let mut px = [0; 8];
                px[..OVERLAP].copy_from_slice(&row[row.len() - OVERLAP..]);
                px
            };
            for (y, line) in ctx.below.blocks[x + 1].filtered.iter().enumerate() {
                store(&line[0], &end(&px.luma[16 + y]));
                store(&line[2], &end(&u[8 + y]));
                store(&line[3], &end(&v[8 + y]));
            }
        }
    }

    /// Writes to the picture the pixels that macroblock `x` makes final.
    fn write(&self, ctx: &RowContext<'_>, x: usize, band: &mut Band<'_>) {
        let skipped = if ctx.mb_y == 0 { OVERLAP } else { 0 };
        let last = x + 1 == ctx.mb_width;
        let [y, u, v] = &mut band.planes;
        write_plane::<16, 20>(&self.filtered.luma[skipped..], x, last, y, band.widths[0]);
        for (plane, out) in self.filtered.chroma.iter().zip([u, v]) {
            write_plane::<8, 12>(&plane[skipped..], x, last, out, band.widths[1]);
        }
    }
}

/// Writes `rows`, which start 4 pixels before macroblock `x` of size `N`, without their last 4
/// pixels unless it is the last one. The lines that `out` has no room for are left out.
#[inline(always)]
fn write_plane<const N: usize, const LEN: usize>(
    rows: &[[u8; LEN]],
    x: usize,
    last: bool,
    out: &mut [u8],
    width: usize,
) {
    if x == 0 || last {
        let from = if x == 0 { OVERLAP } else { 0 };
        let start = N * x + from - OVERLAP;
        let end = if last { width } else { N - OVERLAP };
        for (out, row) in out.chunks_exact_mut(width).zip(rows) {
            out[start..end].copy_from_slice(&row[from..][..end - start]);
        }
    } else {
        let start = N * x - OVERLAP;
        for (out, row) in out.chunks_exact_mut(width).zip(rows) {
            out[start..][..N].copy_from_slice(&row[..N]);
        }
    }
}
