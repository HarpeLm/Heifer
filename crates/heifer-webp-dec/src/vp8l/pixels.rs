//! Entropy-coded images: prefix code groups, LZ77 copies and the colour cache (RFC 9649 §3.6).

use super::Pixel;
use super::bits::BitReader;
use super::prefix::{CodeLengths, Entry, Table, lookup};
use crate::Error;

/// Pixels allocated after the image, so that short copies can write whole blocks of `COPY`.
pub(super) const SLACK: usize = COPY;
const COPY: usize = 8;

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

/// Entry of the table indexed by the bits that start a pixel: a 32-bit value, the bits to consume
/// from bit 32, and what the value is from bit 40.
#[derive(Clone, Copy)]
struct Start(u64);

impl Start {
    /// A whole pixel: every channel fitted in the index.
    const PIXEL: u64 = 0;
    /// The green channel of a literal, in its place in the pixel.
    const GREEN: u64 = 1;
    /// A length or colour cache symbol.
    const SYMBOL: u64 = 2;
    /// Nothing: the green code is longer than the index.
    const LONG: u64 = 3;

    fn new(kind: u64, value: u32, length: u32) -> Self {
        Self(kind << 40 | u64::from(length) << 32 | u64::from(value))
    }

    #[inline(always)]
    fn kind(self) -> u64 {
        self.0 >> 40
    }

    #[inline(always)]
    fn value(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    fn length(self) -> u32 {
        (self.0 >> 32) as u32 & 0xFF
    }
}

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
        let start_bits = (green.longest() + rest_bits).min(budget.clamp(7, 11));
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
            let mut length = entry.length();
            let value = entry.value();
            if entry.is_long() {
                return Start::new(Start::LONG, 0, 0);
            }
            if value >= LITERALS {
                return Start::new(Start::SYMBOL, value, length);
            }
            let green_only = Start::new(Start::GREEN, value << 8, length);
            let mut pixel = value << 8;
            for (table, entries, shift) in [
                (red_table, reds, 0),
                (blue_table, blues, 16),
                (alpha_table, alphas, 24),
            ] {
                let entry = lookup(entries, table.root_bits, index >> length);
                length += entry.length();
                if length > start_bits {
                    return green_only;
                }
                pixel |= entry.value() << shift;
            }
            Start::new(Start::PIXEL, pixel, length)
        }));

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

fn read_image(
    reader: &mut BitReader,
    width: usize,
    height: usize,
    main: bool,
) -> Result<Vec<Pixel>, Error> {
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
    let (codes, map) = read_codes(reader, cache_bits, map, width * height)?;
    reader.check()?;

    let total = width * height;
    let mut pixels = vec![[0; 4]; total + SLACK];
    if cache_bits == 0 {
        read_pixels::<false>(reader, &mut pixels, width, &codes, map.as_ref(), 0)?;
    } else {
        read_pixels::<true>(reader, &mut pixels, width, &codes, map.as_ref(), cache_bits)?;
    }
    pixels.truncate(total);
    Ok(pixels)
}

/// Reads the prefix codes of all groups, and builds the tables of those that `map` uses. The
/// returned map holds indexes into the built groups.
fn read_codes(
    reader: &mut BitReader,
    cache_bits: u32,
    mut map: Option<GroupMap>,
    pixels: usize,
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
    let max_bytes = (64 << 20) + pixels.saturating_mul(16);

    let mut codes = Codes::default();
    let mut lengths = Box::new(std::array::from_fn(|_| CodeLengths::new()));
    let mut built = vec![0u16; blocks.len()];
    for (group, &blocks) in blocks.iter().enumerate() {
        for (lengths, size) in lengths.iter_mut().zip(sizes) {
            CodeLengths::read(lengths, reader, size)?;
        }
        if blocks > 0 {
            built[group] = codes.groups.len() as u16;
            codes.add(&lengths, blocks * block_pixels);
            if codes.bytes() > max_bytes {
                return Err(Error::TooLarge);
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
fn cache_slot(pixel: Pixel, bits: u32) -> usize {
    let argb = u32::from_be_bytes(pixel).rotate_right(8);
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
fn read_pixels<const CACHED: bool>(
    source: &mut BitReader,
    pixels: &mut [Pixel],
    width: usize,
    codes: &Codes,
    map: Option<&GroupMap>,
    cache_bits: u32,
) -> Result<(), Error> {
    let total = pixels.len() - SLACK;
    let mut reader = source.clone();
    let mut cache = [[0u8; 4]; 1 << 11];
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
        let pair_mask = pairs.len() - 1;

        if start_mask == 0 && starts[0].kind() == Start::PIXEL {
            // The codes take no bits: every pixel is the same.
            let pixel = starts[0].value().to_le_bytes();
            pixels[position..end].fill(pixel);
            if CACHED {
                cache[cache_slot(pixel, cache_bits)] = pixel;
            }
            position = end;
            continue;
        }

        while position < end {
            reader.refill();
            let start = starts[reader.peek() as usize & start_mask];
            reader.consume(start.length());
            let mut value = start.value();
            if start.kind() != Start::PIXEL {
                let mut literal = start.kind() == Start::GREEN;
                if start.kind() == Start::LONG {
                    let entry = lookup(
                        group.green.entries(&codes.entries),
                        group.green.root_bits,
                        reader.peek(),
                    );
                    reader.consume(entry.length());
                    value = entry.value();
                    if value < LITERALS {
                        literal = true;
                        value <<= 8;
                    }
                }
                if literal {
                    let pair = pairs[reader.peek() as usize & pair_mask];
                    let length = pair >> 8 & 0xFF;
                    if length != NO_PAIR {
                        reader.consume(length);
                        value |= pair & 0xFFFF_00FF;
                    } else {
                        let [red, blue] = [group.red, group.blue].map(|table| {
                            let entry = lookup(
                                table.entries(&codes.entries),
                                table.root_bits,
                                reader.peek(),
                            );
                            reader.consume(entry.length());
                            entry.value()
                        });
                        value |= blue << 16 | red;
                        if group.alpha.len == 1 {
                            value |= codes.entries[group.alpha.start].value() << 24;
                        }
                    }
                    if group.alpha.len > 1 {
                        reader.refill();
                        let entry = lookup(
                            group.alpha.entries(&codes.entries),
                            group.alpha.root_bits,
                            reader.peek(),
                        );
                        reader.consume(entry.length());
                        value |= entry.value() << 24;
                    }
                } else if value < LITERALS + LENGTHS {
                    let length = read_prefixed(&mut reader, value - LITERALS);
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
                    position += length;
                    if CACHED {
                        // Earlier repeats of an overlapping copy would leave the same cache.
                        for &pixel in &pixels[position - length.min(distance)..position] {
                            cache[cache_slot(pixel, cache_bits)] = pixel;
                        }
                    }
                    continue;
                } else {
                    // Only a cached image has symbols this large.
                    let slot = (value - LITERALS - LENGTHS) as usize & 0x7FF;
                    value = u32::from_le_bytes(cache[slot]);
                }
            }
            let pixel = value.to_le_bytes();
            pixels[position] = pixel;
            position += 1;
            if CACHED {
                cache[cache_slot(pixel, cache_bits)] = pixel;
            }
        }
    }
    reader.check()?;
    *source = reader;
    Ok(())
}

/// Copies `length` pixels to `position` from `distance` pixels before. May overwrite up to
/// `SLACK - 1` pixels after them.
#[inline(always)]
fn copy(pixels: &mut [Pixel], position: usize, distance: usize, length: usize) {
    let from = position - distance;
    if distance >= COPY {
        if length <= 4 * COPY {
            for offset in (0..length).step_by(COPY) {
                let block: [Pixel; COPY] = pixels[from + offset..][..COPY].try_into().unwrap();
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
        for offset in 0..length {
            pixels[position + offset] = pixels[from + offset];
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
