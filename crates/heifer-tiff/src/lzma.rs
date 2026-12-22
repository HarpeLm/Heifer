//! LZMA2 decoder (compression 34925), for data in the .xz format.

use crate::deflate::copy;
use crate::error::Error;

/// Fills `out` with the content of the blocks of an .xz stream.
// shortcut: checksums are not verified, to add if files that carry them turn up (libtiff does
// not write them).
pub(crate) fn decode(input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let [
        0xFD,
        b'7',
        b'z',
        b'X',
        b'Z',
        0,
        0,
        check,
        _,
        _,
        _,
        _,
        blocks @ ..,
    ] = input
    else {
        return Err(Error::Decompression);
    };
    let check = match check {
        0 => 0,
        1..=15 => 4 << ((check - 1) / 3),
        _ => return Err(Error::Decompression),
    };
    let mut decoder = Decoder::new();
    let mut input = blocks;
    let mut at = 0;
    while at < out.len() {
        // A size of 0 marks the index, after the last block.
        let size = match input.first() {
            None | Some(0) => return Err(Error::Decompression),
            Some(&size) => (usize::from(size) + 1) * 4,
        };
        let (header, data) = input.split_at_checked(size).ok_or(Error::Decompression)?;
        let distance = delta(&header[1..])?;
        let start = at;
        let left = decoder.block(data, out, &mut at)?;
        if let Some(distance) = distance {
            for index in start + distance..at {
                out[index] = out[index].wrapping_add(out[index - distance]);
            }
        }
        if at == out.len() {
            break;
        }
        let padding = (data.len() - left.len()).wrapping_neg() & 3;
        input = left.get(padding + check..).ok_or(Error::Decompression)?;
    }
    Ok(())
}

/// Reads the filters of a block: LZMA2, and maybe differences with the byte some distance before.
fn delta(header: &[u8]) -> Result<Option<usize>, Error> {
    let (&flags, mut fields) = header.split_first().ok_or(Error::Decompression)?;
    // The sizes of the block, each in bytes of 7 bits.
    for _ in 0..(flags >> 6 & 1) + (flags >> 7) {
        let end = fields.iter().position(|&byte| byte < 128);
        fields = &fields[end.ok_or(Error::Decompression)? + 1..];
    }
    match (flags & 0x3F, fields) {
        (0, [0x21, 1, _, ..]) => Ok(None),
        (1, [3, 1, distance, 0x21, 1, _, ..]) => Ok(Some(usize::from(*distance) + 1)),
        _ => Err(Error::Decompression),
    }
}

/// The chance that a bit is 0, out of 2048.
type Chance = u16;
const EVEN: Chance = 1024;

/// Position states: the position modulo at most 16.
const POSITIONS: usize = 16;

struct Length {
    is_long: Chance,
    is_longest: Chance,
    short: [[Chance; 8]; POSITIONS],
    long: [[Chance; 8]; POSITIONS],
    longest: [Chance; 256],
}

impl Length {
    const NEW: Self = Self {
        is_long: EVEN,
        is_longest: EVEN,
        short: [[EVEN; 8]; POSITIONS],
        long: [[EVEN; 8]; POSITIONS],
        longest: [EVEN; 256],
    };

    #[inline(always)]
    fn decode(&mut self, coder: &mut RangeDecoder<'_>, position: usize) -> usize {
        if !coder.bit(&mut self.is_long) {
            2 + coder.tree(&mut self.short[position])
        } else if !coder.bit(&mut self.is_longest) {
            10 + coder.tree(&mut self.long[position])
        } else {
            18 + coder.tree(&mut self.longest)
        }
    }
}

/// The chances besides those of the literals. The state, up to 11, tells what came last.
struct Chances {
    is_match: [[Chance; POSITIONS]; 16],
    is_repeat: [Chance; 16],
    is_not_first: [Chance; 16],
    is_long: [[Chance; POSITIONS]; 16],
    is_not_second: [Chance; 16],
    is_fourth: [Chance; 16],
    slots: [[Chance; 64]; 4],
    distances: [[Chance; 32]; 16],
    align: [Chance; 16],
    length: Length,
    repeat_length: Length,
}

impl Chances {
    const NEW: Self = Self {
        is_match: [[EVEN; POSITIONS]; 16],
        is_repeat: [EVEN; 16],
        is_not_first: [EVEN; 16],
        is_long: [[EVEN; POSITIONS]; 16],
        is_not_second: [EVEN; 16],
        is_fourth: [EVEN; 16],
        slots: [[EVEN; 64]; 4],
        distances: [[EVEN; 32]; 16],
        align: [EVEN; 16],
        length: Length::NEW,
        repeat_length: Length::NEW,
    };
}

/// The contexts of a literal: up to 4 bits of the last byte and of the position.
type Literals = [[Chance; 0x300]; 16];

struct Decoder {
    chances: Chances,
    literals: Box<Literals>,
    state: usize,
    /// The last four distances, minus 1.
    recent: [usize; 4],
    literal_bits: u32,
    literal_position_mask: usize,
    position_mask: usize,
}

impl Decoder {
    fn new() -> Self {
        Self {
            chances: Chances::NEW,
            literals: Box::new([[EVEN; 0x300]; 16]),
            state: 0,
            recent: [0; 4],
            literal_bits: 0,
            literal_position_mask: 0,
            position_mask: 0,
        }
    }

    fn reset(&mut self) {
        self.chances = Chances::NEW;
        self.literals.fill([EVEN; 0x300]);
        self.state = 0;
        self.recent = [0; 4];
    }

    fn set_properties(&mut self, properties: u8) -> Result<(), Error> {
        let literal_bits = properties % 9;
        let literal_position_bits = properties / 9 % 5;
        if properties >= 9 * 5 * 5 || literal_bits + literal_position_bits > 4 {
            return Err(Error::Decompression);
        }
        self.literal_bits = literal_bits.into();
        self.literal_position_mask = (1 << literal_position_bits) - 1;
        self.position_mask = (1 << (properties / 45)) - 1;
        Ok(())
    }

    /// Decodes the chunks of a block, and gives what follows it. It stops early once `out` is
    /// full.
    fn block<'a>(
        &mut self,
        mut input: &'a [u8],
        out: &mut [u8],
        at: &mut usize,
    ) -> Result<&'a [u8], Error> {
        // Where the dictionary starts, and what has to be set again before a compressed chunk.
        let mut start = None;
        let mut has_state = false;
        let mut has_properties = false;
        while *at < out.len() {
            let (&control, rest) = input.split_first().ok_or(Error::Decompression)?;
            if control == 0 {
                return Ok(rest);
            }
            if control == 1 || control >= 0xE0 {
                start = Some(*at);
                has_properties = false;
            }
            let start = start.ok_or(Error::Decompression)?;
            let (size, rest) = rest.split_first_chunk::<2>().ok_or(Error::Decompression)?;
            let size = usize::from(u16::from_be_bytes(*size)) + 1;
            if control < 0x80 {
                if control > 2 {
                    return Err(Error::Decompression);
                }
                let (data, rest) = rest.split_at_checked(size).ok_or(Error::Decompression)?;
                let size = size.min(out.len() - *at);
                out[*at..*at + size].copy_from_slice(&data[..size]);
                *at += size;
                // What came before does not help any more.
                has_state = false;
                input = rest;
                continue;
            }

            let size = size + (usize::from(control & 31) << 16);
            let (compressed, mut rest) =
                rest.split_first_chunk::<2>().ok_or(Error::Decompression)?;
            let compressed = usize::from(u16::from_be_bytes(*compressed)) + 1;
            let resets = control >> 5 & 3;
            if resets >= 2 {
                let (&properties, after) = rest.split_first().ok_or(Error::Decompression)?;
                self.set_properties(properties)?;
                has_properties = true;
                rest = after;
            }
            if resets >= 1 {
                self.reset();
                has_state = true;
            }
            if !has_state || !has_properties {
                return Err(Error::Decompression);
            }
            let (data, rest) = rest
                .split_at_checked(compressed)
                .ok_or(Error::Decompression)?;
            self.chunk(data, out, at, start, size)?;
            input = rest;
        }
        Ok(input)
    }

    /// Decodes `size` bytes. `start` is where the dictionary starts in `out`.
    fn chunk(
        &mut self,
        data: &[u8],
        out: &mut [u8],
        position: &mut usize,
        start: usize,
        size: usize,
    ) -> Result<(), Error> {
        let mut coder = RangeDecoder::new(data)?;
        let chances = &mut self.chances;
        let mut state = self.state;
        let mut recent = self.recent;
        let mut at = *position;
        let end = at + size;
        let limit = end.min(out.len());
        while at < limit {
            let place = (at - start) & self.position_mask & (POSITIONS - 1);
            if !coder.bit(&mut chances.is_match[state & 15][place]) {
                let last = if at > start { out[at - 1] } else { 0 };
                let context = ((at - start) & self.literal_position_mask) << self.literal_bits
                    | usize::from(last) >> (8 - self.literal_bits);
                let literals = &mut self.literals[context & 15];
                out[at] = if state < 7 {
                    coder.literal(literals)
                } else {
                    let distance = recent[0] + 1;
                    let expected = at.checked_sub(distance).ok_or(Error::Decompression)?;
                    coder.literal_after_match(literals, out[expected])
                };
                at += 1;
                state = match state {
                    0..4 => 0,
                    4..10 => state - 3,
                    _ => state - 6,
                };
                continue;
            }

            let length;
            if !coder.bit(&mut chances.is_repeat[state & 15]) {
                length = chances.length.decode(&mut coder, place);
                let slot = coder.tree(&mut chances.slots[(length - 2).min(3)]);
                let distance = if slot < 4 {
                    slot
                } else {
                    let bits = (slot >> 1) as u32 - 1;
                    let high = (2 | (slot & 1)) << bits;
                    if slot < 14 {
                        high + coder.reversed(&mut chances.distances[slot], bits)
                    } else {
                        high + (coder.even_bits(bits - 4) << 4)
                            + coder.reversed(&mut chances.align, 4)
                    }
                };
                recent = [distance, recent[0], recent[1], recent[2]];
                state = if state < 7 { 7 } else { 10 };
            } else {
                let mut single = false;
                if !coder.bit(&mut chances.is_not_first[state & 15]) {
                    single = !coder.bit(&mut chances.is_long[state & 15][place]);
                } else if !coder.bit(&mut chances.is_not_second[state & 15]) {
                    recent.swap(0, 1);
                } else if !coder.bit(&mut chances.is_fourth[state & 15]) {
                    recent = [recent[2], recent[0], recent[1], recent[3]];
                } else {
                    recent = [recent[3], recent[0], recent[1], recent[2]];
                }
                if single {
                    length = 1;
                    state = if state < 7 { 9 } else { 11 };
                } else {
                    length = chances.repeat_length.decode(&mut coder, place);
                    state = if state < 7 { 8 } else { 11 };
                }
            }

            let distance = recent[0] + 1;
            if distance > at - start || length > end - at {
                return Err(Error::Decompression);
            }
            let to = at + length;
            if to + 32 <= out.len() {
                copy(out, at, distance, to);
            } else {
                for to in at..to.min(limit) {
                    out[to] = out[to - distance];
                }
            }
            at = to;
        }
        if limit == end {
            coder.normalize();
            if coder.code != 0 || coder.missing {
                return Err(Error::Decompression);
            }
        }
        self.state = state;
        self.recent = recent;
        *position = at.min(limit);
        Ok(())
    }
}

struct RangeDecoder<'a> {
    data: &'a [u8],
    range: u32,
    code: u32,
    /// Whether bytes were made up after the end.
    missing: bool,
}

impl<'a> RangeDecoder<'a> {
    fn new(data: &'a [u8]) -> Result<Self, Error> {
        let [0, a, b, c, d, data @ ..] = data else {
            return Err(Error::Decompression);
        };
        Ok(Self {
            data,
            range: u32::MAX,
            code: u32::from_be_bytes([*a, *b, *c, *d]),
            missing: false,
        })
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < 1 << 24 {
            self.range <<= 8;
            self.code <<= 8;
            if let Some((&byte, rest)) = self.data.split_first() {
                self.code |= u32::from(byte);
                self.data = rest;
            } else {
                self.missing = true;
            }
        }
    }

    /// Decodes a bit that is easy to predict.
    #[inline(always)]
    fn bit(&mut self, chance: &mut Chance) -> bool {
        self.normalize();
        let bound = (self.range >> 11) * u32::from(*chance);
        if self.code < bound {
            self.range = bound;
            *chance += (2048 - *chance) >> 5;
            false
        } else {
            self.range -= bound;
            self.code -= bound;
            *chance -= *chance >> 5;
            true
        }
    }

    /// Decodes a bit without a branch on it: the processor could only guess.
    #[inline(always)]
    fn random_bit(&mut self, chance: &mut Chance) -> usize {
        self.normalize();
        let old = *chance;
        let bound = (self.range >> 11) * u32::from(old);
        let is_one = self.code >= bound;
        self.range = if is_one { self.range - bound } else { bound };
        self.code = if is_one { self.code - bound } else { self.code };
        let (one, zero) = (old - (old >> 5), old + ((2048 - old) >> 5));
        *chance = if is_one { one } else { zero };
        usize::from(is_one)
    }

    /// Decodes a number of as many bits as it takes to index `chances`, highest bit first.
    #[inline(always)]
    fn tree<const SIZE: usize>(&mut self, chances: &mut [Chance; SIZE]) -> usize {
        let mut number = 1;
        while number < SIZE {
            number = number << 1 | self.random_bit(&mut chances[number & (SIZE - 1)]);
        }
        number - SIZE
    }

    /// Decodes a number of `bits` bits, lowest bit first.
    #[inline(always)]
    fn reversed<const SIZE: usize>(&mut self, chances: &mut [Chance; SIZE], bits: u32) -> usize {
        let mut node = 1;
        let mut number = 0;
        for shift in 0..bits {
            let bit = self.random_bit(&mut chances[node & (SIZE - 1)]);
            node = node << 1 | bit;
            number |= bit << shift;
        }
        number
    }

    /// Decodes bits that are 0 or 1 just as often.
    #[inline(always)]
    fn even_bits(&mut self, bits: u32) -> usize {
        let mut number = 0;
        for _ in 0..bits {
            self.normalize();
            self.range >>= 1;
            let is_one = self.code >= self.range;
            self.code = if is_one {
                self.code - self.range
            } else {
                self.code
            };
            number = number << 1 | usize::from(is_one);
        }
        number
    }

    #[inline(always)]
    fn literal(&mut self, chances: &mut [Chance; 0x300]) -> u8 {
        let mut symbol = 1;
        for _ in 0..8 {
            symbol = symbol << 1 | self.random_bit(&mut chances[symbol & 0xFF]);
        }
        symbol as u8
    }

    /// Decodes a literal that differs from `expected`: its first bits are often the same.
    #[inline(always)]
    fn literal_after_match(&mut self, chances: &mut [Chance; 0x300], expected: u8) -> u8 {
        let mut expected = usize::from(expected);
        let mut offset = 0x100;
        let mut symbol = 1;
        for _ in 0..8 {
            expected <<= 1;
            let bit = expected & offset;
            let index = offset + bit + (symbol & 0xFF);
            let decoded = match chances.get_mut(index) {
                Some(chance) => self.random_bit(chance),
                None => 0,
            };
            symbol = symbol << 1 | decoded;
            // 0 from the first difference on.
            offset &= bit ^ decoded.wrapping_sub(1);
        }
        symbol as u8
    }
}
