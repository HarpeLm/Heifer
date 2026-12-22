//! Entropy-coded images: prefix code groups, LZ77 copies and the colour cache (RFC 9649 §3.6).

use super::Pixel;
use super::bits::BitReader;
use super::prefix::{CodeLengths, Entry, Table, lookup};
use crate::Error;

/// Pixels allocated after the image, so that short copies can write whole blocks of `COPY`.
pub(super) const SLACK: usize = COPY;
const COPY: usize = 8;

/// What is kept of each pixel while reading an image.
pub(super) trait Texel: Copy + PartialEq {
    const ZERO: Self;
    /// Most pixels in an entry of the table of `Start`.
    const PER_LOOKUP: usize;

    fn new(pixel: u32) -> Self;
    /// The whole pixel, whose hash is the slot in the colour cache.
    fn pixel(self) -> u32;
    /// The pixels in the value of an entry of the table of `Start`.
    fn unpack(value: u32) -> [Self; 2];
}

impl Texel for Pixel {
    const ZERO: Self = [0; 4];
    const PER_LOOKUP: usize = 1;

    #[inline(always)]
    fn new(pixel: u32) -> Self {
        pixel.to_le_bytes()
    }

    #[inline(always)]
    fn pixel(self) -> u32 {
        u32::from_le_bytes(self)
    }

    #[inline(always)]
    fn unpack(value: u32) -> [Self; 2] {
        [Self::new(value); 2]
    }
}

/// Green and alpha, for images whose red and blue are zero everywhere. Those of an alpha plane are:
/// it is stored in green, and only a predictor may still have to change alpha.
pub(super) type GreenAlpha = [u8; 2];

impl Texel for GreenAlpha {
    const ZERO: Self = [0; 2];
    const PER_LOOKUP: usize = 2;

    #[inline(always)]
    fn new(pixel: u32) -> Self {
        let [_, green, _, alpha] = pixel.to_le_bytes();
        [green, alpha]
    }

    #[inline(always)]
    fn pixel(self) -> u32 {
        u32::from_le_bytes([0, self[0], 0, self[1]])
    }

    #[inline(always)]
    fn unpack(value: u32) -> [Self; 2] {
        let [green, alpha, next_green, next_alpha] = value.to_le_bytes();
        [[green, alpha], [next_green, next_alpha]]
    }
}

/// The pixels of an image read by [`read_alpha_image`].
pub(super) enum AlphaPixels {
    GreenAlpha(Vec<GreenAlpha>),
    /// Red or blue may not be zero.
    Whole(Vec<Pixel>),
}

/// Symbols of the green code: literals, then lengths, then colour cache indexes.
const LITERALS: u32 = 256;
const LENGTHS: u32 = 24;
const DISTANCES: usize = 40;

/// Neighbours `(dx, dy)` named by the first 120 distance codes: `dx` to the left, `dy` above.
#[rustfmt::skip]
const NEIGHBOURS: [(i8, i8); 120] = [
    (0, 1),  (1, 0),  (1, 1),  (-1, 1), (0, 2),  (2, 0),  (1, 2),
    (-1, 2), (2, 1),  (-2, 1), (2, 2),  (-2, 2), (0, 3),  (3, 0),
    (1, 3),  (-1, 3), (3, 1),  (-3, 1), (2, 3),  (-2, 3), (3, 2),
    (-3, 2), (0, 4),  (4, 0),  (1, 4),  (-1, 4), (4, 1),  (-4, 1),
    (3, 3),  (-3, 3), (2, 4),  (-2, 4), (4, 2),  (-4, 2), (0, 5),
    (3, 4),  (-3, 4), (4, 3),  (-4, 3), (5, 0),  (1, 5),  (-1, 5),
    (5, 1),  (-5, 1), (2, 5),  (-2, 5), (5, 2),  (-5, 2), (4, 4),
    (-4, 4), (3, 5),  (-3, 5), (5, 3),  (-5, 3), (0, 6),  (6, 0),
    (1, 6),  (-1, 6), (6, 1),  (-6, 1), (2, 6),  (-2, 6), (6, 2),
    (-6, 2), (4, 5),  (-4, 5), (5, 4),  (-5, 4), (3, 6),  (-3, 6),
    (6, 3),  (-6, 3), (0, 7),  (7, 0),  (1, 7),  (-1, 7), (5, 5),
    (-5, 5), (7, 1),  (-7, 1), (4, 6),  (-4, 6), (6, 4),  (-6, 4),
    (2, 7),  (-2, 7), (7, 2),  (-7, 2), (3, 7),  (-3, 7), (7, 3),
    (-7, 3), (5, 6),  (-5, 6), (6, 5),  (-6, 5), (8, 0),  (4, 7),
    (-4, 7), (7, 4),  (-7, 4), (8, 1),  (8, 2),  (6, 6),  (-6, 6),
    (8, 3),  (5, 7),  (-5, 7), (7, 5),  (-7, 5), (8, 4),  (6, 7),
    (-6, 7), (7, 6),  (-7, 6), (8, 5),  (7, 7),  (-7, 7), (8, 6),
    (8, 7),
];

/// Entry of the table indexed by the bits that start a pixel: the bits to consume in the first
/// byte, where a shift needs no masking, what the value is in the second, how many pixels it holds
/// in the third, and a 32-bit value in the upper half.
#[derive(Clone, Copy)]
struct Start(u64);

impl Start {
    /// A whole pixel: every channel fitted in the index. Two of them for `GreenAlpha`, if the next
    /// one also fitted.
    const PIXEL: u64 = 0;
    /// A colour cache index. Two of them for `GreenAlpha`, like the above.
    const CACHED: u64 = 1;
    /// The green channel of a literal, in its place in the pixel.
    const GREEN: u64 = 2;
    /// A length symbol.
    const LENGTH: u64 = 3;
    /// Nothing: the green code is longer than the index.
    const LONG: u64 = 4;

    fn new(kind: u64, value: u32, length: u32) -> Self {
        Self(u64::from(value) << 32 | kind << 8 | u64::from(length))
    }

    /// The meaning of a symbol of the green code.
    #[inline(always)]
    fn symbol(symbol: u32, length: u32) -> Self {
        if symbol < LITERALS {
            Self::new(Self::GREEN, symbol << 8, length)
        } else if symbol < LITERALS + LENGTHS {
            Self::new(Self::LENGTH, symbol - LITERALS, length)
        } else {
            Self::new(Self::CACHED, symbol - LITERALS - LENGTHS, length)
        }
    }

    #[inline(always)]
    fn kind(self) -> u64 {
        self.0 >> 8 & 0xFF
    }

    #[inline(always)]
    fn value(self) -> u32 {
        (self.0 >> 32) as u32
    }

    #[inline(always)]
    fn length(self) -> u32 {
        self.0 as u32 & 0x3F
    }

    /// Number of pixels, set by `pack` only.
    #[inline(always)]
    fn count(self) -> usize {
        (self.0 >> 16 & 3) as usize
    }

    /// Reduces a whole pixel to `GreenAlpha`, or a cache index to 16 bits, and adds the `next` entry
    /// if it is of the same kind and both take at most `bits` bits.
    fn pack(self, next: Self, bits: u32) -> Self {
        let half = |start: Self| {
            if start.kind() == Self::CACHED {
                return start.value();
            }
            u32::from(u16::from_le_bytes(GreenAlpha::new(start.value())))
        };
        let length = self.length() + next.length();
        let (value, length, count) = if next.kind() == self.kind() && length <= bits {
            (half(self) | half(next) << 16, length, 2)
        } else {
            // Repeated, so that both can always be stored.
            (half(self) * 0x1_0001, self.length(), 1)
        };
        Self(Self::new(self.kind(), value, length).0 | count << 16)
    }
}

/// Most index bits of a table of `Start` entries.
const MAX_START_BITS: u32 = 10;
/// The same when an entry can hold two pixels.
const MAX_PACKED_BITS: u32 = 11;

/// In a red-and-blue entry, where green would be: the bits to consume, or this when both codes do
/// not fit in the index.
const NO_PAIR: u32 = 0xFF;

/// The five prefix codes of one meta prefix code.
struct Group {
    start: Table,
    pair: Table,
    green: Table,
    red: Table,
    blue: Table,
    alpha: Table,
    distance: Table,
}

/// The prefix codes of an image, for the groups that its pixels use.
#[derive(Default)]
struct Codes {
    groups: Vec<Group>,
    entries: Vec<Entry>,
    starts: Vec<Start>,
    /// Red, blue and constant alpha of a pixel, with the length in place of green.
    pairs: Vec<u32>,
    /// Whether `starts` holds the pixels as `GreenAlpha`.
    packed: bool,
}

impl Codes {
    fn bytes(&self) -> usize {
        self.entries.len() * 4 + self.starts.len() * 8 + self.pairs.len() * 4
    }

    /// Adds the group made of the `lengths` of its codes, used by about `pixels` pixels.
    fn add(&mut self, lengths: &[CodeLengths; 5], pixels: usize) {
        let [green, red, blue, alpha, distance] = lengths;
        // Larger tables resolve more codes in one lookup, but take longer to fill than they save
        // when few pixels use them.
        let budget = pixels.max(1).ilog2().saturating_sub(3);
        let rest_bits = red.longest() + blue.longest() + alpha.longest();
        let mut start_bits = (green.longest() + rest_bits).min(budget.clamp(7, MAX_START_BITS));
        if self.packed && start_bits > 0 {
            start_bits = budget.clamp(start_bits, MAX_PACKED_BITS);
        }
        let green = green.build(start_bits, &mut self.entries);
        let red_table = red.build(8, &mut self.entries);
        let blue_table = blue.build(8, &mut self.entries);
        let alpha_table = alpha.build(8, &mut self.entries);
        let distance = distance.build(7, &mut self.entries);

        let start = Table {
            start: self.starts.len(),
            root_bits: start_bits,
            len: 1 << start_bits,
        };
        let greens = green.entries(&self.entries);
        let reds = red_table.entries(&self.entries);
        let blues = blue_table.entries(&self.entries);
        let alphas = alpha_table.entries(&self.entries);
        self.starts.extend((0..1u64 << start_bits).map(|index| {
            let entry = greens[index as usize & ((1 << green.root_bits) - 1)];
            if entry.is_long() {
                return Start::new(Start::LONG, 0, 0);
            }
            let start = Start::symbol(entry.value(), entry.length());
            if start.kind() != Start::GREEN {
                return start;
            }
            let (mut pixel, mut length) = (start.value(), start.length());
            for (table, entries, shift) in [
                (red_table, reds, 0),
                (blue_table, blues, 16),
                (alpha_table, alphas, 24),
            ] {
                let entry = lookup(entries, table.root_bits, index >> length);
                length += entry.length();
                if length > start_bits {
                    return start;
                }
                pixel |= entry.value() << shift;
            }
            Start::new(Start::PIXEL, pixel, length)
        }));
        if self.packed {
            let starts = &mut self.starts[start.start..];
            // The entry for the bits after a pixel is before its own, and not packed yet.
            for index in (0..starts.len()).rev() {
                let first = starts[index];
                if matches!(first.kind(), Start::PIXEL | Start::CACHED) {
                    starts[index] = first.pack(starts[index >> first.length()], start_bits);
                }
            }
        }

        let pair_bits = if budget < 6 {
            0
        } else {
            (red.longest() + blue.longest()).min(budget.min(12))
        };
        let pair = Table {
            start: self.pairs.len(),
            root_bits: pair_bits,
            len: 1 << pair_bits,
        };
        let opaque = alpha.single().unwrap_or(0) << 24;
        self.pairs.extend((0..1u64 << pair_bits).map(|index| {
            let red = lookup(reds, red_table.root_bits, index);
            let blue = lookup(blues, blue_table.root_bits, index >> red.length());
            let length = red.length() + blue.length();
            if length > pair_bits {
                return NO_PAIR << 8;
            }
            opaque | blue.value() << 16 | length << 8 | red.value()
        }));
        self.groups.push(Group {
            start,
            pair,
            green,
            red: red_table,
            blue: blue_table,
            alpha: alpha_table,
            distance,
        });
    }
}

/// Which group codes each block of the image.
struct GroupMap {
    /// Side of a block, as a power of two.
    bits: u32,
    width: usize,
    groups: Vec<u16>,
}

/// Decodes a sub-image: an entropy, predictor or colour transform image, or a palette.
pub(super) fn read_sub_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
) -> Result<Vec<Pixel>, Error> {
    read_image(reader, width, height, false)
}

/// Decodes the pixels of the main image, before the inverse transforms.
pub(super) fn read_main_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
) -> Result<Vec<Pixel>, Error> {
    read_image(reader, width, height, true)
}

/// Like [`read_main_image`], for an image of which only green is of interest in the end.
pub(super) fn read_alpha_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
) -> Result<AlphaPixels, Error> {
    let coded = CodedImage::read(reader, width, height, true, true)?;
    if coded.codes.packed {
        coded.pixels(reader).map(AlphaPixels::GreenAlpha)
    } else {
        coded.pixels(reader).map(AlphaPixels::Whole)
    }
}

fn read_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
    main: bool,
) -> Result<Vec<Pixel>, Error> {
    CodedImage::read(reader, width, height, main, false)?.pixels(reader)
}

/// What comes before the pixels of an image.
struct CodedImage {
    width: usize,
    height: usize,
    cache_bits: u32,
    codes: Codes,
    map: Option<GroupMap>,
}

impl CodedImage {
    /// `packed` asks for codes that read `GreenAlpha`; they do not when red or blue are in use.
    fn read(
        reader: &mut BitReader,
        width: usize,
        height: usize,
        main: bool,
        packed: bool,
    ) -> Result<Self, Error> {
        let cache_bits = if reader.flag() {
            let bits = reader.read(4);
            if !(1..=11).contains(&bits) {
                return Err(Error::Invalid("colour cache size"));
            }
            bits
        } else {
            0
        };
        let map = if main && reader.flag() {
            let bits = reader.read(3) + 2;
            let map_width = width.div_ceil(1 << bits);
            let map = read_sub_image(reader, map_width, height.div_ceil(1 << bits))?;
            Some(GroupMap {
                bits,
                width: map_width,
                groups: map
                    .iter()
                    .map(|pixel| u16::from_be_bytes([pixel[0], pixel[1]]))
                    .collect(),
            })
        } else {
            None
        };
        let (codes, map) = read_codes(reader, cache_bits, map, width * height, packed)?;
        reader.check()?;
        Ok(Self {
            width,
            height,
            cache_bits,
            codes,
            map,
        })
    }

    fn pixels<T: Texel>(&self, reader: &mut BitReader) -> Result<Vec<T>, Error> {
        let total = self.width * self.height;
        let mut pixels = vec![T::ZERO; total + SLACK];
        if self.cache_bits == 0 {
            read_pixels::<T, false>(reader, &mut pixels, self)?;
        } else {
            read_pixels::<T, true>(reader, &mut pixels, self)?;
        }
        pixels.truncate(total);
        Ok(pixels)
    }
}

/// Reads the prefix codes of all groups, and builds the tables of those that `map` uses. The
/// returned map holds indexes into the built groups.
fn read_codes(
    reader: &mut BitReader,
    cache_bits: u32,
    mut map: Option<GroupMap>,
    pixels: usize,
    packed: bool,
) -> Result<(Codes, Option<GroupMap>), Error> {
    // Blocks per group; without a map, one group codes the whole image.
    let mut blocks = vec![1usize];
    let mut block_pixels = pixels;
    if let Some(map) = &map {
        let last = map.groups.iter().copied().max().unwrap_or(0);
        blocks = vec![0; usize::from(last) + 1];
        for &group in &map.groups {
            blocks[usize::from(group)] += 1;
        }
        block_pixels = 1 << (2 * map.bits);
    }
    let cache_size = if cache_bits == 0 { 0 } else { 1 << cache_bits };
    let sizes = [
        (LITERALS + LENGTHS) as usize + cache_size,
        256,
        256,
        256,
        DISTANCES,
    ];
    // shortcut: files whose tables would need more memory than this are refused. Only thousands of
    // groups with full codes for a few pixels each do; decode such groups without tables if a real
    // file ever does.
    let max_bytes = pixels.saturating_mul(16).saturating_add(64 << 20);

    let start = reader.clone();
    let mut codes = Codes {
        packed,
        ..Codes::default()
    };
    let mut lengths = Box::new(std::array::from_fn(|_| CodeLengths::new()));
    let mut built = vec![0u16; blocks.len()];
    for (group, &blocks) in blocks.iter().enumerate() {
        for (lengths, size) in lengths.iter_mut().zip(sizes) {
            CodeLengths::read(lengths, reader, size)?;
        }
        if blocks > 0 {
            if packed && lengths[1..3].iter().any(|code| code.single() != Some(0)) {
                *reader = start;
                return read_codes(reader, cache_bits, map, pixels, false);
            }
            built[group] = codes.groups.len() as u16;
            codes.add(&lengths, blocks * block_pixels);
            if codes.bytes() > max_bytes {
                return Err(Error::Unsupported("prefix codes too large for the image"));
            }
        }
    }
    if let Some(map) = &mut map {
        for group in &mut map.groups {
            *group = built[usize::from(*group)];
        }
    }
    Ok((codes, map))
}

/// Slot of a pixel in a colour cache of `1 << bits` entries.
#[inline(always)]
fn cache_slot<T: Texel>(pixel: T, bits: u32) -> usize {
    let argb = pixel.pixel().swap_bytes().rotate_right(8);
    // The mask changes nothing, but shows that the slot is in the table.
    (argb.wrapping_mul(0x1E35_A7BD) >> (32 - bits)) as usize & 0x7FF
}

/// Value of a length or distance prefix symbol, with its extra bits (RFC 9649 §3.6.2.2).
#[inline(always)]
fn read_prefixed(reader: &mut BitReader, symbol: u32) -> usize {
    if symbol < 4 {
        return symbol as usize + 1;
    }
    let extra = (symbol - 2) >> 1;
    let offset = (2 + (symbol & 1)) << extra;
    (offset + reader.take(extra) + 1) as usize
}

/// Fills `pixels`, which ends with `SLACK` pixels that are not part of the image.
fn read_pixels<T: Texel, const CACHED: bool>(
    source: &mut BitReader,
    pixels: &mut [T],
    image: &CodedImage,
) -> Result<(), Error> {
    let CodedImage {
        width,
        cache_bits,
        codes,
        map,
        ..
    } = image;
    let (width, cache_bits) = (*width, *cache_bits);
    let total = pixels.len() - SLACK;
    let mut reader = source.clone();
    let mut cache = ColorCache::new(cache_bits);
    let mut position = 0;
    // Row of `position`, and the position where it starts.
    let (mut y, mut row) = (0, 0);
    while position < total {
        reader.check()?;
        // The run of blocks of this row that use the same group.
        let (group, end) = if let Some(map) = map {
            while position >= row + width {
                row += width;
                y += 1;
            }
            let groups = &map.groups[(y >> map.bits) * map.width..][..map.width];
            let first = (position - row) >> map.bits;
            let group = groups[first];
            let run = groups[first..].iter().take_while(|&&g| g == group).count();
            (group, row + ((first + run) << map.bits).min(width))
        } else {
            (0, total)
        };
        let group = &codes.groups[usize::from(group)];
        let starts = &codes.starts[group.start.start..][..group.start.len];
        let pairs = &codes.pairs[group.pair.start..][..group.pair.len];
        let start_mask = starts.len() - 1;

        if start_mask == 0 && starts[0].kind() == Start::PIXEL {
            // The codes take no bits: every pixel is the same.
            let [pixel, _] = T::unpack(starts[0].value());
            pixels[position..end].fill(pixel);
            position = end;
            continue;
        }

        // An entry may hold more pixels than are left.
        let last = end + 1 - T::PER_LOOKUP;
        while position < end {
            reader.refill();
            let mut start = Start::new(Start::LONG, 0, 0);
            if T::PER_LOOKUP == 1 || position < last {
                // The codes resolved by one lookup fit several times in the bits of one refill.
                let mut left = 56 / MAX_PACKED_BITS.max(MAX_START_BITS);
                loop {
                    start = starts[reader.peek() as usize & start_mask];
                    reader.consume(start.length());
                    if start.kind() == Start::PIXEL {
                        let found = T::unpack(start.value());
                        pixels[position] = found[0];
                        if T::PER_LOOKUP == 2 {
                            pixels[position + 1] = found[1];
                            position += start.count();
                        } else {
                            position += 1;
                        }
                    } else if CACHED && start.kind() == Start::CACHED {
                        if T::PER_LOOKUP == 2 {
                            cache.read_packed(pixels, position, start);
                            position += start.count();
                        } else {
                            cache.read(pixels, position, start.value());
                            position += 1;
                        }
                    } else {
                        break;
                    }
                    left -= 1;
                    if left == 0 || position >= last {
                        break;
                    }
                }
                if matches!(start.kind(), Start::PIXEL | Start::CACHED) {
                    continue;
                }
                reader.refill();
            }
            if start.kind() == Start::LONG {
                let entry = lookup(
                    group.green.entries(&codes.entries),
                    group.green.root_bits,
                    reader.peek(),
                );
                reader.consume(entry.length());
                start = Start::symbol(entry.value(), 0);
            }
            match start.kind() {
                Start::GREEN => {
                    let pixel = read_rest(&mut reader, codes, group, pairs, start.value());
                    let pixel = T::new(pixel);
                    pixels[position] = pixel;
                    position += 1;
                }
                Start::LENGTH => {
                    let length = read_prefixed(&mut reader, start.value());
                    reader.refill();
                    let entry = lookup(
                        group.distance.entries(&codes.entries),
                        group.distance.root_bits,
                        reader.peek(),
                    );
                    reader.consume(entry.length());
                    let code = read_prefixed(&mut reader, entry.value());
                    let distance = match NEIGHBOURS.get(code - 1) {
                        Some(&(dx, dy)) => {
                            (dx as isize + dy as isize * width as isize).max(1) as usize
                        }
                        None => code - NEIGHBOURS.len(),
                    };
                    if distance > position || length > total - position {
                        return Err(Error::Invalid("copy outside the image"));
                    }
                    copy(pixels, position, distance, length);
                    if CACHED {
                        cache.copied(position, distance, length);
                    }
                    position += length;
                }
                _ => {
                    cache.read(pixels, position, start.value());
                    position += 1;
                }
            }
        }
    }
    reader.check()?;
    *source = reader;
    Ok(())
}

/// The colour cache. Pixels are inserted when one is read from it: many never need to be.
struct ColorCache<T> {
    bits: u32,
    slots: [T; 1 << 11],
    used: [bool; 1 << 11],
    /// Whether a pixel may have taken the slot of a different one. Until then, all pixels of the
    /// image so far are in the cache, and copies of them change nothing.
    evicted: bool,
    /// The pixels of the image from this position are not inserted yet.
    end: usize,
}

impl<T: Texel> ColorCache<T> {
    fn new(bits: u32) -> Self {
        Self {
            bits,
            slots: [T::ZERO; 1 << 11],
            used: [false; 1 << 11],
            evicted: false,
            end: 0,
        }
    }

    /// Reads the pixel at `position` from a slot.
    #[inline(always)]
    fn read(&mut self, pixels: &mut [T], position: usize, slot: u32) {
        if self.end != position {
            self.catch_up(&pixels[..position]);
        }
        let pixel = self.slots[slot as usize & 0x7FF];
        // A pixel already is in its own slot, so there is no need to insert it again, except for
        // the zero of a slot never written: the slot of zero is the first one.
        if (pixel == T::ZERO) & (slot != 0) {
            self.insert(pixel);
        }
        self.used[0] |= slot == 0;
        pixels[position] = pixel;
        self.end = position + 1;
    }

    /// Reads one or two pixels at `position`, whose slots are in an entry made by [`Start::pack`].
    #[inline(always)]
    fn read_packed(&mut self, pixels: &mut [T], position: usize, start: Start) {
        if self.end != position {
            self.catch_up(&pixels[..position]);
        }
        let slots = [start.value() & 0xFFFF, start.value() >> 16];
        let found = slots.map(|slot| self.slots[slot as usize & 0x7FF]);
        let never_written = |i: usize| (found[i] == T::ZERO) & (slots[i] != 0);
        if never_written(0) | never_written(1) {
            for (i, &slot) in slots[..start.count()].iter().enumerate() {
                self.read(pixels, position + i, slot);
            }
            return;
        }
        self.used[0] |= (slots[0] == 0) | (slots[1] == 0);
        pixels[position..][..2].copy_from_slice(&found);
        self.end = position + start.count();
    }

    #[inline(always)]
    fn insert(&mut self, pixel: T) {
        let slot = cache_slot(pixel, self.bits);
        if !self.evicted {
            self.evicted = self.used[slot] && self.slots[slot] != pixel;
            self.used[slot] = true;
        }
        self.slots[slot] = pixel;
    }

    /// Takes note of `length` pixels at `position` copied from `distance` pixels before.
    #[inline(always)]
    fn copied(&mut self, position: usize, distance: usize, length: usize) {
        if self.end == position {
            // Earlier repeats of an overlapping copy would leave the same cache.
            let needed = if self.evicted { distance } else { 0 };
            self.end += length.saturating_sub(needed);
        }
    }

    /// Inserts the last of `pixels`, those not inserted yet.
    fn catch_up(&mut self, pixels: &[T]) {
        const BLOCK: usize = 8;
        let new = &pixels[self.end..];
        self.end = pixels.len();
        if self.bits <= 5 && new.len() > BLOCK << self.bits {
            self.fill_from_end(new);
            return;
        }
        let mut rest = new;
        while let Some((&pixel, after)) = rest.split_first() {
            self.insert(pixel);
            rest = after;
            // Flat areas are common, and need no insertion after their first pixel.
            while rest.first_chunk::<BLOCK>() == Some(&[pixel; BLOCK]) {
                rest = &rest[BLOCK..];
            }
        }
    }

    /// Inserts many pixels in a cache of at most 32 slots, most of which would be replaced soon: from
    /// the last one, this looks for the first of each slot.
    fn fill_from_end(&mut self, pixels: &[T]) {
        self.evicted = true;
        // The slots to fill, one bit each.
        let mut left = u32::MAX >> (32 - (1 << self.bits));
        let slot = |pixel| 1u32 << (cache_slot(pixel, self.bits) & 31);
        for chunk in pixels.rchunks(16) {
            if chunk.iter().fold(0, |any, &pixel| any | slot(pixel)) & left == 0 {
                continue;
            }
            for &pixel in chunk.iter().rev() {
                if slot(pixel) & left != 0 {
                    left &= !slot(pixel);
                    self.slots[cache_slot(pixel, self.bits)] = pixel;
                }
            }
            if left == 0 {
                return;
            }
        }
    }
}

/// Reads the red, blue and alpha channels after a green one. Needs a full refill before.
#[inline(always)]
fn read_rest(
    reader: &mut BitReader,
    codes: &Codes,
    group: &Group,
    pairs: &[u32],
    green: u32,
) -> u32 {
    let channel = |reader: &mut BitReader, table: Table| {
        let entry = lookup(
            table.entries(&codes.entries),
            table.root_bits,
            reader.peek(),
        );
        reader.consume(entry.length());
        entry.value()
    };
    let mut pixel = green;
    let pair = pairs[reader.peek() as usize & (pairs.len() - 1)];
    let length = pair >> 8 & 0xFF;
    if length != NO_PAIR {
        reader.consume(length);
        pixel |= pair & 0xFFFF_00FF;
        if group.alpha.len > 1 {
            reader.refill();
            pixel |= channel(reader, group.alpha) << 24;
        }
    } else {
        pixel |= channel(reader, group.red);
        pixel |= channel(reader, group.blue) << 16;
        reader.refill();
        pixel |= channel(reader, group.alpha) << 24;
    }
    pixel
}

/// Copies `length` pixels to `position` from `distance` pixels before. May overwrite up to
/// `SLACK - 1` pixels after them.
#[inline(always)]
fn copy<T: Texel>(pixels: &mut [T], position: usize, distance: usize, length: usize) {
    let from = position - distance;
    if distance >= COPY {
        if length <= 4 * COPY {
            for offset in (0..length).step_by(COPY) {
                let block: [T; COPY] = pixels[from + offset..][..COPY].try_into().unwrap();
                pixels[position + offset..][..COPY].copy_from_slice(&block);
            }
        } else if distance >= length {
            pixels.copy_within(from..from + length, position);
        } else {
            // Each round doubles the pattern that can be copied at once.
            let mut done = 0;
            while done < length {
                let count = (distance + done).min(length - done);
                pixels.copy_within(from..from + count, position + done);
                done += count;
            }
        }
    } else if distance == 1 {
        let pixel = pixels[from];
        pixels[position..position + length].fill(pixel);
    } else {
        // Repeats the pattern until it is as wide as a block.
        let wide = distance * COPY.div_ceil(distance);
        let start = (wide - distance).min(length);
        for offset in 0..start {
            pixels[position + offset] = pixels[from + offset];
        }
        for offset in (start..length).step_by(COPY) {
            let block: [T; COPY] = pixels[position + offset - wide..][..COPY]
                .try_into()
                .unwrap();
            pixels[position + offset..][..COPY].copy_from_slice(&block);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_cover_the_spec_area_once() {
        let mut seen: Vec<_> = NEIGHBOURS.to_vec();
        seen.sort_unstable();
        let mut expected: Vec<(i8, i8)> = (1..=8).map(|dx| (dx, 0)).collect();
        expected.extend((1..=7).flat_map(|dy| (-7..=8).map(move |dx| (dx, dy))));
        expected.sort_unstable();
        assert_eq!(seen, expected);
    }

    /// The shortcuts of the cache leave it as if every pixel was inserted at once.
    #[test]
    fn cache_holds_the_last_pixels() {
        let mut state = 1u32;
        let mut random = |limit: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) % limit
        };
        for round in 0..3000 {
            let bits = 1 + random(if round % 2 == 0 { 3 } else { 11 });
            let mut cache = ColorCache::new(bits);
            let mut expected = [[0; 4]; 1 << 11];
            let mut pixels: Vec<Pixel> = Vec::new();
            let colors = 1 + random(12);
            for _ in 0..40 {
                let start = pixels.len();
                match random(3) {
                    0 => {
                        for _ in 0..1 + random(3) {
                            pixels.push([0, random(colors) as u8, 0, 0]);
                        }
                    }
                    1 if start > 0 => {
                        let distance = 1 + random(start.min(30) as u32) as usize;
                        let length = 1 + random(60) as usize;
                        for _ in 0..length {
                            pixels.push(pixels[pixels.len() - distance]);
                        }
                        cache.copied(start, distance, length);
                    }
                    _ => {
                        let slot = random(1 << bits);
                        pixels.push([9; 4]);
                        cache.read(&mut pixels, start, slot);
                        assert_eq!(pixels[start], expected[slot as usize]);
                    }
                }
                for &pixel in &pixels[start..] {
                    expected[cache_slot(pixel, bits)] = pixel;
                }
            }
        }
    }

    #[test]
    fn copies_repeat_overlapping_pixels() {
        for distance in 1..40 {
            for length in 1..100 {
                let mut pixels: Vec<Pixel> = (0..200u8).map(|i| [i, 1, 2, 3]).collect();
                let mut expected = pixels.clone();
                for i in 50..50 + length {
                    expected[i] = expected[i - distance];
                }
                copy(&mut pixels, 50, distance, length);
                assert_eq!(pixels[..50 + length], expected[..50 + length]);
            }
        }
    }
}
