//! Files with one image.

use std::borrow::Cow;

use crate::vp8l::MAX_SIZE;
use crate::{Error, SpeedPreset, alpha, riff, vp8, vp8l};

/// Settings of [`encode`] and of [`AnimationEncoder`](crate::AnimationEncoder).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Config<'a> {
    /// Whether to keep the pixels exactly, with the VP8L format, instead of lossy VP8.
    pub lossless: bool,
    /// How near to the pixels lossless files stay, from 0 to 100, on the scale of libwebp's
    /// `cwebp`: 100, the default, keeps them exactly, and each 20 less about doubles the
    /// differences allowed, for smaller files. Flat areas and alpha are always kept. Ignored
    /// unless `lossless` is set, and in animations.
    pub near_lossless: u8,
    /// Quality from 0 (smallest files) to 100, on the scale of libwebp's `cwebp`. Ignored when
    /// `lossless` is set. Alpha is always kept exactly.
    pub quality: f32,
    /// Speed and compression trade-off.
    pub speed: SpeedPreset,
    /// Number of threads (`0` = one per core; always one on WASM). The output does not depend on
    /// it.
    pub threads: usize,
    /// Whether lossy pictures are converted for sharper edges between colours, more slowly.
    pub sharp_yuv: bool,
    /// ICC colour profile to store.
    pub icc: Option<&'a [u8]>,
    /// Exif metadata to store: a TIFF structure, without the `Exif\0\0` prefix of JPEG.
    pub exif: Option<&'a [u8]>,
    /// XMP metadata to store.
    pub xmp: Option<&'a [u8]>,
}

impl Default for Config<'_> {
    fn default() -> Self {
        Self {
            lossless: false,
            near_lossless: 100,
            quality: 75.0,
            speed: SpeedPreset::Medium,
            threads: 0,
            sharp_yuv: false,
            icc: None,
            exif: None,
            xmp: None,
        }
    }
}

impl<'a> Config<'a> {
    /// Sets [`lossless`](Self::lossless).
    #[must_use]
    pub const fn with_lossless(mut self, lossless: bool) -> Self {
        self.lossless = lossless;
        self
    }

    /// Sets [`near_lossless`](Self::near_lossless).
    #[must_use]
    pub const fn with_near_lossless(mut self, level: u8) -> Self {
        self.near_lossless = level;
        self
    }

    /// Sets [`quality`](Self::quality).
    #[must_use]
    pub const fn with_quality(mut self, quality: f32) -> Self {
        self.quality = quality;
        self
    }

    /// Sets [`speed`](Self::speed).
    #[must_use]
    pub const fn with_speed(mut self, speed: SpeedPreset) -> Self {
        self.speed = speed;
        self
    }

    /// Sets [`threads`](Self::threads).
    #[must_use]
    pub const fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// Sets [`sharp_yuv`](Self::sharp_yuv).
    #[must_use]
    pub const fn with_sharp_yuv(mut self, sharp_yuv: bool) -> Self {
        self.sharp_yuv = sharp_yuv;
        self
    }

    /// Sets [`icc`](Self::icc).
    #[must_use]
    pub const fn with_icc(mut self, icc: Option<&'a [u8]>) -> Self {
        self.icc = icc;
        self
    }

    /// Sets [`exif`](Self::exif).
    #[must_use]
    pub const fn with_exif(mut self, exif: Option<&'a [u8]>) -> Self {
        self.exif = exif;
        self
    }

    /// Sets [`xmp`](Self::xmp).
    #[must_use]
    pub const fn with_xmp(mut self, xmp: Option<&'a [u8]>) -> Self {
        self.xmp = xmp;
        self
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        if !self.lossless && !(0.0..=100.0).contains(&self.quality) {
            return Err(Error::InvalidInput("the quality is not within 0 to 100"));
        }
        if self.near_lossless > 100 {
            return Err(Error::InvalidInput(
                "the near-lossless level is not within 0 to 100",
            ));
        }
        Ok(())
    }
}

/// Encodes an RGBA picture as a WebP file.
///
/// Lossy files keep alpha exactly, but not the colours of fully transparent pixels. Lossless files
/// keep everything.
pub fn encode(width: u32, height: u32, rgba: &[u8], config: &Config<'_>) -> Result<Vec<u8>, Error> {
    check_size(width, height)?;
    if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return Err(Error::InvalidInput("the pixels do not match the size"));
    }
    config.check()?;
    let image = Image::encode(width, height, rgba, config, true)?;
    let metadata = [config.icc, config.exif, config.xmp];
    if image.alpha.is_none() && metadata == [None; 3] {
        return riff::file(&image.chunks());
    }
    let flags = if has_alpha(rgba) { riff::HAS_ALPHA } else { 0 };
    riff::extended(width, height, flags, metadata, &image.chunks())
}

pub(crate) fn check_size(width: u32, height: u32) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidInput("the picture is empty"));
    }
    if width > MAX_SIZE || height > MAX_SIZE {
        return Err(Error::Unsupported(
            "WebP pictures over 16383 pixels wide or high",
        ));
    }
    Ok(())
}

pub(crate) fn has_alpha(rgba: &[u8]) -> bool {
    // By blocks, for vector instructions.
    rgba.chunks(1 << 12)
        .any(|block| block.chunks_exact(4).fold(255, |a, px| a & px[3]) != 255)
}

/// The compressed pixels of a file or of a frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Image {
    /// Payload of the `ALPH` chunk, for lossy images with transparent pixels.
    pub alpha: Option<Vec<u8>>,
    pub lossless: bool,
    pub data: Vec<u8>,
}

impl Image {
    /// Encodes pixels of a valid size. `exact` is whether lossless images keep the colours of
    /// fully transparent pixels: false for frames of animations, which build on each other, so
    /// that these are never near-lossless.
    pub fn encode(
        width: u32,
        height: u32,
        rgba: &[u8],
        config: &Config<'_>,
        exact: bool,
    ) -> Result<Self, Error> {
        let Config { speed, threads, .. } = *config;
        if config.lossless {
            let near = if exact { config.near_lossless } else { 100 };
            return Ok(Self {
                alpha: None,
                lossless: true,
                data: vp8l::encode_pixels(width, height, rgba, speed, exact, near, threads)?,
            });
        }
        let lossy = vp8::Config::default()
            .with_quality(config.quality)
            .with_speed(speed)
            .with_sharp_yuv(config.sharp_yuv)
            .with_threads(threads);
        let alpha = if has_alpha(rgba) {
            let plane: Vec<u8> = rgba.chunks_exact(4).map(|px| px[3]).collect();
            Some(alpha::encode(width, height, &plane, speed, threads)?)
        } else {
            None
        };
        let visible = if alpha.is_some() {
            fill_hidden(width as usize, rgba.into())
        } else {
            rgba.into()
        };
        Ok(Self {
            alpha,
            lossless: false,
            data: vp8::encode(width, height, &visible, &lossy)?,
        })
    }

    /// Bytes of the chunks.
    pub fn len(&self) -> usize {
        let chunk = |data: &[u8]| 8 + data.len().next_multiple_of(2);
        chunk(&self.data) + self.alpha.as_deref().map_or(0, chunk)
    }

    /// The chunks, in the order of the file.
    pub fn chunks(&self) -> Vec<riff::Chunk<'_>> {
        let alpha = self.alpha.iter().map(|data| (*b"ALPH", &data[..]));
        let fourcc = if self.lossless { *b"VP8L" } else { *b"VP8 " };
        alpha.chain([(fourcc, &self.data[..])]).collect()
    }
}

/// Side of a macroblock.
const MB: usize = 16;

/// Replaces the colours of fully transparent pixels by some that take few bits in a VP8 image: the
/// mean of the visible ones around, or in macroblocks without any what VP8 is likely to predict.
pub(crate) fn fill_hidden(width: usize, rgba: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    const BLOCK: usize = 8;
    if rgba.chunks_exact(4).all(|px| px[3] != 0) {
        return rgba;
    }
    let height = rgba.len() / (width * 4);
    let mut out = rgba.into_owned();
    for y in (0..height).step_by(MB) {
        for x in (0..width).step_by(MB) {
            let mb = Area::new(x, y, MB, width, height);
            let hidden: usize = (mb.y..mb.bottom)
                .map(|y| {
                    let row = &out[(y * width + mb.x) * 4..(y * width + mb.right) * 4];
                    let hidden = row.chunks_exact(4).map(|px| u8::from(px[3] == 0));
                    usize::from(hidden.sum::<u8>())
                })
                .sum();
            if hidden == 0 {
                continue;
            }
            let visible = |px: &[u8]| px[3] != 0;
            let any = hidden < (mb.right - mb.x) * (mb.bottom - mb.y);
            let shown = any.then(|| mean(&out, width, mb.pixels(), visible));
            let Some(colour) = shown.flatten() else {
                let above = (mb.x..mb.right).filter(|_| y > 0).map(|x| (x, y - 1));
                let left = (mb.y..mb.bottom).filter(|_| x > 0).map(|y| (x - 1, y));
                // VP8 starts from the middle of the range.
                let colour = mean(&out, width, above.chain(left), |_| true).unwrap_or([130; 3]);
                mb.fill(&mut out, width, colour);
                continue;
            };
            for y in (mb.y..mb.bottom).step_by(BLOCK) {
                for x in (mb.x..mb.right).step_by(BLOCK) {
                    let block = Area::new(x, y, BLOCK, width, height);
                    let near = mean(&out, width, block.pixels(), visible);
                    block.fill(&mut out, width, near.unwrap_or(colour));
                }
            }
        }
    }
    out.into()
}

/// A square block, cut to the picture.
struct Area {
    x: usize,
    y: usize,
    right: usize,
    bottom: usize,
}

impl Area {
    fn new(x: usize, y: usize, side: usize, width: usize, height: usize) -> Self {
        Self {
            x,
            y,
            right: (x + side).min(width),
            bottom: (y + side).min(height),
        }
    }

    fn pixels(&self) -> impl Iterator<Item = (usize, usize)> + use<> {
        let columns = self.x..self.right;
        (self.y..self.bottom).flat_map(move |y| columns.clone().map(move |x| (x, y)))
    }

    /// Gives `colour` to the fully transparent pixels.
    fn fill(&self, rgba: &mut [u8], width: usize, colour: [u8; 3]) {
        let [r, g, b] = colour;
        for y in self.y..self.bottom {
            let row = &mut rgba[(y * width + self.x) * 4..(y * width + self.right) * 4];
            for px in row.as_chunks_mut().0 {
                *px = if px[3] == 0 { [r, g, b, 0] } else { *px };
            }
        }
    }
}

/// Mean colour of the pixels that `keep` accepts, or none when there are none.
fn mean(
    rgba: &[u8],
    width: usize,
    pixels: impl Iterator<Item = (usize, usize)>,
    keep: impl Fn(&[u8]) -> bool,
) -> Option<[u8; 3]> {
    let mut sum = [0u32; 3];
    let mut count = 0;
    for (x, y) in pixels {
        let px = &rgba[(y * width + x) * 4..][..4];
        if keep(px) {
            sum.iter_mut()
                .zip(px)
                .for_each(|(s, &v)| *s += u32::from(v));
            count += 1;
        }
    }
    (count > 0).then(|| sum.map(|s| ((s + count / 2) / count) as u8))
}
