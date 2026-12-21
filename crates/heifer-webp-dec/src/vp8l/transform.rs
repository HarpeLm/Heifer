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
    fn row(&self, y: usize, width: usize) -> &[Pixel] {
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
/// a predictor: it needs the row above as it left it.
pub(super) fn undo_in_place(transforms: &[Transform], pixels: &mut [Pixel], width: usize) {
    // The row above and, after its last pixel, the first pixel of the current row: that is the top
    // right neighbour of the last column.
    let mut above = vec![[0; 4]; width + 1];
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        for transform in transforms.iter().rev() {
            match transform {
                Transform::Predictor(blocks) => {
                    if y == 0 {
                        row[0] = add(row[0], [0, 0, 0, 255]);
                        left(&[], row);
                    } else {
                        row[0] = add(row[0], above[0]);
                        above[width] = row[0];
                        predict_row(blocks.row(y, width), blocks.bits, &above, row);
                    }
                    above[..width].copy_from_slice(row);
                }
                Transform::Color(blocks) => {
                    let blocks_row = blocks.row(y, width);
                    for (block, element) in row.chunks_mut(1 << blocks.bits).zip(blocks_row) {
                        undo_color(*element, block);
                    }
                }
                Transform::SubtractGreen => add_green(row),
                Transform::Palette(_) => unreachable!("palettes change the image size"),
            }
        }
    }
}

fn add_green(row: &mut [Pixel]) {
    for pixel in row {
        let [r, g, b, a] = *pixel;
        *pixel = [r.wrapping_add(g), g, b.wrapping_add(g), a];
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

#[inline(always)]
fn add(a: Pixel, b: Pixel) -> Pixel {
    let (a, b) = (u32::from_le_bytes(a), u32::from_le_bytes(b));
    let low = (a & 0x00FF_00FF).wrapping_add(b & 0x00FF_00FF) & 0x00FF_00FF;
    let high = (a & 0xFF00_FF00).wrapping_add(b & 0xFF00_FF00) & 0xFF00_FF00;
    (low | high).to_le_bytes()
}

#[inline(always)]
fn average(a: Pixel, b: Pixel) -> Pixel {
    let (a, b) = (u32::from_le_bytes(a), u32::from_le_bytes(b));
    ((a & b) + (((a ^ b) & 0xFEFE_FEFE) >> 1)).to_le_bytes()
}

/// Adds the predictions to a row after its first pixel. `above` starts at the pixel above that
/// one and ends with the first pixel of `row`.
fn predict_row(modes: &[Pixel], bits: u32, above: &[Pixel], row: &mut [Pixel]) {
    let width = row.len();
    let mut block = 0;
    let mut x = 1;
    while x < width {
        block = block.max(x >> bits);
        let mode = modes[block][1] & 15;
        let run = modes[block..]
            .iter()
            .take_while(|m| m[1] & 15 == mode)
            .count();
        block += run;
        let end = (block << bits).min(width);
        // Both start one pixel before the run, and `above` ends one pixel after it.
        predict(mode, &above[x - 1..=end], &mut row[x - 1..end]);
        x = end;
    }
}

/// Undoes one predictor on `row[1..]`; `row[0]` is the pixel on the left, `above` the row above
/// from its top left.
fn predict(mode: u8, above: &[Pixel], row: &mut [Pixel]) {
    match mode {
        1 => left(above, row),
        2 => from_above(above, row, |_, t, _| t),
        3 => from_above(above, row, |_, _, tr| tr),
        4 => from_above(above, row, |tl, _, _| tl),
        5 => serial(above, row, |l, _, t, tr| average(average(l, tr), t)),
        6 => serial(above, row, |l, tl, _, _| average(l, tl)),
        7 => serial(above, row, |l, _, t, _| average(l, t)),
        8 => from_above(above, row, |tl, t, _| average(tl, t)),
        9 => from_above(above, row, |_, t, tr| average(t, tr)),
        10 => serial(above, row, |l, tl, t, tr| {
            average(average(l, tl), average(t, tr))
        }),
        11 => serial(above, row, select),
        12 => serial(above, row, |l, tl, t, _| {
            std::array::from_fn(|c| {
                (i16::from(l[c]) + i16::from(t[c]) - i16::from(tl[c])).clamp(0, 255) as u8
            })
        }),
        13 => serial(above, row, |l, tl, t, _| {
            let mean = average(l, t);
            std::array::from_fn(|c| {
                let mean = i16::from(mean[c]);
                (mean + (mean - i16::from(tl[c])) / 2).clamp(0, 255) as u8
            })
        }),
        // 14 and 15 are not in the specification; libwebp reads them as 0.
        _ => from_above(above, row, |_, _, _| [0, 0, 0, 255]),
    }
}

fn left(_: &[Pixel], row: &mut [Pixel]) {
    let mut l = row[0];
    for pixel in &mut row[1..] {
        l = add(*pixel, l);
        *pixel = l;
    }
}

/// Predictions that do not use the pixel on the left.
#[inline(always)]
fn from_above(above: &[Pixel], row: &mut [Pixel], f: impl Fn(Pixel, Pixel, Pixel) -> Pixel) {
    let row = &mut row[1..];
    let count = row.len();
    let (tl, t, tr) = (&above[..count], &above[1..=count], &above[2..count + 2]);
    for (((pixel, &tl), &t), &tr) in row.iter_mut().zip(tl).zip(t).zip(tr) {
        *pixel = add(*pixel, f(tl, t, tr));
    }
}

/// Predictions that need the pixel on the left, called with left, top left, top, top right.
#[inline(always)]
fn serial(above: &[Pixel], row: &mut [Pixel], f: impl Fn(Pixel, Pixel, Pixel, Pixel) -> Pixel) {
    let mut l = row[0];
    for (pixel, above) in row[1..].iter_mut().zip(above.windows(3)) {
        l = add(*pixel, f(l, above[0], above[1], above[2]));
        *pixel = l;
    }
}

#[inline(always)]
fn select(l: Pixel, tl: Pixel, t: Pixel, _: Pixel) -> Pixel {
    // Distance of `l + t - tl` to l, then to t.
    let to_left: u32 = (0..4).map(|c| u32::from(t[c].abs_diff(tl[c]))).sum();
    let to_top: u32 = (0..4).map(|c| u32::from(l[c].abs_diff(tl[c]))).sum();
    if to_left < to_top { l } else { t }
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
            1 => self.unpack::<2>(&pixels, height),
            2 => self.unpack::<4>(&pixels, height),
            _ => self.unpack::<8>(&pixels, height),
        }
    }

    fn unpack<const N: usize>(&self, packed: &[Pixel], height: usize) -> Vec<Pixel> {
        let index_bits = 8 / N;
        // The pixels of every packed byte.
        let table: Vec<[Pixel; N]> = (0..256usize)
            .map(|byte| {
                std::array::from_fn(|i| {
                    self.colors[byte >> (i * index_bits) & ((1 << index_bits) - 1)]
                })
            })
            .collect();
        let table: &[[Pixel; N]; 256] = table.as_slice().try_into().unwrap();
        let mut pixels = vec![[0; 4]; self.width * height];
        let rows = pixels.chunks_exact_mut(self.width);
        for (row, packed) in rows.zip(packed.chunks_exact(self.packed_width())) {
            let mut groups = row.chunks_exact_mut(N);
            let mut packed = packed.iter();
            for (group, byte) in groups.by_ref().zip(packed.by_ref()) {
                group.copy_from_slice(&table[usize::from(byte[1])]);
            }
            let rest = groups.into_remainder();
            if let Some(byte) = packed.next() {
                rest.copy_from_slice(&table[usize::from(byte[1])][..rest.len()]);
            }
        }
        pixels
    }
}
