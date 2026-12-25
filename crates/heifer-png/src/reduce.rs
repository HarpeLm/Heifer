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

/// Pixels for each colour from which a palette is worth its size, measured on small parts of
/// pictures.
const PIXELS_PER_COLOUR: usize = 16;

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
    pub(crate) fn row(&self, y: usize) -> &'a [S] {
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

    fn of_palette(palette: Vec<[u8; 4]>) -> Self {
        Self {
            color: ColorType::Palette,
            depth: match palette.len() {
                0..=2 => 1,
                3..=4 => 2,
                5..=16 => 4,
                _ => 8,
            },
            palette,
            key: None,
        }
    }

    /// Bytes of a row of `width` pixels.
    pub(crate) fn row_bytes(&self, width: usize) -> usize {
        // Not above the size of the samples, but for the bits of the last byte.
        let bits = self.bits_per_pixel();
        width / 8 * bits + (width % 8 * bits).div_ceil(8)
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

    /// The traits of some pixels of `C` channels and `bits` bits, with an alpha channel if `alpha`
    /// is set. One that does not count is not looked at.
    fn of<S: Sample, const C: usize>(samples: &[S], bits: u32, alpha: bool) -> Self {
        let channels = if alpha || C % 2 == 1 { C } else { C - 1 };
        let (mut clear, mut soft, mut colour, mut used) = (0u16, 0u16, 0u16, 0u16);
        let mut lost = [0u16; 4];
        for pixel in samples.as_chunks::<C>().0 {
            let first = scale(pixel[0], bits);
            for (channel, &sample) in pixel[..channels].iter().enumerate() {
                used |= sample.to_u16();
                let value = scale(sample, bits);
                lost[0] |= (value >> 8 ^ value) & 0xFF;
                if alpha && channel == C - 1 {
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

/// The traits of an image. Those that do not matter any more, as `search` is not set or as
/// others are missing, may be wrong.
fn traits_of<S: Sample>(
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
                let (bits, alpha) = (source.bits, source.alpha);
                let own = by_channels!(source.channels, sample_traits(samples, bits, alpha));
                traits = traits.and(own);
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

fn sample_traits<S: Sample, const C: usize>(samples: &[S], bits: u32, alpha: bool) -> Traits {
    Traits::of::<S, C>(samples, bits, alpha)
}

/// The colour of the transparent pixels, if they have only one and no other pixel has it.
fn key<S: Sample, const C: usize>(sources: &[Source<'_, S>]) -> Option<[S; 3]> {
    let clear = |pixel: &[S; C]| pixel[C - 1].to_u16() == 0;
    let colour = |pixel: &[S; C]| [0, 1, 2].map(|channel| pixel[channel.min(C - 2)]);
    // The images whose alpha channel does not count have no transparent pixel.
    let mut with_alpha = sources.iter().filter(|source| source.alpha);
    let key = with_alpha.find_map(|source| {
        source
            .data
            .as_chunks::<C>()
            .0
            .iter()
            .find(|pixel| clear(pixel))
    })?;
    let key = colour(key);
    let same = |source: &Source<'_, S>| {
        source
            .data
            .as_chunks::<C>()
            .0
            .iter()
            .all(|pixel| (source.alpha && clear(pixel)) == (colour(pixel) == key))
    };
    sources.iter().all(same).then_some(key)
}

/// [`Colours::add`], for the macro.
fn add<S: Sample, const C: usize>(
    colours: &mut Colours,
    source: &Source<'_, S>,
    most: usize,
    indices: &mut Vec<u8>,
) -> Option<()> {
    colours.add::<S, C>(source, most, indices)
}

const SLOT_BITS: u32 = 11;

/// At most 256 colours, and where to find them.
struct Colours {
    list: Vec<[u8; 4]>,
    /// Index plus one of the colour of each hash. The next slots take the others with this hash.
    slots: Box<[u16; 1 << SLOT_BITS]>,
    /// The last colour asked for, and its index.
    last: ([u8; 4], u8),
}

impl Colours {
    /// The first colours are those of `list`.
    fn new(list: &[[u8; 4]]) -> Self {
        let mut colours = Self {
            list: Vec::with_capacity(256),
            slots: Box::new([0; 1 << SLOT_BITS]),
            last: ([0; 4], 0),
        };
        for &colour in list {
            colours.index(colour, 256);
        }
        colours
    }

    /// The index of a colour, which is added if there are less than `most` before.
    #[inline(always)]
    fn index(&mut self, colour: [u8; 4], most: usize) -> Option<u8> {
        if colour == self.last.0 && !self.list.is_empty() {
            return Some(self.last.1);
        }
        let hash = u32::from_le_bytes(colour).wrapping_mul(0x9E37_79B1);
        let mut slot = (hash >> (32 - SLOT_BITS)) as usize;
        let index = loop {
            match usize::from(self.slots[slot]) {
                0 if self.list.len() == most => return None,
                0 => {
                    self.list.push(colour);
                    self.slots[slot] = self.list.len() as u16;
                    break self.list.len() - 1;
                }
                index if self.list[index - 1] == colour => break index - 1,
                _ => slot = (slot + 1) % self.slots.len(),
            }
        };
        self.last = (colour, index as u8);
        Some(index as u8)
    }

    /// Adds the indices of the pixels of `source`, whose samples fit in 8 bits. Gives `None` if
    /// there are more than `most` colours, itself at most 256.
    fn add<S: Sample, const C: usize>(
        &mut self,
        source: &Source<'_, S>,
        most: usize,
        indices: &mut Vec<u8>,
    ) -> Option<()> {
        for y in 0..source.height {
            for pixel in source.row(y).as_chunks::<C>().0 {
                let at = |channel: usize| (scale(pixel[channel], source.bits) >> 8) as u8;
                let alpha = if source.alpha { at(C - 1) } else { 255 };
                let colour = if C < 3 {
                    [at(0), at(0), at(0), alpha]
                } else {
                    [at(0), at(1), at(2), alpha]
                };
                indices.push(self.index(colour, most)?);
            }
            if y == 0 {
                // The first row of a photo has too many colours already.
                indices.reserve(source.width * (source.height - 1));
            }
        }
        Some(())
    }
}

/// Puts the colours of a palette in order, and changes the indices in the same way.
fn sort(list: &mut Vec<[u8; 4]>, indices: &mut [u8]) {
    let mut order: Vec<u8> = (0..=255).take(list.len()).collect();
    order.sort_by_key(|&index| {
        let [r, g, b, a] = list[usize::from(index)];
        let light = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
        (a == 255, a, light)
    });
    let mut places = [0; 256];
    for (place, &index) in (0..=255).zip(&order) {
        places[usize::from(index)] = place;
    }
    *list = order
        .iter()
        .map(|&index| list[usize::from(index)])
        .collect();
    for index in indices {
        *index = places[usize::from(*index)];
    }
}

/// The smallest format of images of the same kind, among gray and colour ones if they are
/// allowed, and the indices of all their pixels if it has a palette. Unless `search` is set, only
/// the alpha channel may go.
pub(crate) fn smallest_format<S: Sample>(
    sources: &[Source<'_, S>],
    (gray_allowed, colour_allowed): (bool, bool),
    search: bool,
    max_threads: usize,
) -> Result<(Format, Vec<u8>), Error> {
    let mut traits = Traits::ALL;
    let mut has_alpha = false;
    for source in sources {
        let own = traits_of(source, search || !colour_allowed, max_threads)?;
        has_alpha |= source.alpha && !own.opaque;
        // Alpha samples that do not count may have any value, and are not all looked at.
        traits = traits.and(Traits {
            binary: own.binary || !source.alpha,
            ..own
        });
    }
    let Source { channels, bits, .. } = sources[0];
    let is_gray = channels < 3;
    if is_gray && !gray_allowed || !colour_allowed && !traits.gray {
        return Err(Error::InvalidInput(
            "the ICC profile is not that of these pixels",
        ));
    }
    let gray = is_gray || !colour_allowed || search && gray_allowed && traits.gray;
    let wide = bits > 8 && (!search || traits.lost[0] != 0);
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
    if !search {
        return Ok((format, Vec::new()));
    }
    if has_alpha && traits.binary {
        let key = match channels {
            2 => key::<S, 2>(sources),
            _ => key::<S, 4>(sources),
        };
        if let Some(key) = key {
            format.key = Some(key.map(|sample| scale(sample, bits)));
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
        _ if wide || !colour_allowed => 0,
        0..=1 => 0,
        2 => 2,
        3..=4 => 4,
        5..=8 => 16,
        _ => 256,
    };
    let (mut colours, mut indices) = (Colours::new(&[]), Vec::new());
    let few = most > 0
        && sources.iter().all(|source| {
            by_channels!(channels, add(&mut colours, source, most, &mut indices)).is_some()
        });
    // Nothing compresses the palette, which is larger than what it saves in small images.
    if !few || indices.len() < PIXELS_PER_COLOUR * colours.list.len() {
        return Ok((format, Vec::new()));
    }
    let mut palette = colours.list;
    sort(&mut palette, &mut indices);
    Ok((Format::of_palette(palette), indices))
}

/// The pixels in the way in which they are written.
pub(crate) struct Reduced<'a, S> {
    source: Source<'a, S>,
    pub(crate) format: Format,
    /// The index of each pixel in the palette, if there is one.
    indices: Vec<u8>,
}

impl<'a, S: Sample> Reduced<'a, S> {
    /// The image in the smallest format, found by [`smallest_format`].
    pub(crate) fn new(
        source: Source<'a, S>,
        allowed: (bool, bool),
        search: bool,
        max_threads: usize,
    ) -> Result<Self, Error> {
        let (format, indices) = smallest_format(&[source], allowed, search, max_threads)?;
        Ok(Self {
            source,
            format,
            indices,
        })
    }

    /// The image in a format that several share, found by [`smallest_format`].
    pub(crate) fn with_format(source: Source<'a, S>, format: Format) -> Result<Self, Error> {
        let mut indices = Vec::new();
        if format.color == ColorType::Palette {
            let mut colours = Colours::new(&format.palette);
            let most = format.palette.len();
            by_channels!(
                source.channels,
                add(&mut colours, &source, most, &mut indices)
            )
            .ok_or(Error::InvalidInput("a colour is not in the palette"))?;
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
pub(crate) fn scale<S: Sample>(sample: S, bits: u32) -> u16 {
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
