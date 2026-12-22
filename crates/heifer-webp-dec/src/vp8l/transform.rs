//! Inverse transforms (RFC 9649 §3.5).

use super::Pixel;

/// Side of the blocks of a predictor or colour transform, and one pixel of parameters for each.
pub(super) struct Blocks {
    /// Side of a block, as a power of two.
    pub bits: u32,
    pub pixels: Vec<Pixel>,
}

impl Blocks {
    /// The parameters of the blocks that row `y` of an image of `width` pixels crosses.
    pub fn row(&self, y: usize, width: usize) -> &[Pixel] {
        let blocks = width.div_ceil(1 << self.bits);
        &self.pixels[(y >> self.bits) * blocks..][..blocks]
    }
}

/// A transform read from the stream, to undo in the reverse order.
pub(super) enum Transform {
    Predictor(Blocks),
    Color(Blocks),
    SubtractGreen,
    Palette(Palette),
}

/// Undoes transforms that keep the image size, last one first. Only the first of the slice may be
/// a predictor: it needs the rows above as it left them.
pub(super) fn undo_in_place(transforms: &[Transform], pixels: &mut [Pixel], width: usize) {
    for start in (0..pixels.len()).step_by(LANES * width) {
        let (above, band) = pixels.split_at_mut(start);
        let len = band.len().min(LANES * width);
        let band = &mut band[..len];
        let y = start / width;
        for transform in transforms.iter().rev() {
            match transform {
                Transform::Predictor(blocks) => {
                    let above = &above[start.saturating_sub(width)..];
                    undo_predictor(blocks, y, above, band, width);
                }
                Transform::Color(blocks) => {
                    let elements = blocks.row(y, width);
                    for row in band.chunks_exact_mut(width) {
                        for (block, element) in row.chunks_mut(1 << blocks.bits).zip(elements) {
                            undo_color(*element, block);
                        }
                    }
                }
                Transform::SubtractGreen => add_green(band),
                Transform::Palette(_) => unreachable!("palettes change the image size"),
            }
        }
    }
}

fn add_green(row: &mut [Pixel]) {
    for pixel in row {
        let v = u32::from_le_bytes(*pixel);
        let green = v >> 8 & 0xFF;
        let red_blue = (v & 0x00FF_00FF) + (green << 16 | green);
        *pixel = (v & 0xFF00_FF00 | red_blue & 0x00FF_00FF).to_le_bytes();
    }
}

fn undo_color(element: Pixel, pixels: &mut [Pixel]) {
    let [red_to_blue, green_to_blue, green_to_red, _] = element.map(|c| i32::from(c as i8));
    for pixel in pixels {
        let v = u32::from_le_bytes(*pixel);
        let green = (v << 16) as i32 >> 24;
        let red = (v as i32).wrapping_add((green_to_red * green) >> 5);
        let blue = (v >> 16) as i32
            + ((green_to_blue * green) >> 5)
            + ((red_to_blue * i32::from(red as i8)) >> 5);
        let v = (v & 0xFF00_FF00) | (red as u32 & 0xFF) | (blue as u32 & 0xFF) << 16;
        *pixel = v.to_le_bytes();
    }
}

/// Rows whose predictions are undone together. Blocks have at least 4 rows, so that rows starting
/// at a multiple of 4 use the same predictors.
const LANES: usize = 4;

/// Undoes the predictions of up to `LANES` rows from row `y`. `above` is the last row before them.
fn undo_predictor(blocks: &Blocks, y: usize, above: &[Pixel], band: &mut [Pixel], width: usize) {
    let modes = Modes {
        blocks: blocks.row(y, width),
        bits: blocks.bits,
    };
    if y != 0 && width >= 4 * LANES && band.len() == LANES * width {
        predict_band(modes, above, band, width);
        return;
    }
    let mut last = vec![[0; 4]; width + 1];
    last[..above.len()].copy_from_slice(above);
    for (i, row) in band.chunks_exact_mut(width).enumerate() {
        if y + i == 0 {
            // The first row uses black, then the pixel on the left.
            let mut left = [0, 0, 0, 255];
            for pixel in &mut *row {
                left = add(*pixel, left);
                *pixel = left;
            }
        } else {
            row[0] = add(row[0], last[0]);
            // The top right neighbour of the last pixel is the first one of its own row.
            last[width] = row[0];
            predict_row(modes, 1, &last, row);
        }
        last[..width].copy_from_slice(row);
    }
}

/// The predictors of the blocks of a row.
#[derive(Clone, Copy)]
struct Modes<'a> {
    blocks: &'a [Pixel],
    /// Side of a block, as a power of two.
    bits: u32,
}

impl Modes<'_> {
    fn at(&self, x: usize) -> u8 {
        self.blocks[x >> self.bits][1] & 15
    }

    /// Where the run of pixels that share the predictor of `x` ends, or later than the row.
    fn run_end(&self, x: usize) -> usize {
        let first = x >> self.bits;
        let mode = self.at(x);
        let run = self.blocks[first..]
            .iter()
            .take_while(|block| block[1] & 15 == mode)
            .count();
        (first + run) << self.bits
    }
}

/// Undoes the predictions of the end of one row. `row` starts at the pixel before column `x`, and
/// `above` at the pixel above that one; `above` ends one pixel later than `row`.
fn predict_row(modes: Modes, mut x: usize, above: &[Pixel], row: &mut [Pixel]) {
    let first = x - 1;
    let end = first + row.len();
    // Only the first lane is of use.
    let mut unused = [[[0; 4]; 32]; LANES - 1];
    while x < end {
        let next = modes.run_end(x).min(end).min(x + unused[0].len());
        let at = x - first;
        let mut near = Neighbours {
            left: [row[at - 1], [0; 4], [0; 4], [0; 4]],
            top_left: [[0; 4]; LANES],
            top: [above[at - 1], [0; 4], [0; 4], [0; 4]],
            top_right: [above[at], [0; 4], [0; 4], [0; 4]],
        };
        let [r1, r2, r3] = &mut unused;
        let rows = [&mut row[at..next - first], r1, r2, r3];
        predict(modes.at(x), &above[at + 1..=next - first], rows, &mut near);
        x = next;
    }
}

/// Undoes the predictions of `LANES` rows at once.
///
/// Each pixel needs the one on its left, so a row cannot be split. But it only needs the row above
/// up to the top right, so that every row can follow the one above two pixels behind it, and one
/// step does a pixel of each. The pixels above a lane are then the last ones of the lane before.
fn predict_band(modes: Modes, above: &[Pixel], band: &mut [Pixel], width: usize) {
    const LAST: usize = 2 * (LANES - 1);
    /// Column of the first lane at the first step: the last lane is then at column 2.
    const START: usize = LAST + 2;

    // The start of the rows, up to the pixels that the first step needs.
    let mut last = above;
    let mut rest = &mut *band;
    for lane in 0..LANES {
        let (row, next) = rest.split_at_mut(width);
        row[0] = add(row[0], last[0]);
        predict_row(modes, 1, last, &mut row[..START - 2 * lane]);
        (last, rest) = (row, next);
    }

    let (r0, rest) = band.split_at_mut(width);
    let (r1, rest) = rest.split_at_mut(width);
    let (r2, r3) = rest.split_at_mut(width);
    let mut near = Neighbours {
        left: [r0[7], r1[5], r2[3], r3[1]],
        top_left: [[0; 4]; LANES],
        top: [above[7], r0[5], r1[3], r2[1]],
        top_right: [above[8], r0[6], r1[4], r2[2]],
    };
    // The last pixel of the first row has no pixel at its top right.
    let end = width - 1;
    let mut x = START;
    while x < end {
        let lane_modes: [u8; LANES] = std::array::from_fn(|lane| modes.at(x - 2 * lane));
        let same = lane_modes == [lane_modes[0]; LANES];
        let next = if same {
            modes.run_end(x).min(end)
        } else if x % 2 != 0 || lane_modes.into_iter().any(uses_top_right) {
            x + 1
        } else {
            // Blocks start at even columns: the lanes keep their predictors for two steps.
            (x + 2).min(end)
        };
        let above = &above[x + 1..=next];
        let rows = [
            &mut r0[x..next],
            &mut r1[x - 2..next - 2],
            &mut r2[x - 4..next - 4],
            &mut r3[x - 6..next - 6],
        ];
        if same {
            predict(lane_modes[0], above, rows, &mut near);
        } else {
            predict_mixed(lane_modes, above, rows, &mut near);
        }
        x = next;
    }

    let mut last = above;
    let mut rest = band;
    for lane in 0..LANES {
        let (row, next) = rest.split_at_mut(width);
        // From the pixel before the first one left.
        let start = width - 2 - 2 * lane;
        let mut tail = [[0; 4]; LAST + 3];
        let tail = &mut tail[..2 * lane + 3];
        tail[..2 * lane + 2].copy_from_slice(&last[start..]);
        tail[2 * lane + 2] = row[0];
        predict_row(modes, start + 1, tail, &mut row[start..]);
        (last, rest) = (row, next);
    }
}

/// Whether a predictor uses the pixel at the top right.
fn uses_top_right(mode: u8) -> bool {
    matches!(mode, 3 | 5 | 9 | 10)
}

/// Undoes the predictions of one or two steps whose lanes do not all use the same mode. The second
/// step must not use the top right pixels, which are those of the first step.
fn predict_mixed(
    modes: [u8; LANES],
    above: &[Pixel],
    rows: [&mut [Pixel]; LANES],
    near: &mut Neighbours<[Pixel; LANES]>,
) {
    let steps = above.len();
    let mut residual = [[[0; 4]; 2]; LANES];
    for (residual, row) in residual.iter_mut().zip(&rows) {
        residual[..steps].copy_from_slice(row);
    }
    let mut out = residual;
    let mut decoded = [[[0; 4]; LANES]; 2];
    for lane in 0..LANES {
        if lane == 0 || modes[lane] != modes[lane - 1] {
            // Every lane with this mode, then keep the ones that use it.
            out = residual;
            let rows = out.each_mut().map(|row| &mut row[..steps]);
            predict(modes[lane], above, rows, &mut near.clone());
        }
        for step in 0..steps {
            rows[lane][step] = out[lane][step];
            decoded[step][lane] = out[lane][step];
        }
    }
    for (&first, decoded) in above.iter().zip(decoded) {
        let [a, b, c, _] = near.left;
        *near = Neighbours {
            left: decoded,
            top_left: near.top,
            top: near.top_right,
            top_right: [first, a, b, c],
        };
    }
}

/// The decoded pixels around the ones of a step, one of each for every lane.
#[derive(Clone, Copy)]
struct Neighbours<V> {
    left: V,
    top_left: V,
    top: V,
    top_right: V,
}

impl<V> Neighbours<V> {
    fn map<W>(self, f: impl Fn(V) -> W) -> Neighbours<W> {
        Neighbours {
            left: f(self.left),
            top_left: f(self.top_left),
            top: f(self.top),
            top_right: f(self.top_right),
        }
    }
}

/// The pixels of a step. Without explicit vectors, how well a predictor compiles depends on the
/// form of its operands: each one uses the implementation that measured fastest for it.
trait Lanes: Copy {
    fn load(pixels: [Pixel; LANES]) -> Self;
    fn store(self) -> [Pixel; LANES];
    /// Moves every pixel to the next lane, and puts `first` in the first one.
    fn shift(self, first: Pixel) -> Self;
    /// Adds the channels, modulo 256.
    fn add(self, other: Self) -> Self;
}

/// Undoes the predictor `mode` on a run of steps (RFC 9649 §3.5.1).
///
/// `rows` holds the pixels of each lane, and `above` the ones at the top right of the first lane.
/// `near` has the neighbours of the step before the run, then of the last one. The pixel on the
/// left is already the one of the next step.
fn predict(
    mode: u8,
    above: &[Pixel],
    rows: [&mut [Pixel]; LANES],
    near: &mut Neighbours<[Pixel; LANES]>,
) {
    type Near = Neighbours<u128>;
    match mode {
        1 => run(above, rows, near, |n: &Near| n.left),
        2 => run(above, rows, near, |n: &Near| n.top),
        3 => run(above, rows, near, |n: &Near| n.top_right),
        4 => run(above, rows, near, |n: &Near| n.top_left),
        5 => run(above, rows, near, |n: &Near| {
            average(average(n.left, n.top_right), n.top)
        }),
        6 => run(above, rows, near, |n: &Near| average(n.left, n.top_left)),
        7 => run(above, rows, near, |n: &Near| average(n.left, n.top)),
        8 => run(above, rows, near, |n: &Near| average(n.top_left, n.top)),
        9 => run(above, rows, near, |n: &Near| average(n.top, n.top_right)),
        10 => run(above, rows, near, |n: &Near| {
            average(average(n.left, n.top_left), average(n.top, n.top_right))
        }),
        11 => run(above, rows, near, select),
        12 => run(above, rows, near, clamped_sum),
        13 => run(above, rows, near, clamped_half),
        // 14 and 15 are not in the specification; libwebp reads them as 0.
        _ => run(above, rows, near, |_: &Near| {
            u128::load([[0, 0, 0, 255]; LANES])
        }),
    }
}

#[inline(always)]
fn run<V: Lanes>(
    above: &[Pixel],
    rows: [&mut [Pixel]; LANES],
    near: &mut Neighbours<[Pixel; LANES]>,
    prediction: impl Fn(&Neighbours<V>) -> V,
) {
    let steps = above.len();
    let [r0, r1, r2, r3] = rows.map(|row| &mut row[..steps]);
    let mut now = near.map(V::load);
    for i in 0..steps {
        now = Neighbours {
            left: now.left,
            top_left: now.top,
            top: now.top_right,
            top_right: now.left.shift(above[i]),
        };
        let residual = V::load([r0[i], r1[i], r2[i], r3[i]]);
        now.left = residual.add(prediction(&now));
        [r0[i], r1[i], r2[i], r3[i]] = now.left.store();
    }
    *near = now.map(V::store);
}

const LOW_BITS: u128 = u128::from_ne_bytes([0x7F; 16]);

impl Lanes for u128 {
    #[inline(always)]
    fn load(pixels: [Pixel; LANES]) -> Self {
        let [a, b, c, d] = pixels.map(|pixel| u128::from(u32::from_le_bytes(pixel)));
        a | b << 32 | c << 64 | d << 96
    }

    #[inline(always)]
    fn store(self) -> [Pixel; LANES] {
        [0, 32, 64, 96].map(|shift| ((self >> shift) as u32).to_le_bytes())
    }

    #[inline(always)]
    fn shift(self, first: Pixel) -> Self {
        self << 32 | u128::from(u32::from_le_bytes(first))
    }

    #[inline(always)]
    fn add(self, other: Self) -> Self {
        ((self & LOW_BITS) + (other & LOW_BITS)) ^ ((self ^ other) & !LOW_BITS)
    }
}

/// Mean of each channel, rounded down.
#[inline(always)]
fn average(a: u128, b: u128) -> u128 {
    (a & b) + (((a ^ b) >> 1) & LOW_BITS)
}

impl Lanes for [u32; LANES] {
    #[inline(always)]
    fn load(pixels: [Pixel; LANES]) -> Self {
        pixels.map(u32::from_le_bytes)
    }

    #[inline(always)]
    fn store(self) -> [Pixel; LANES] {
        self.map(u32::to_le_bytes)
    }

    #[inline(always)]
    fn shift(self, first: Pixel) -> Self {
        [u32::from_le_bytes(first), self[0], self[1], self[2]]
    }

    #[inline(always)]
    fn add(self, other: Self) -> Self {
        const LOW_BITS: u32 = 0x7F7F_7F7F;
        std::array::from_fn(|i| {
            let (a, b) = (self[i], other[i]);
            ((a & LOW_BITS) + (b & LOW_BITS)) ^ ((a ^ b) & !LOW_BITS)
        })
    }
}

/// Sum of the differences of the four channels.
#[inline(always)]
fn distance(a: [u32; LANES], b: [u32; LANES]) -> [u32; LANES] {
    let mut sums = [0; LANES];
    for shift in [0, 8, 16, 24] {
        for i in 0..LANES {
            sums[i] += (a[i] >> shift & 0xFF).abs_diff(b[i] >> shift & 0xFF);
        }
    }
    sums
}

/// Of left and top, the nearest to `left + top - top_left`; top when they are equally near.
#[inline(always)]
fn select(near: &Neighbours<[u32; LANES]>) -> [u32; LANES] {
    // `left` is as far from the estimate as `top` is from `top_left`.
    let to_left = distance(near.top, near.top_left);
    let to_top = distance(near.left, near.top_left);
    std::array::from_fn(|i| {
        if to_left[i] < to_top[i] {
            near.left[i]
        } else {
            near.top[i]
        }
    })
}

impl Lanes for [u8; 4 * LANES] {
    #[inline(always)]
    fn load(pixels: [Pixel; LANES]) -> Self {
        let mut bytes = [0; 4 * LANES];
        bytes.copy_from_slice(pixels.as_flattened());
        bytes
    }

    #[inline(always)]
    fn store(self) -> [Pixel; LANES] {
        let mut pixels = [[0; 4]; LANES];
        pixels.as_flattened_mut().copy_from_slice(&self);
        pixels
    }

    #[inline(always)]
    fn shift(self, first: Pixel) -> Self {
        let mut bytes = [0; 4 * LANES];
        bytes[..4].copy_from_slice(&first);
        bytes[4..].copy_from_slice(&self[..4 * LANES - 4]);
        bytes
    }

    #[inline(always)]
    fn add(self, other: Self) -> Self {
        std::array::from_fn(|i| self[i].wrapping_add(other[i]))
    }
}

/// `left + top - top_left`, clamped. Only one of the two saturated differences is not zero.
#[inline(always)]
fn clamped_sum(near: &Neighbours<[u8; 4 * LANES]>) -> [u8; 4 * LANES] {
    let (left, top, top_left) = (near.left, near.top, near.top_left);
    std::array::from_fn(|i| {
        left[i]
            .saturating_add(top[i].saturating_sub(top_left[i]))
            .saturating_sub(top_left[i].saturating_sub(top[i]))
    })
}

/// `mean + (mean - top_left) / 2`, clamped, for the mean of left and top. The division rounds
/// towards zero.
#[inline(always)]
fn clamped_half(near: &Neighbours<[u8; 4 * LANES]>) -> [u8; 4 * LANES] {
    let (left, top, top_left) = (near.left, near.top, near.top_left);
    let mean: [u8; 4 * LANES] =
        std::array::from_fn(|i| ((u16::from(left[i]) + u16::from(top[i])) >> 1) as u8);
    std::array::from_fn(|i| {
        mean[i]
            .saturating_add(mean[i].saturating_sub(top_left[i]) >> 1)
            .saturating_sub(top_left[i].saturating_sub(mean[i]) >> 1)
    })
}

#[inline(always)]
fn add(a: Pixel, b: Pixel) -> Pixel {
    std::array::from_fn(|i| a[i].wrapping_add(b[i]))
}

/// A colour indexing transform.
pub(super) struct Palette {
    /// The colours; any index past them is transparent black.
    colors: Box<[Pixel; 256]>,
    /// Pixels packed in one, as a power of two.
    bits: u32,
    /// Width of the image once unpacked.
    pub width: usize,
}

impl Palette {
    /// Takes the stored palette of 1 to 256 colours, each still a difference with the last one.
    pub fn new(stored: &[Pixel], width: usize) -> Self {
        let mut colors = Box::new([[0; 4]; 256]);
        let mut last = [0; 4];
        for (color, &difference) in colors.iter_mut().zip(stored) {
            last = add(last, difference);
            *color = last;
        }
        let bits = match stored.len() {
            0..=2 => 3,
            3..=4 => 2,
            5..=16 => 1,
            _ => 0,
        };
        Self {
            colors,
            bits,
            width,
        }
    }

    /// Width of the image of packed indexes.
    pub fn packed_width(&self) -> usize {
        self.width.div_ceil(1 << self.bits)
    }

    /// Replaces the indexes with their colours.
    pub fn undo(&self, mut pixels: Vec<Pixel>, height: usize) -> Vec<Pixel> {
        match self.bits {
            0 => {
                for pixel in &mut pixels {
                    *pixel = self.colors[usize::from(pixel[1])];
                }
                pixels
            }
            1 => self.unpack::<_, _, 2>(&self.colors, &pixels, |p| p[1], height),
            2 => self.unpack::<_, _, 4>(&self.colors, &pixels, |p| p[1], height),
            _ => self.unpack::<_, _, 8>(&self.colors, &pixels, |p| p[1], height),
        }
    }

    /// Like [`Self::undo`], for the green channel alone.
    pub fn undo_green(&self, mut plane: Vec<u8>, height: usize) -> Vec<u8> {
        let greens = self.colors.map(|color| color[1]);
        match self.bits {
            0 => {
                for pixel in &mut plane {
                    *pixel = greens[usize::from(*pixel)];
                }
                plane
            }
            1 => self.unpack::<_, _, 2>(&greens, &plane, |&p| p, height),
            2 => self.unpack::<_, _, 4>(&greens, &plane, |&p| p, height),
            _ => self.unpack::<_, _, 8>(&greens, &plane, |&p| p, height),
        }
    }

    /// Replaces each pixel, whose `green` holds `N` indexes, with their `colors`.
    fn unpack<P, T: Copy + Default, const N: usize>(
        &self,
        colors: &[T; 256],
        packed: &[P],
        green: impl Fn(&P) -> u8,
        height: usize,
    ) -> Vec<T> {
        let index_bits = 8 / N;
        // The pixels of every packed byte.
        let table: Vec<[T; N]> = (0..256usize)
            .map(|byte| {
                std::array::from_fn(|i| colors[byte >> (i * index_bits) & ((1 << index_bits) - 1)])
            })
            .collect();
        let table: &[[T; N]; 256] = table.as_slice().try_into().unwrap();
        let mut pixels = vec![T::default(); self.width * height];
        let rows = pixels.chunks_exact_mut(self.width);
        for (row, packed) in rows.zip(packed.chunks_exact(self.packed_width())) {
            let mut groups = row.chunks_exact_mut(N);
            let mut packed = packed.iter();
            for (group, byte) in groups.by_ref().zip(packed.by_ref()) {
                group.copy_from_slice(&table[usize::from(green(byte))]);
            }
            let rest = groups.into_remainder();
            if let Some(byte) = packed.next() {
                rest.copy_from_slice(&table[usize::from(green(byte))][..rest.len()]);
            }
        }
        pixels
    }
}
