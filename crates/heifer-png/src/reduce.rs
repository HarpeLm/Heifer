//! The smallest colour type that keeps every sample of an image.

use std::sync::{Mutex, PoisonError};

use crate::parallel::{for_each, threads};
use crate::{ColorType, Error, Sample};

/// Calls `$function` with the number of channels as a constant.
macro_rules! by_channels {
    ($channels:expr, $function:ident($($argument:expr),*)) => {
        match $channels {
            1 => $function::<S, 1>($($argument),*),
            2 => $function::<S, 2>($($argument),*),
            3 => $function::<S, 3>($($argument),*),
            _ => $function::<S, 4>($($argument),*),
        }
    };
}

/// Pixels looked at before asking whether the others matter.
const PIXELS: usize = 1 << 12;
/// Pixels of the jobs that threads share.
const JOB_PIXELS: usize = 1 << 17;

/// The image to encode.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a, S> {
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// 1 (gray), 2 (gray, alpha), 3 (RGB) or 4 (RGBA).
    pub(crate) channels: usize,
    /// Bits per sample, 8 to 16.
    pub(crate) bits: u32,
    /// Whether the alpha channel counts.
    pub(crate) alpha: bool,
    pub(crate) data: &'a [S],
}

impl<'a, S: Sample> Source<'a, S> {
    fn row(&self, y: usize) -> &'a [S] {
        let length = self.width * self.channels;
        &self.data[y * length..][..length]
    }
}

/// How the pixels are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Format {
    pub(crate) color: ColorType,
    /// Bits per sample, or per index in the palette.
    pub(crate) depth: usize,
    /// The RGBA colours of the palette, those that are not opaque first.
    pub(crate) palette: Vec<[u8; 4]>,
    /// The colour that means a transparent pixel, instead of an alpha channel.
    pub(crate) key: Option<[u16; 3]>,
}

impl Format {
    fn channels(&self) -> usize {
        match self.color {
            ColorType::Gray | ColorType::Palette => 1,
            ColorType::GrayAlpha => 2,
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
        }
    }

    pub(crate) fn bits_per_pixel(&self) -> usize {
        self.channels() * self.depth
    }
}

/// What the samples have in common.
#[derive(Clone, Copy)]
struct Traits {
    /// Every alpha sample is the highest one.
    opaque: bool,
    /// Every alpha sample is the highest one or 0.
    binary: bool,
    /// Red, green and blue are the same.
    gray: bool,
    /// Bits that change when samples of 16 bits are cut to 8 bits, and those of 8 bits to 4, 2
    /// and 1, then extended again.
    lost: [u16; 4],
    /// The bits set in any sample of the source.
    used: u16,
}

impl Traits {
    const ALL: Self = Self {
        opaque: true,
        binary: true,
        gray: true,
        lost: [0; 4],
        used: 0,
    };

    fn and(self, other: Self) -> Self {
        let mut lost = self.lost;
        for (lost, other) in lost.iter_mut().zip(other.lost) {
            *lost |= other;
        }
        Self {
            opaque: self.opaque && other.opaque,
            binary: self.binary && other.binary,
            gray: self.gray && other.gray,
            lost,
            used: self.used | other.used,
        }
    }

    /// The traits of some pixels of `C` channels and `bits` bits.
    fn of<S: Sample, const C: usize>(samples: &[S], bits: u32) -> Self {
        let has_alpha = C == 2 || C == 4;
        let (mut clear, mut soft, mut colour, mut used) = (0u16, 0u16, 0u16, 0u16);
        let mut lost = [0u16; 4];
        for pixel in samples.as_chunks::<C>().0 {
            let first = scale(pixel[0], bits);
            for (channel, &sample) in pixel.iter().enumerate() {
                used |= sample.to_u16();
                let value = scale(sample, bits);
                lost[0] |= (value >> 8 ^ value) & 0xFF;
                if has_alpha && channel == C - 1 {
                    clear |= !value;
                    soft |= if value == 0 { 0 } else { !value };
                } else {
                    colour |= value ^ first;
                    lost[1] |= (value >> 4 ^ value) & 0x0F;
                    lost[2] |= (value >> 2 ^ value) & 0x3F;
                    lost[3] |= (value >> 1 ^ value) & 0x7F;
                }
            }
        }
        Self {
            opaque: clear == 0,
            binary: soft == 0,
            gray: colour == 0,
            lost,
            used,
        }
    }
}

/// The traits of the image. Those that do not matter any more, as `search` is not set or as
/// others are missing, may be wrong.
fn traits<S: Sample>(
    source: &Source<'_, S>,
    search: bool,
    max_threads: usize,
) -> Result<Traits, Error> {
    let row = source.width * source.channels;
    let rows = (JOB_PIXELS / source.width).max(1);
    let every_sample = S::depth(16) == 16 && source.bits < 16;
    let known = |traits: &Traits| {
        !every_sample
            && !(source.alpha && traits.opaque)
            && !(search
                && (source.alpha && traits.binary
                    || traits.gray
                    || source.bits > 8 && traits.lost[0] == 0))
    };
    let all = Mutex::new(Traits::ALL);
    let jobs = source.data.chunks(rows * row);
    let count = threads(max_threads, jobs.len(), source.width * source.height);
    for_each(
        count,
        jobs,
        || (),
        |(), samples| {
            let mut traits = *all.lock().unwrap_or_else(PoisonError::into_inner);
            for samples in samples.chunks(PIXELS * source.channels) {
                if known(&traits) {
                    break;
                }
                let bits = source.bits;
                traits = traits.and(by_channels!(source.channels, traits_of(samples, bits)));
            }
            let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
            *all = all.and(traits);
            Ok(())
        },
    )?;
    let traits = all.into_inner().unwrap_or_else(PoisonError::into_inner);
    if source.bits < 16 && traits.used >> source.bits != 0 {
        return Err(Error::InvalidInput("a sample is above its bit depth"));
    }
    Ok(traits)
}

fn traits_of<S: Sample, const C: usize>(samples: &[S], bits: u32) -> Traits {
    Traits::of::<S, C>(samples, bits)
}

/// The colour of the transparent pixels, if they have only one and no other pixel has it.
fn key<S: Sample, const C: usize>(source: &Source<'_, S>) -> Option<[S; 3]> {
    let pixels = source.data.as_chunks::<C>().0;
    let clear = |pixel: &[S; C]| pixel[C - 1].to_u16() == 0;
    let colour = |pixel: &[S; C]| [0, 1, 2].map(|channel| pixel[channel.min(C - 2)]);
    let key = pixels.iter().find(|pixel| clear(pixel)).map(colour)?;
    let same = |pixel| clear(pixel) == (colour(pixel) == key);
    pixels.iter().all(same).then_some(key)
}

/// The colours of an image in the order in which they appear, and the one of each pixel.
struct Colours {
    list: Vec<[u8; 4]>,
    indices: Vec<u8>,
}

/// The colours of `source`, whose samples fit in 8 bits, or `None` if there are more than `most`,
/// itself at most 256.
fn colours<S: Sample, const C: usize>(source: &Source<'_, S>, most: usize) -> Option<Colours> {
    const SLOT_BITS: u32 = 11;
    // Index plus one of the colour of each hash. The next slots take the others with this hash.
    let mut slots = [0u16; 1 << SLOT_BITS];
    let mut list: Vec<[u8; 4]> = Vec::with_capacity(256);
    let mut indices = Vec::new();
    let mut last = ([0; 4], 0);
    for y in 0..source.height {
        for pixel in source.row(y).as_chunks::<C>().0 {
            let at = |channel: usize| (scale(pixel[channel], source.bits) >> 8) as u8;
            let alpha = if source.alpha { at(C - 1) } else { 255 };
            let colour = if C < 3 {
                [at(0), at(0), at(0), alpha]
            } else {
                [at(0), at(1), at(2), alpha]
            };
            if colour != last.0 || list.is_empty() {
                let hash = u32::from_le_bytes(colour).wrapping_mul(0x9E37_79B1);
                let mut slot = (hash >> (32 - SLOT_BITS)) as usize;
                let index = loop {
                    match usize::from(slots[slot]) {
                        0 if list.len() == most => return None,
                        0 => {
                            list.push(colour);
                            slots[slot] = list.len() as u16;
                            break list.len() - 1;
                        }
                        index if list[index - 1] == colour => break index - 1,
                        _ => slot = (slot + 1) % slots.len(),
                    }
                };
                last = (colour, index as u8);
            }
            indices.push(last.1);
        }
        if y == 0 {
            // The first row of a photo has too many colours already.
            indices.reserve_exact(source.width * (source.height - 1));
        }
    }
    Some(Colours { list, indices })
}

impl Colours {
    /// Puts the colours in the order of the palette.
    fn sort(&mut self) {
        let mut order: Vec<u8> = (0..=255).take(self.list.len()).collect();
        order.sort_by_key(|&index| {
            let [r, g, b, a] = self.list[usize::from(index)];
            let light = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
            (a == 255, a, light)
        });
        let mut places = [0; 256];
        for (place, &index) in (0..=255).zip(&order) {
            places[usize::from(index)] = place;
        }
        self.list = order
            .iter()
            .map(|&index| self.list[usize::from(index)])
            .collect();
        for index in &mut self.indices {
            *index = places[usize::from(*index)];
        }
    }
}

/// The pixels in the way in which they are written.
pub(crate) struct Reduced<'a, S> {
    source: Source<'a, S>,
    pub(crate) format: Format,
    /// The index of each pixel in the palette, if there is one.
    indices: Vec<u8>,
}

impl<'a, S: Sample> Reduced<'a, S> {
    /// Looks for the smallest format of `source`, among gray and colour ones if they are allowed.
    /// Unless `search` is set, only the alpha channel may go.
    pub(crate) fn new(
        source: Source<'a, S>,
        (gray_allowed, colour_allowed): (bool, bool),
        search: bool,
        max_threads: usize,
    ) -> Result<Self, Error> {
        let traits = traits(&source, search || !colour_allowed, max_threads)?;
        let has_alpha = source.alpha && !traits.opaque;
        let is_gray = source.channels < 3;
        if is_gray && !gray_allowed || !colour_allowed && !traits.gray {
            return Err(Error::InvalidInput(
                "the ICC profile is not that of these pixels",
            ));
        }
        let gray = is_gray || !colour_allowed || search && gray_allowed && traits.gray;
        let wide = source.bits > 8 && (!search || traits.lost[0] != 0);
        let mut format = Format {
            color: match (gray, has_alpha) {
                (true, false) => ColorType::Gray,
                (true, true) => ColorType::GrayAlpha,
                (false, false) => ColorType::Rgb,
                (false, true) => ColorType::Rgba,
            },
            depth: if wide { 16 } else { 8 },
            palette: Vec::new(),
            key: None,
        };
        let mut indices = Vec::new();
        if search {
            if has_alpha && traits.binary {
                let key = match source.channels {
                    2 => key::<S, 2>(&source),
                    _ => key::<S, 4>(&source),
                };
                if let Some(key) = key {
                    format.key = Some(key.map(|sample| scale(sample, source.bits)));
                    format.color = if gray {
                        ColorType::Gray
                    } else {
                        ColorType::Rgb
                    };
                }
            }
            if format.color == ColorType::Gray && !wide {
                format.depth = match traits.lost {
                    [_, _, _, 0] => 1,
                    [_, _, 0, _] => 2,
                    [_, 0, _, _] => 4,
                    _ => 8,
                };
            }
            let depth = format.depth;
            format.key = format.key.map(|key| key.map(|value| value >> (16 - depth)));
            // Colours that an index of fewer bits can tell apart.
            let most = match format.bits_per_pixel() {
                0..=1 => 0,
                2 => 2,
                3..=4 => 4,
                5..=8 => 16,
                _ => 256,
            };
            if !wide && colour_allowed && most > 0 {
                let source = Source {
                    alpha: has_alpha,
                    ..source
                };
                if let Some(mut colours) = by_channels!(source.channels, colours(&source, most)) {
                    colours.sort();
                    format = Format {
                        color: ColorType::Palette,
                        depth: match colours.list.len() {
                            0..=2 => 1,
                            3..=4 => 2,
                            5..=16 => 4,
                            _ => 8,
                        },
                        palette: colours.list,
                        key: None,
                    };
                    indices = colours.indices;
                }
            }
        }
        Ok(Self {
            source,
            format,
            indices,
        })
    }

    pub(crate) fn width(&self) -> usize {
        self.source.width
    }

    pub(crate) fn height(&self) -> usize {
        self.source.height
    }

    /// Bytes of a row.
    pub(crate) fn row_bytes(&self) -> usize {
        // Not above the size of the samples, but for the bits of the last byte.
        let bits = self.format.bits_per_pixel();
        self.source.width / 8 * bits + (self.source.width % 8 * bits).div_ceil(8)
    }

    /// Writes the row `y` as in the file.
    pub(crate) fn pack(&self, y: usize, out: &mut [u8]) {
        if self.format.color == ColorType::Palette {
            let width = self.source.width;
            let indices = &self.indices[y * width..][..width];
            return pack_bits(indices.iter().copied(), self.format.depth, out);
        }
        let row = self.source.row(y);
        match self.source.channels {
            1 => self.pack_from::<1>(row, out),
            2 => self.pack_from::<2>(row, out),
            3 => self.pack_from::<3>(row, out),
            _ => self.pack_from::<4>(row, out),
        }
    }

    fn pack_from<const C: usize>(&self, row: &[S], out: &mut [u8]) {
        let pixels = row.as_chunks::<C>().0;
        let depth = self.format.depth;
        if depth < 8 {
            let bits = self.source.bits;
            let gray = pixels
                .iter()
                .map(|pixel| (scale(pixel[0], bits) >> (16 - depth)) as u8);
            return pack_bits(gray, depth, out);
        }
        match self.format.channels() {
            1 => self.store::<C, 1>(pixels, [0], out),
            2 => self.store::<C, 2>(pixels, [0, C - 1], out),
            3 => self.store::<C, 3>(pixels, [0, 1, 2], out),
            _ => self.store::<C, 4>(pixels, [0, 1, 2, 3], out),
        }
    }

    /// Writes the `picks` channels of `pixels`.
    #[inline(always)]
    fn store<const C: usize, const T: usize>(
        &self,
        pixels: &[[S; C]],
        picks: [usize; T],
        out: &mut [u8],
    ) {
        let bits = self.source.bits;
        if self.format.depth == 8 && bits == 8 {
            for (out, pixel) in out.as_chunks_mut::<T>().0.iter_mut().zip(pixels) {
                for (out, &pick) in out.iter_mut().zip(&picks) {
                    *out = pixel[pick].to_u16() as u8;
                }
            }
        } else if self.format.depth == 8 {
            for (out, pixel) in out.as_chunks_mut::<T>().0.iter_mut().zip(pixels) {
                for (out, &pick) in out.iter_mut().zip(&picks) {
                    *out = (scale(pixel[pick], bits) >> 8) as u8;
                }
            }
        } else {
            let out = out.as_chunks_mut::<2>().0.as_chunks_mut::<T>().0;
            for (out, pixel) in out.iter_mut().zip(pixels) {
                for (out, &pick) in out.iter_mut().zip(&picks) {
                    *out = scale(pixel[pick], bits).to_be_bytes();
                }
            }
        }
    }
}

/// A sample of `bits` bits, 8 to 16, extended to 16 bits with its own highest ones.
#[inline(always)]
fn scale<S: Sample>(sample: S, bits: u32) -> u16 {
    let value = u32::from(sample.to_u16());
    (value << (16 - bits) | value >> (2 * bits - 16)) as u16
}

/// Writes values of `depth` bits, the first one in the highest bits.
fn pack_bits(values: impl Iterator<Item = u8>, depth: usize, out: &mut [u8]) {
    if depth == 8 {
        for (out, value) in out.iter_mut().zip(values) {
            *out = value;
        }
        return;
    }
    out.fill(0);
    for (at, value) in values.enumerate() {
        let bit = at * depth;
        out[bit / 8] |= value << (8 - depth - bit % 8);
    }
}
