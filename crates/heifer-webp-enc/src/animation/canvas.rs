//! What decoders have between two frames, and what lossy animations leave of the changes.

use std::ops::Range;

use super::Pixels;
use super::wash::{blend, blend_alpha, blend_line};

/// Side of the blocks of lossy animations that are coded again or not.
pub(super) const BLOCK: usize = 8;

/// Bytes of a row of a block.
const LINE: usize = BLOCK * 4;

/// How long, in milliseconds, a change just within the tolerance may be missing.
const PATIENCE: f32 = 80.0;

/// How much sooner a change that has ended is coded: what is coded then lasts.
const ENDED: f32 = 2.0;

/// Mean change of a square of 4×4 pixels that may stay missing, in levels.
const UNSEEN: f32 = 1.0;

/// Excess of a block, over which it is coded again with a neighbour that has to be.
const SOON: f32 = 0.35;

/// Excess of a block, over which it is coded again even if that makes the frame larger.
const FAR: f32 = 2.0;

/// What decoders have after the last frame. Fully transparent pixels are all zeros.
#[derive(Debug, Clone)]
pub(super) struct Canvas {
    /// All its blocks.
    pub(super) blocks: Vec<Area>,
    /// The pictures that the pixels were coded from.
    pub(super) coded: Vec<u8>,
    /// What decoders show. Empty for lossless animations, where it would be the same.
    pub(super) shown: Vec<u8>,
    /// For each block of a lossy animation, the changes that it does not show.
    pub(super) debts: Vec<Debt>,
    /// For each block of a lossy animation, washes since it was coded.
    pub(super) washes: Vec<u8>,
}

/// How visible the changes that a block does not show are: see [`Canvas::settle`].
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Debt {
    /// In the last picture.
    seen: f32,
    /// In all of them, times how long these were shown.
    total: f32,
}

/// A rectangle of the canvas, not empty. `x` and `y` are even.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Area {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) right: usize,
    pub(super) bottom: usize,
}

impl Area {
    pub(super) fn width(self) -> usize {
        self.right - self.x
    }

    pub(super) fn height(self) -> usize {
        self.bottom - self.y
    }

    /// The bytes of each row, in a canvas `width` pixels wide.
    pub(super) fn rows(self, width: usize) -> impl Iterator<Item = Range<usize>> {
        (self.y..self.bottom).map(move |y| (y * width + self.x) * 4..(y * width + self.right) * 4)
    }

    pub(super) fn pixels(self) -> usize {
        self.width() * self.height()
    }

    /// The area of the blocks of the canvas that this touches.
    pub(super) fn whole_blocks(self, width: usize, height: usize) -> Self {
        Self {
            x: self.x / BLOCK * BLOCK,
            y: self.y / BLOCK * BLOCK,
            right: self.right.next_multiple_of(BLOCK).min(width),
            bottom: self.bottom.next_multiple_of(BLOCK).min(height),
        }
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            x: self.x.min(other.x),
            y: self.y.min(other.y),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// The blocks of a canvas.
    fn blocks(width: usize, height: usize) -> Vec<Self> {
        let block = |x: usize, y: usize| Self {
            x,
            y,
            right: (x + BLOCK).min(width),
            bottom: (y + BLOCK).min(height),
        };
        let rows = (0..height).step_by(BLOCK);
        rows.flat_map(|y| (0..width).step_by(BLOCK).map(move |x| block(x, y)))
            .collect()
    }

    pub(super) fn crop(self, canvas: &[u8], width: usize) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(self.pixels() * 4);
        self.rows(width)
            .for_each(|row| pixels.extend_from_slice(&canvas[row]));
        pixels
    }
}

impl Canvas {
    pub(super) fn new(rgba: Vec<u8>, width: usize, lossy: bool) -> Self {
        let blocks = Area::blocks(width, rgba.len() / (width * 4));
        Self {
            shown: if lossy { rgba.clone() } else { Vec::new() },
            coded: rgba,
            debts: vec![Debt::default(); blocks.len()],
            washes: vec![0; blocks.len()],
            blocks,
        }
    }

    /// The pixels of a row that change to show `source`, given the blocks to code again: where each
    /// is, and what it becomes.
    pub(super) fn changes<'s>(
        &'s self,
        source: &'s [u8],
        again: &'s [bool],
        width: usize,
        y: usize,
    ) -> impl Iterator<Item = (usize, &'s [u8; 4])> {
        let row = y * width * 4..(y + 1) * width * 4;
        let (new, _) = source[row.clone()].as_chunks::<4>();
        let (old, _) = self.coded[row].as_chunks::<4>();
        let blocks = old.chunks(BLOCK).zip(new.chunks(BLOCK)).enumerate();
        let again = &again[y / BLOCK * width.div_ceil(BLOCK)..];
        blocks
            .filter(|(col, (old, new))| again[*col] && old != new)
            .flat_map(|(col, (old, new))| {
                let pixels = old.iter().zip(new).enumerate();
                let changed = pixels.filter(|(_, (old, new))| old != new);
                changed.map(move |(x, (_, new))| (col * BLOCK + x, new))
            })
    }

    pub(super) fn clear(&mut self, area: Area, width: usize) {
        for canvas in [&mut self.coded, &mut self.shown] {
            if !canvas.is_empty() {
                area.rows(width).for_each(|row| canvas[row].fill(0));
            }
        }
    }

    /// The blocks to code again to show `source`: not those where the canvas is still good enough.
    /// All of them in lossless animations.
    ///
    /// A change waits until it is too visible, or until it has been missing for too long given how
    /// visible it is, so that slow changes and faint trails do not stay. It waits a little longer
    /// when it alone would make the frame larger. The picture is to be shown for `duration`
    /// milliseconds.
    pub(super) fn settle(
        &mut self,
        source: &[u8],
        width: usize,
        tolerance: f32,
        duration: u32,
    ) -> Vec<bool> {
        let height = source.len() / (width * 4);
        let (cols, rows) = (width.div_ceil(BLOCK), height.div_ceil(BLOCK));
        if self.shown.is_empty() {
            return vec![true; cols * rows];
        }
        let mut debts = std::mem::take(&mut self.debts);
        let mut excess = vec![0.0; cols * rows];
        for (index, (excess, debt)) in excess.iter_mut().zip(&mut debts).enumerate() {
            let missing = self.missing(source, self.blocks[index], width, tolerance);
            // Only changes that have ended are seen the same twice.
            let ended = debt.seen == missing.1;
            let weight = if ended { ENDED } else { 1.0 };
            *debt = Debt {
                seen: missing.1,
                total: if missing.0 == 0.0 {
                    0.0
                } else {
                    debt.total + missing.1 * weight * duration as f32
                },
            };
            *excess = missing.0.max(debt.total / PATIENCE);
        }
        // Around a block to code again, those that will soon be too: together they take fewer bits.
        let mut again = vec![false; excess.len()];
        let blocks = &self.blocks;
        let urgent = (0..excess.len()).filter(|&i| excess[i] > FAR);
        let urgent = urgent.map(|i| blocks[i]).reduce(Area::union);
        let due = |&i: &usize| {
            let inside = urgent.is_none_or(|area| area.union(blocks[i]) == area);
            excess[i] > if inside { 1.0 } else { FAR }
        };
        let mut next: Vec<usize> = (0..excess.len()).filter(due).collect();
        while let Some(index) = next.pop() {
            again[index] = true;
            excess[index] = 0.0;
            debts[index] = Debt::default();
            let (col, row) = (index % cols, index / cols);
            let across = (row.saturating_sub(1)..(row + 2).min(rows)).flat_map(|row| {
                (col.saturating_sub(1)..(col + 2).min(cols)).map(move |col| (row, col))
            });
            for (row, col) in across {
                if excess[row * cols + col] > SOON {
                    excess[row * cols + col] = 0.0;
                    next.push(row * cols + col);
                }
            }
        }
        self.debts = debts;
        again
    }

    /// How visible it is that a block does not show the changes since it was coded, over what is
    /// acceptable for a moment. Then the part of it which is not noise.
    pub(super) fn missing(
        &self,
        source: &[u8],
        block: Area,
        width: usize,
        tolerance: f32,
    ) -> (f32, f32) {
        self.missing_after(source, block, width, tolerance, None)
    }

    /// [`missing`](Self::missing), after a layer of this colour and opacity over an opaque block.
    pub(super) fn missing_after(
        &self,
        source: &[u8],
        block: Area,
        width: usize,
        tolerance: f32,
        layer: Option<[u8; 4]>,
    ) -> (f32, f32) {
        // Compared with the picture that the block was coded from, not with the previous one: small
        // changes in a row add up.
        let (mut change, mut coding, mut both, mut peaks) = (0, 0, 0, 0);
        // Sums of the changes in 4×4 squares, where noise cancels out.
        let mut columns = [[0i16; LINE]; 2];
        let mut seen = [0i16; LINE];
        for (y, row) in block.rows(width).enumerate() {
            let load = |canvas: &[u8]| {
                let canvas = &canvas[row.clone()];
                canvas.try_into().unwrap_or_else(|_| {
                    // At the right of the picture.
                    let mut line = [0; LINE];
                    line[..canvas.len()].copy_from_slice(canvas);
                    line
                })
            };
            let [new, mut coded] = [load(source), load(&self.coded)];
            if new == coded && layer.is_none() {
                continue;
            }
            let mut shown = load(&self.shown);
            if let Some(layer) = layer {
                blend_line(&mut coded, layer);
                blend_line(&mut shown, layer);
            }
            let difference = |a: &[u8; LINE], b: &[u8; LINE]| -> [i16; LINE] {
                std::array::from_fn(|i| i16::from(a[i]) - i16::from(b[i]))
            };
            let (changed, error) = (difference(&new, &coded), difference(&coded, &shown));
            let product = |a: &[i16; LINE], b: &[i16; LINE]| -> i32 {
                let products = a.iter().zip(b).map(|(&a, &b)| i32::from(a) * i32::from(b));
                products.sum()
            };
            change += product(&changed, &changed);
            coding += product(&error, &error);
            both += product(&changed, &error);
            for ((sum, seen), &v) in columns[y / 4].iter_mut().zip(&mut seen).zip(&changed) {
                *sum += v;
                *seen |= v;
            }
            // Far over the limit already where it is cut, and fits in 32 bits.
            let peak = |&v: &i16| (i32::from(v) * i32::from(v)).min(4095) as u32;
            peaks += changed.iter().map(|v| peak(v) * peak(v)).sum::<u32>();
        }
        if seen.iter().skip(3).step_by(4).any(|&alpha| alpha != 0) {
            return (f32::INFINITY, 0.0);
        }
        // What the change adds to the squared error.
        let added = (change + 2 * both) as f32;
        let [change, coding, peaks] = [change as f32, coding as f32, peaks as f32];
        // Changes hide in the coding error, and small details stand out more than their share of
        // the squared error.
        let samples = (block.pixels() * 3) as f32;
        let limit = tolerance.powi(2) * samples + coding / 4.0;
        let excess = (change / limit)
            .max(added / limit / 2.0)
            .max(peaks / (4.0 * tolerance.powi(4) * samples));
        // What is seen of the mean change of a square, on 16 pixels.
        let seen = |half: &[i16], i: usize| {
            let sum: i16 = (0..4).map(|x| half[i + 4 * x]).sum();
            (f32::from(sum.abs()) / 16.0 - UNSEEN).max(0.0).powi(2) * 16.0
        };
        let steady: f32 = (columns.iter().flat_map(|line| line.chunks_exact(LINE / 2)))
            .flat_map(|half| (0..3).map(|i| seen(half, i)))
            .sum();
        (excess, steady / limit)
    }

    /// Makes the blocks of a frame that do not have to change transparent, and its translucent pixels
    /// that do not. Whole blocks take more bits than the pixels that change, but their mask fewer.
    /// `area` is made of whole blocks, and `rgba` is `source` there. Gives how many blocks change.
    pub(super) fn leave_blocks(
        &self,
        rgba: &mut [u8],
        again: &[bool],
        area: Area,
        width: usize,
    ) -> usize {
        let mut changed = 0;
        let line = area.width() * 4;
        let cols = width.div_ceil(BLOCK);
        let rows: Vec<_> = area.rows(width).collect();
        let bands = rgba.chunks_mut(line * BLOCK).zip(rows.chunks(BLOCK));
        for (row, (band, rows)) in bands.enumerate() {
            let first = (area.y / BLOCK + row) * cols + area.x / BLOCK;
            for (col, x) in (0..line).step_by(LINE).enumerate() {
                let columns = x..(x + LINE).min(line);
                let old = |row: &Range<usize>| &self.coded[row.clone()][columns.clone()];
                let lines = || band.chunks_exact(line).map(|line| &line[columns.clone()]);
                let left = !again[first + col] || rows.iter().map(old).eq(lines());
                changed += usize::from(!left);
                for (out, row) in band.chunks_exact_mut(line).zip(rows) {
                    let out = out[columns.clone()].chunks_exact_mut(4);
                    for (px, old) in out.zip(old(row).chunks_exact(4)) {
                        // Translucent pixels must not be blended with themselves.
                        if left || px[3] != 255 && px == old {
                            px[3] = 0;
                        }
                    }
                }
            }
        }
        changed
    }

    /// Whether blending a frame gives the alpha of `source` to all the pixels of its area.
    pub(super) fn blends_to(&self, source: &[u8], area: Area, rgba: &[u8], width: usize) -> bool {
        let mut lines = area.rows(width).zip(rgba.chunks_exact(area.width() * 4));
        lines.all(|(row, line)| {
            let old = self.coded[row.clone()].chunks_exact(4);
            let mut pixels = old
                .zip(source[row].chunks_exact(4))
                .zip(line.chunks_exact(4));
            pixels.all(|((old, source), new)| blend_alpha(old[3], new[3]) == source[3])
        })
    }

    /// Counts the washes of the blocks that a frame covers.
    fn count_washes(&mut self, area: Area, way: &Pixels) {
        for (count, &block) in self.washes.iter_mut().zip(&self.blocks) {
            if area.union(block) != area {
                continue;
            }
            let inside = Area {
                x: block.x - area.x,
                y: block.y - area.y,
                right: block.right - area.x,
                bottom: block.bottom - area.y,
            };
            let mut rows = inside.rows(area.width()).map(|row| &way.rgba[row]);
            let coded = |row: &[u8]| row.chunks_exact(4).all(|px| px[3] == 255);
            if way.blend
                && !matches!(
                    way.rgba[(inside.y * area.width() + inside.x) * 4 + 3],
                    0 | 255
                )
            {
                *count += 1;
            } else if !way.blend || rows.all(coded) {
                *count = 0;
            }
        }
    }

    /// Shows a frame, whose decoded pixels are `colours` with the alpha of `way`. Translucent pixels
    /// are blended over opaque ones only: see [`Canvas::blends_to`].
    pub(super) fn draw(&mut self, area: Area, width: usize, way: &Pixels, colours: &[u8]) {
        self.count_washes(area, way);
        let line = area.width() * 4;
        let lines = way.rgba.chunks_exact(line).zip(colours.chunks_exact(line));
        for (row, (source, colours)) in area.rows(width).zip(lines) {
            let pixels = self.coded[row.clone()]
                .chunks_exact_mut(4)
                .zip(self.shown[row].chunks_exact_mut(4))
                .zip(source.chunks_exact(4).zip(colours.chunks_exact(4)));
            for ((coded, shown), (source, colour)) in pixels {
                if way.blend && !matches!(source[3], 0 | 255) {
                    for i in 0..3 {
                        coded[i] = blend(coded[i], source[i], source[3]);
                        shown[i] = blend(shown[i], colour[i], source[3]);
                    }
                    coded[3] = blend_alpha(coded[3], source[3]);
                    shown[3] = coded[3];
                } else if source[3] != 0 {
                    coded.copy_from_slice(source);
                    shown[..3].copy_from_slice(&colour[..3]);
                    shown[3] = source[3];
                } else if !way.blend {
                    coded.fill(0);
                    shown.fill(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_only_what_stays() {
        let width = 32;
        let old = vec![255; width * 16 * 4];
        let canvas = Canvas::new(old.clone(), width, true);
        let mut source = old;
        // In the second block of the second row.
        source[(9 * width + 10) * 4] = 0;
        let area = Area {
            x: 8,
            y: 8,
            right: 24,
            bottom: 16,
        };
        let mut rgba = area.crop(&source, width);
        let changed = canvas.leave_blocks(&mut rgba, &[true; 8], area, width);
        assert_eq!(changed, 1);
        for (i, px) in rgba.chunks_exact(4).enumerate() {
            assert_eq!(px[3] != 0, i % 16 < 8, "pixel {i}");
        }
        assert_eq!(canvas.leave_blocks(&mut rgba, &[false; 8], area, width), 0);
    }
}
