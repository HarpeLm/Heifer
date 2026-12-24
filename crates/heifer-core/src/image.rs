//! Decoded RGBA images and the geometric transforms of HEIF (crop, rotation, mirror).

/// A sample of a decoded image: `u16` keeps the coded bit depth, `u8` takes half the memory.
/// Only `u8` and `u16` implement it.
pub trait Sample: sealed::Sealed + Copy + Default + PartialEq + Send + Sync {
    /// Bit depth of an image of these samples, for a picture coded on `coded` bits.
    fn depth(coded: u8) -> u8;
    /// A value that fits the depth given by [`Sample::depth`].
    fn from_u16(value: u16) -> Self;
    /// The value of this sample.
    fn to_u16(self) -> u16;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u16 {}
}

impl Sample for u16 {
    fn depth(coded: u8) -> u8 {
        coded
    }
    fn from_u16(value: u16) -> Self {
        value
    }
    fn to_u16(self) -> u16 {
        self
    }
}

impl Sample for u8 {
    fn depth(_coded: u8) -> u8 {
        8
    }
    fn from_u16(value: u16) -> Self {
        value as u8
    }
    fn to_u16(self) -> u16 {
        u16::from(self)
    }
}

/// A decoded image: interleaved RGBA samples at `bit_depth` bits.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Image<S = u16> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bits per sample (8 for most photos, 10 for HDR).
    pub bit_depth: u8,
    /// Whether the alpha channel carries information (otherwise it is fully opaque).
    pub has_alpha: bool,
    /// RGBA samples, row-major, 4 values per pixel.
    pub data: Vec<S>,
}

impl<S> Image<S> {
    /// An image made of `data`: RGBA samples, row-major, 4 values per pixel. The encoding functions
    /// reject data whose length does not match the size.
    pub const fn new(
        width: u32,
        height: u32,
        bit_depth: u8,
        has_alpha: bool,
        data: Vec<S>,
    ) -> Self {
        Self {
            width,
            height,
            bit_depth,
            has_alpha,
            data,
        }
    }
}

impl Image {
    /// Creates an image filled with one RGBA colour.
    pub fn filled(width: u32, height: u32, bit_depth: u8, rgba: [u16; 4]) -> Self {
        Self::filled_samples(width, height, bit_depth, rgba)
    }
}

impl<S: Sample> Image<S> {
    /// Like [`Image::filled`], for an image of `S` samples.
    pub fn filled_samples(width: u32, height: u32, bit_depth: u8, rgba: [S; 4]) -> Self {
        let n = width as usize * height as usize;
        // An all-zero image is allocated zeroed by the system, which costs nothing upfront.
        let data = if rgba == [S::default(); 4] {
            vec![S::default(); n * 4]
        } else {
            rgba.repeat(n)
        };
        Self {
            width,
            height,
            bit_depth,
            has_alpha: false,
            data,
        }
    }

    /// Maximum sample value.
    pub fn max_value(&self) -> u16 {
        ((1u32 << self.bit_depth.clamp(1, 16)) - 1) as u16
    }

    fn pixel(&self, x: u32, y: u32) -> [u16; 4] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.data[i].to_u16(),
            self.data[i + 1].to_u16(),
            self.data[i + 2].to_u16(),
            self.data[i + 3].to_u16(),
        ]
    }

    /// Builds a `width`×`height` image whose pixel (x, y) is the pixel `src(x, y)` of `self`.
    /// Works in 32×32 tiles so that rotations stay cache-friendly.
    fn remap(&self, width: u32, height: u32, src: impl Fn(u32, u32) -> (u32, u32)) -> Self {
        const TILE: u32 = 32;
        let mut data = vec![S::default(); width as usize * height as usize * 4];
        for ty in (0..height).step_by(TILE as usize) {
            for tx in (0..width).step_by(TILE as usize) {
                for y in ty..(ty + TILE).min(height) {
                    for x in tx..(tx + TILE).min(width) {
                        let (sx, sy) = src(x, y);
                        let i = (sy as usize * self.width as usize + sx as usize) * 4;
                        let o = (y as usize * width as usize + x as usize) * 4;
                        data[o..o + 4].copy_from_slice(&self.data[i..i + 4]);
                    }
                }
            }
        }
        Self {
            width,
            height,
            data,
            ..*self
        }
    }

    /// Crops to the rectangle at (`x`, `y`) of size `w`×`h` (clamped to the image).
    pub fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> Self {
        let x = x.min(self.width);
        let y = y.min(self.height);
        let w = w.min(self.width - x);
        let h = h.min(self.height - y);
        self.remap(w, h, |px, py| (px + x, py + y))
    }

    /// [`crop`](Self::crop) without a second image in memory.
    pub fn into_cropped(mut self, x: u32, y: u32, w: u32, h: u32) -> Self {
        let (x, y) = (x.min(self.width), y.min(self.height));
        let (w, h) = (w.min(self.width - x), h.min(self.height - y));
        let (row, len) = (self.width as usize * 4, w as usize * 4);
        let start = y as usize * row + x as usize * 4;
        // Rows only move towards the start, over samples already moved or cropped out.
        if len != row || start != 0 {
            for r in 0..h as usize {
                let from = start + r * row;
                self.data.copy_within(from..from + len, r * len);
            }
        }
        self.data.truncate(h as usize * len);
        self.data.shrink_to_fit();
        (self.width, self.height) = (w, h);
        self
    }

    /// Rotates anti-clockwise by `quarters` × 90° (`irot`).
    pub fn rotate_ccw(&self, quarters: u8) -> Self {
        let (w, h) = (self.width, self.height);
        match quarters % 4 {
            1 => self.remap(h, w, |x, y| (w - 1 - y, x)),
            2 => self.remap(w, h, |x, y| (w - 1 - x, h - 1 - y)),
            3 => self.remap(h, w, |x, y| (y, h - 1 - x)),
            _ => self.clone(),
        }
    }

    /// Mirrors the image (`imir`): `top_bottom` flips around the horizontal axis, otherwise
    /// around the vertical axis (left-right).
    pub fn mirror(&self, top_bottom: bool) -> Self {
        let (w, h) = (self.width, self.height);
        if top_bottom {
            self.remap(w, h, |x, y| (x, h - 1 - y))
        } else {
            self.remap(w, h, |x, y| (w - 1 - x, y))
        }
    }

    /// Draws `src` at (`x0`, `y0`) (may be negative or overflow), blending with its alpha.
    pub fn draw(&mut self, src: &Self, x0: i64, y0: i64) {
        let max = u32::from(src.max_value());
        let dst_max = u32::from(self.max_value());
        let same_depth = src.bit_depth == self.bit_depth;
        // Converts a sample from the source bit depth to the canvas bit depth.
        let shift_to = move |v: u16| -> u16 {
            if same_depth {
                v
            } else {
                ((u32::from(v) * dst_max + max / 2) / max) as u16
            }
        };
        for sy in 0..src.height {
            let y = y0 + i64::from(sy);
            if y < 0 || y >= i64::from(self.height) {
                continue;
            }
            for sx in 0..src.width {
                let x = x0 + i64::from(sx);
                if x < 0 || x >= i64::from(self.width) {
                    continue;
                }
                let s = src.pixel(sx, sy);
                let i = (y as usize * self.width as usize + x as usize) * 4;
                let a = u32::from(s[3]);
                for (d, &sc) in self.data[i..i + 3].iter_mut().zip(&s[..3]) {
                    let (fg, bg) = (u32::from(shift_to(sc)), u32::from(d.to_u16()));
                    *d = S::from_u16(((fg * a + bg * (max - a) + max / 2) / max) as u16);
                }
                let below = u32::from(self.data[i + 3].to_u16());
                let alpha = u32::from(shift_to(s[3])) + below * (max - a) / max;
                self.data[i + 3] = S::from_u16(alpha.min(dst_max) as u16);
            }
        }
        self.has_alpha |= src.has_alpha;
    }
}

impl Image {
    /// Converts to 8-bit RGBA, rounding higher bit depths. Samples above [`max_value`](Self::max_value)
    /// give 255.
    pub fn to_rgba8(&self) -> Vec<u8> {
        if self.bit_depth == 8 {
            return self.data.iter().map(|&v| v.min(255) as u8).collect();
        }
        let lut = self.to_8bit_table();
        let to_8bit = |&v: &u16| lut.get(usize::from(v)).copied().unwrap_or(255);
        self.data.iter().map(to_8bit).collect()
    }

    /// Like [`to_rgba8`](Self::to_rgba8), dropping alpha.
    pub fn to_rgb8(&self) -> Vec<u8> {
        let lut = self.to_8bit_table();
        let mut out = Vec::with_capacity(self.data.len() / 4 * 3);
        for p in self.data.chunks_exact(4) {
            out.extend([p[0], p[1], p[2]].map(|v| lut.get(usize::from(v)).copied().unwrap_or(255)));
        }
        out
    }

    /// Converts to 8-bit BGRA, rounding higher bit depths. Samples above [`max_value`](Self::max_value)
    /// give 255.
    pub fn to_bgra8(&self) -> Vec<u8> {
        let lut = self.to_8bit_table();
        let mut out = Vec::with_capacity(self.data.len());
        for p in self.data.chunks_exact(4) {
            out.extend(
                [p[2], p[1], p[0], p[3]].map(|v| lut.get(usize::from(v)).copied().unwrap_or(255)),
            );
        }
        out
    }

    /// Like [`to_bgra8`](Self::to_bgra8), dropping alpha.
    pub fn to_bgr8(&self) -> Vec<u8> {
        let lut = self.to_8bit_table();
        let mut out = Vec::with_capacity(self.data.len() / 4 * 3);
        for p in self.data.chunks_exact(4) {
            out.extend([p[2], p[1], p[0]].map(|v| lut.get(usize::from(v)).copied().unwrap_or(255)));
        }
        out
    }

    /// 8-bit value of every possible sample, rounded.
    fn to_8bit_table(&self) -> Vec<u8> {
        let max = u32::from(self.max_value());
        (0..=max)
            .map(|v| ((v * 255 + max / 2) / max) as u8)
            .collect()
    }
}

impl Image<u8> {
    /// The RGB samples, dropping alpha in place, so the image is not held twice.
    pub fn into_rgb8(self) -> Vec<u8> {
        let mut data = self.data;
        let pixels = data.len() / 4;
        for i in 1..pixels {
            data.copy_within(i * 4..i * 4 + 3, i * 3);
        }
        data.truncate(pixels * 3);
        data.shrink_to_fit();
        data
    }

    /// The BGRA samples, swapping red and blue in place so the image is not held twice.
    pub fn into_bgra8(self) -> Vec<u8> {
        let mut data = self.data;
        for p in data.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        data
    }

    /// The BGR samples, swapping red and blue and dropping alpha in place so the image is not held
    /// twice.
    pub fn into_bgr8(self) -> Vec<u8> {
        let mut data = self.data;
        let pixels = data.len() / 4;
        for i in 0..pixels {
            let src = i * 4;
            let dst = i * 3;
            let [r, g, b] = [data[src], data[src + 1], data[src + 2]];
            data[dst] = b;
            data[dst + 1] = g;
            data[dst + 2] = r;
        }
        data.truncate(pixels * 3);
        data.shrink_to_fit();
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_above_the_bit_depth_give_255() {
        for bit_depth in [0, 1, 8, 10, 16, 99] {
            let image = Image::filled(1, 1, bit_depth, [0, u16::MAX, u16::MAX, u16::MAX]);
            assert_eq!(image.to_rgba8(), [0, 255, 255, 255], "{bit_depth}");
            assert_eq!(image.to_rgb8(), [0, 255, 255], "{bit_depth}");
        }
    }

    fn numbered(w: u32, h: u32) -> Image {
        let data = (0..w * h).flat_map(|i| [i as u16, 0, 0, 255]).collect();
        Image {
            width: w,
            height: h,
            bit_depth: 8,
            has_alpha: false,
            data,
        }
    }

    fn reds(img: &Image) -> Vec<u16> {
        img.data.chunks(4).map(|p| p[0]).collect()
    }

    #[test]
    fn rotations_and_mirrors() {
        // 3×2 image:  0 1 2
        //             3 4 5
        let img = numbered(3, 2);
        assert_eq!(reds(&img.rotate_ccw(1)), vec![2, 5, 1, 4, 0, 3]);
        assert_eq!(reds(&img.rotate_ccw(2)), vec![5, 4, 3, 2, 1, 0]);
        assert_eq!(reds(&img.rotate_ccw(3)), vec![3, 0, 4, 1, 5, 2]);
        assert_eq!(reds(&img.mirror(false)), vec![2, 1, 0, 5, 4, 3]);
        assert_eq!(reds(&img.mirror(true)), vec![3, 4, 5, 0, 1, 2]);
        assert_eq!(reds(&img.crop(1, 1, 5, 5)), vec![4, 5]);
    }

    #[test]
    fn into_cropped_matches_crop() {
        let img = numbered(5, 4);
        for (x, y, w, h) in [
            (0, 0, 5, 4),
            (0, 0, 3, 2),
            (2, 0, 3, 4),
            (0, 1, 5, 3),
            (1, 2, 9, 9),
            (9, 9, 1, 1),
        ] {
            assert_eq!(img.clone().into_cropped(x, y, w, h), img.crop(x, y, w, h));
        }
    }

    #[test]
    fn into_rgb8_drops_alpha_in_place() {
        let image = Image::<u8> {
            width: 2,
            height: 1,
            bit_depth: 8,
            has_alpha: false,
            data: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        assert_eq!(image.into_rgb8(), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn bgr_and_bgra_conversions() {
        let img16 = Image {
            width: 2,
            height: 1,
            bit_depth: 10,
            has_alpha: true,
            data: vec![0, 512, 1023, 1023, 1023, 0, 0, 512],
        };
        assert_eq!(img16.to_bgra8(), vec![255, 128, 0, 255, 0, 0, 255, 128]);
        assert_eq!(img16.to_bgr8(), vec![255, 128, 0, 0, 0, 255]);

        let img8 = Image::<u8> {
            width: 2,
            height: 1,
            bit_depth: 8,
            has_alpha: true,
            data: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        assert_eq!(img8.clone().into_bgra8(), vec![3, 2, 1, 4, 7, 6, 5, 8]);
        assert_eq!(img8.into_bgr8(), vec![3, 2, 1, 7, 6, 5]);
    }

    #[test]
    fn draw_with_alpha() {
        let mut canvas = Image::filled(2, 1, 8, [0, 0, 0, 255]);
        let mut src = Image::filled(1, 1, 8, [255, 255, 255, 128]);
        src.has_alpha = true;
        canvas.draw(&src, 1, 0);
        assert_eq!(&canvas.data[4..7], &[128, 128, 128]);
        assert_eq!(&canvas.data[0..3], &[0, 0, 0]);
        canvas.draw(&src, -5, 0); // fully outside: no effect, no panic
    }

    /// `imir` axis 0 is a top-bottom flip, which is what the decoder asks for.
    #[test]
    fn mirror_top_bottom_exchanges_rows() {
        let image = Image::<u8> {
            width: 1,
            height: 2,
            bit_depth: 8,
            has_alpha: false,
            data: vec![1, 1, 1, 255, 2, 2, 2, 255],
        };
        let flipped = image.mirror(true);
        assert_eq!(&flipped.data[..4], &[2, 2, 2, 255]);
        assert_eq!(&flipped.data[4..], &[1, 1, 1, 255]);
        // Left-right leaves a one-column image alone.
        assert_eq!(image.mirror(false), image);

        let row = Image::<u8> {
            width: 2,
            height: 1,
            bit_depth: 8,
            has_alpha: false,
            data: vec![1, 1, 1, 255, 2, 2, 2, 255],
        };
        assert_eq!(row.mirror(false).data, vec![2, 2, 2, 255, 1, 1, 1, 255]);
    }

    /// Found by review: an opaque image drawn on a transparent canvas stayed invisible.
    #[test]
    fn draw_opaque_on_transparent() {
        let mut canvas = Image::filled(1, 1, 8, [0; 4]);
        canvas.has_alpha = true;
        canvas.draw(&Image::filled(1, 1, 10, [1023; 4]), 0, 0);
        assert_eq!(canvas.data, [255; 4]);
    }
}
