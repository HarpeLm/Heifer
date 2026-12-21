//! Random but valid lossless streams, which reach what `cwebp` never writes: any order of
//! transforms, every colour cache size, unused groups, long codes, reserved predictors.

use heifer_webp_dec::vp8l::{decode, decode_alpha};

use crate::{Random, dwebp, fnv, has_tool, riff, temp_dir};

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        for i in 0..count {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> i & 1) as u8) << (self.used % 8);
            self.used += 1;
        }
    }
}

/// A complete prefix code: symbol, length and code word of each leaf.
struct Code(Vec<(usize, u32, u32)>);

impl Code {
    /// Picks up to `leaves` symbols below `size`; `first` is always one of them.
    fn random(random: &mut Random, size: usize, leaves: usize, first: usize) -> Self {
        let mut lengths = vec![0u32];
        let deep = random.one_in(3);
        while lengths.len() < leaves.min(size) {
            let leaf = if deep {
                lengths.len() - 1
            } else {
                random.below(lengths.len())
            };
            if lengths[leaf] == 15 {
                if deep {
                    break;
                }
                continue;
            }
            lengths[leaf] += 1;
            lengths.push(lengths[leaf]);
        }
        let mut symbols = vec![first];
        while symbols.len() < lengths.len() {
            let symbol = random.below(size);
            if !symbols.contains(&symbol) {
                symbols.push(symbol);
            }
        }
        let mut leaves: Vec<_> = lengths.into_iter().zip(symbols).collect();
        leaves.sort_unstable();
        let (mut word, mut last) = (0u32, 0);
        let code = leaves.into_iter().map(|(length, symbol)| {
            word <<= length - last;
            last = length;
            let reversed = if length == 0 {
                0
            } else {
                word.reverse_bits() >> (32 - length)
            };
            word += 1;
            (symbol, length, reversed)
        });
        Self(code.collect())
    }

    /// Writes the code lengths, with or without repeats.
    fn write(&self, random: &mut Random, bits: &mut Bits, size: usize) {
        if let [(symbol, 0, _)] = self.0[..] {
            if symbol < 256 && random.one_in(2) {
                let wide = symbol > 1 || random.one_in(2);
                bits.put(0b001 | u32::from(wide) << 2, 3);
                bits.put(symbol as u32, if wide { 8 } else { 1 });
                return;
            }
        }
        let mut lengths = vec![0u32; size];
        for &(symbol, length, _) in &self.0 {
            // A single symbol may have any length: it still takes no bits.
            lengths[symbol] = if length == 0 { 3 } else { length };
        }
        // Symbols 0 to 12 of the code length code have 4 bits, 13 to 18 have 5.
        bits.put(0, 1);
        bits.put(15, 4);
        for symbol in [
            17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
        ] {
            bits.put(if symbol < 13 { 4 } else { 5 }, 3);
        }
        let mut tokens = Vec::new();
        let mut last_used = 8;
        let mut at = 0;
        while at < size {
            let value = lengths[at];
            let run = lengths[at..].iter().take_while(|&&l| l == value).count();
            let repeats = random.below(4) != 0;
            if value == 0 && run >= 11 && repeats {
                let run = run.min(138);
                tokens.push((18, run - 11, 7));
                at += run;
            } else if value == 0 && run >= 3 && repeats {
                let run = run.min(10);
                tokens.push((17, run - 3, 3));
                at += run;
            } else if value == last_used && run >= 3 && repeats {
                let run = run.min(6);
                tokens.push((16, run - 3, 2));
                at += run;
            } else {
                tokens.push((value as usize, 0, 0));
                if value != 0 {
                    last_used = value;
                }
                at += 1;
            }
        }
        while tokens.len() > 2 && matches!(tokens.last(), Some((0 | 17 | 18, ..))) {
            tokens.pop();
        }
        if tokens.len() >= 2 {
            bits.put(1, 1);
            bits.put(5, 3);
            bits.put(tokens.len() as u32 - 2, 12);
        } else {
            bits.put(0, 1);
        }
        for (symbol, extra, extra_bits) in tokens {
            let (word, length) = if symbol < 13 {
                (symbol as u32, 4)
            } else {
                (symbol as u32 + 13, 5)
            };
            bits.put(word.reverse_bits() >> (32 - length), length);
            bits.put(extra as u32, extra_bits);
        }
    }

    /// A symbol, with the probability that its length implies.
    fn pick(&self, random: &mut Random) -> (usize, u32, u32) {
        let word = random.next() as u32;
        *self
            .0
            .iter()
            .find(|(_, length, code)| word & ((1 << length) - 1) == *code)
            .unwrap()
    }

    fn put(&self, bits: &mut Bits, symbol: usize) {
        let &(_, length, code) = self.0.iter().find(|leaf| leaf.0 == symbol).unwrap();
        bits.put(code, length);
    }
}

fn prefixed(symbol: usize, random: &mut Random) -> (usize, u32, u32) {
    if symbol < 4 {
        return (symbol + 1, 0, 0);
    }
    let extra_bits = (symbol as u32 - 2) >> 1;
    let extra = random.below(1 << extra_bits);
    let value = ((2 + (symbol & 1)) << extra_bits) + extra + 1;
    (value, extra as u32, extra_bits)
}

/// The kinds of images in a stream.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// Holds the parameters of a transform.
    Sub,
    Main,
    /// The main image of an alpha plane: red and blue are zero, and take no bits.
    Alpha,
}

/// Writes an entropy-coded image of random content.
fn image(random: &mut Random, bits: &mut Bits, width: usize, height: usize, kind: Kind) {
    let cache_bits = if random.one_in(2) {
        1 + random.below(11) as u32
    } else {
        0
    };
    bits.put(u32::from(cache_bits != 0), 1);
    if cache_bits != 0 {
        bits.put(cache_bits, 4);
    }
    // A map of groups, all written as literals with an 8-bit code for green alone, or a constant.
    let mut map = vec![0];
    let mut block_bits = 14;
    if kind != Kind::Sub {
        let mapped = random.one_in(2);
        bits.put(u32::from(mapped), 1);
        if mapped {
            block_bits = 2 + random.below(8);
            bits.put(block_bits as u32 - 2, 3);
            let blocks = width.div_ceil(1 << block_bits) * height.div_ceil(1 << block_bits);
            let last = random.below(12);
            map = (0..blocks).map(|_| random.below(last + 1)).collect();
            bits.put(0, 1);
            let green = Code::random(random, 280, 12.min(last + 1), last);
            for group in &mut map {
                if !green.0.iter().any(|leaf| leaf.0 == *group) {
                    *group = last;
                }
            }
            green.write(random, bits, 280);
            let zero = Code(vec![(0, 0, 0)]);
            for size in [256, 256, 256, 40] {
                zero.write(random, bits, size);
            }
            for &group in &map {
                green.put(bits, group);
            }
        }
    }
    let map_width = width.div_ceil(1 << block_bits);
    let alpha_is_flat = kind == Kind::Alpha && random.one_in(2);
    let green_size = 280 + if cache_bits == 0 { 0 } else { 1 << cache_bits };
    let groups: Vec<[Code; 5]> = (0..=*map.iter().max().unwrap())
        .map(|_| {
            let max = [2, 5, 40, 300][random.below(4)];
            let mut channel = 0;
            let flat = kind == Kind::Alpha && alpha_is_flat;
            [green_size, 256, 256, 256, 40].map(|size| {
                channel += 1;
                let zero = match channel {
                    2 | 3 => kind == Kind::Alpha,
                    4 => flat,
                    _ => false,
                };
                if zero {
                    let code = Code(vec![(0, 0, 0)]);
                    code.write(random, bits, size);
                    return code;
                }
                let leaves = 1 + random.below(max);
                let first = random.below(size.min(256));
                let code = Code::random(random, size, leaves, first);
                code.write(random, bits, size);
                code
            })
        })
        .collect();
    let mut at = 0;
    while at < width * height {
        let (x, y) = (at % width, at / width);
        let codes = &groups[map[(y >> block_bits) * map_width + (x >> block_bits)]];
        let (symbol, length, code) = codes[0].pick(random);
        if (256..280).contains(&symbol) {
            let (count, extra, extra_bits) = prefixed(symbol - 256, random);
            let (distance_symbol, distance_length, distance_code) = codes[4].pick(random);
            let (distance, distance_extra, distance_bits) = prefixed(distance_symbol, random);
            // The nearest neighbours are at most 7 rows and 8 pixels away.
            let reach = if distance > 120 {
                distance - 120
            } else {
                7 * width + 8
            };
            if count <= width * height - at && reach <= at {
                bits.put(code, length);
                bits.put(extra, extra_bits);
                bits.put(distance_code, distance_length);
                bits.put(distance_extra, distance_bits);
                at += count;
                continue;
            }
        } else if symbol >= 280 {
            bits.put(code, length);
            at += 1;
            continue;
        }
        let literal = if symbol < 256 {
            symbol
        } else {
            codes[0].0.iter().find(|leaf| leaf.0 < 256).unwrap().0
        };
        codes[0].put(bits, literal);
        for code in &codes[1..4] {
            let (_, length, word) = code.pick(random);
            bits.put(word, length);
        }
        at += 1;
    }
}

/// A random stream without its header.
fn stream(random: &mut Random, width: usize, height: usize, main: Kind) -> Vec<u8> {
    let mut bits = Bits::default();
    let mut kinds = [0, 1, 2, 3];
    for i in (1..4).rev() {
        kinds.swap(i, random.below(i + 1));
    }
    let mut coded_width = width;
    for &kind in &kinds[..random.below(5)] {
        bits.put(1, 1);
        bits.put(kind, 2);
        match kind {
            0 | 1 => {
                let block = random.below(8);
                bits.put(block as u32, 3);
                let [w, h] = [coded_width, height].map(|side| side.div_ceil(4 << block));
                image(random, &mut bits, w, h, Kind::Sub);
            }
            2 => {}
            _ => {
                let colors = 1 + {
                    let max = [2, 4, 16, 256][random.below(4)];
                    random.below(max)
                };
                bits.put(colors as u32 - 1, 8);
                image(random, &mut bits, colors, 1, Kind::Sub);
                coded_width = width.div_ceil(match colors {
                    0..=2 => 8,
                    3..=4 => 4,
                    5..=16 => 2,
                    _ => 1,
                });
            }
        }
    }
    bits.put(0, 1);
    image(random, &mut bits, coded_width, height, main);
    bits.bytes
}

fn random_size(random: &mut Random) -> (usize, usize) {
    let limit = [4, 40, 200][random.below(3)];
    (1 + random.below(limit), 1 + random.below(limit))
}

/// A random stream with its header, as in a `VP8L` chunk.
fn payload(seed: u64) -> Vec<u8> {
    let mut random = Random(seed);
    let (width, height) = random_size(&mut random);
    let alpha = random.below(2);
    let header = (width - 1) | (height - 1) << 14 | alpha << 28;
    let mut out = vec![0x2F];
    out.extend((header as u32).to_le_bytes());
    out.extend(stream(&mut random, width, height, Kind::Main));
    out
}

#[test]
fn random_streams_match_dwebp() {
    if !has_tool("dwebp") {
        return;
    }
    let dir = temp_dir("random_streams");
    let count = std::env::var("HEIFER_WEBP_STREAMS").map_or(300, |n| n.parse().unwrap());
    for seed in 0..count {
        let payload = payload(seed);
        let ours = decode(&payload, 1 << 20).map(|image| image.rgba);
        assert!(ours.is_ok(), "stream {seed}: {ours:?}");
        assert!(
            ours.ok() == dwebp(&dir, &riff(b"VP8L", &payload)),
            "stream {seed} differs"
        );
    }
}

/// The same check without `dwebp`: a hash of the pixels that the test above found right.
#[test]
fn random_streams_keep_their_pixels() {
    let hash = (0..300).fold(0xCBF2_9CE4_8422_2325, |hash, seed| {
        fnv(hash, &decode(&payload(seed), 1 << 20).unwrap().rgba)
    });
    assert_eq!(hash, 0x751d_4db6_af44_72b3, "{hash:#x}");
}

/// A stream whose blocks use the first and the last of `last + 1` groups. The others hold no more
/// than one symbol per code.
fn sparse_groups(last: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    let single = |bits: &mut Bits, symbol: u32| {
        bits.put(0b101, 3);
        bits.put(symbol, 8);
    };
    let pair = |bits: &mut Bits, symbol: u32| {
        bits.put(0b111, 3);
        bits.put(0, 8);
        bits.put(symbol, 8);
    };
    // An 8x8 image without transform or colour cache, in blocks of 4x4.
    let header = 7 | 7 << 14;
    bits.put(0x2F, 8);
    bits.put(header, 32);
    bits.put(0b100, 3);
    bits.put(0, 3);
    // The four groups: 0, last, last, 0, whose green and red bits are equal.
    bits.put(0, 1);
    pair(&mut bits, last & 0xFF);
    pair(&mut bits, last >> 8);
    for _ in 0..3 {
        single(&mut bits, 0);
    }
    bits.put(0b00_11_11_00, 8);
    for group in 0..=last {
        let symbol = group % 251;
        if group == last {
            pair(&mut bits, 200);
        } else {
            single(&mut bits, symbol);
        }
        for channel in 1..4 {
            single(&mut bits, symbol / channel);
        }
        single(&mut bits, 0);
    }
    // One bit for each pixel of the last group.
    bits.put(0x9D3A_57C6, 32);
    bits.bytes
}

/// Group numbers take 16 bits, and tables are only built for the groups in use.
#[test]
fn sparse_groups_match_dwebp() {
    let dir = temp_dir("sparse_groups");
    let compare = has_tool("dwebp");
    for last in [0x0101, 0x01FF, 0x1203, 0xFFFF] {
        let payload = sparse_groups(last);
        let ours = decode(&payload, 64).unwrap().rgba;
        // The first block uses group 0, all zeros; the second has the red of the last group.
        assert_eq!(ours[..4], [0; 4]);
        assert_eq!(u32::from(ours[16]), last % 251);
        if compare {
            assert!(
                Some(ours) == dwebp(&dir, &riff(b"VP8L", &payload)),
                "{last}"
            );
        }
    }
}

/// `decode_alpha` reads the same streams, without the header, and keeps the green channel. It has
/// a shorter way when the others are zero, which must see the same errors.
#[test]
fn alpha_is_the_green_channel() {
    let (mut decoded, mut refused) = (0, 0);
    for seed in 0..1200 {
        let mut random = Random(seed);
        let (width, height) = random_size(&mut random);
        let kind = [Kind::Alpha, Kind::Alpha, Kind::Main][seed as usize % 3];
        let valid = stream(&mut random, width, height, kind);
        for round in 0..6 {
            let mut stream = valid.clone();
            match round {
                0 => {}
                1 => stream.truncate(stream.len() - random.below(stream.len().min(40))),
                _ => {
                    let at = random.below(stream.len());
                    stream[at] ^= 1 << random.below(8);
                }
            }
            let mut payload = vec![0x2F];
            payload.extend(((width - 1) as u32 | ((height - 1) as u32) << 14).to_le_bytes());
            payload.extend(&stream);
            let green = decode(&payload, 1 << 20).map(|image| {
                let pixels = image.rgba.chunks_exact(4);
                pixels.map(|pixel| pixel[1]).collect::<Vec<u8>>()
            });
            match green {
                Ok(_) => decoded += 1,
                Err(_) => refused += 1,
            }
            let alpha = decode_alpha(&stream, width as u32, height as u32);
            assert!(alpha == green, "stream {seed}, round {round}");
        }
    }
    assert!(decoded > 1500 && refused > 1500, "{decoded} {refused}");
}

/// Streams cut or changed anywhere give pixels or an error, and never panic. `dwebp`, when there
/// is one, must agree on both.
#[test]
fn damaged_streams() {
    let dir = temp_dir("damaged_streams");
    let compare = has_tool("dwebp");
    let mut random = Random(1);
    let (mut decoded, mut refused) = (0, 0);
    for seed in 0..200 {
        let payload = payload(seed);
        for round in 0..60 {
            let mut damaged = payload.clone();
            if round % 3 == 0 {
                damaged.truncate(random.below(payload.len()));
            } else {
                for _ in 0..1 + random.below(3) {
                    // Most damage goes to the headers, where it has the widest effects.
                    let limit = [damaged.len(), damaged.len().min(200)][random.below(2)];
                    let at = random.below(limit);
                    damaged[at] ^= 1 << random.below(8);
                }
            }
            // dwebp also reads the padding of a chunk of odd size.
            damaged.resize(damaged.len().next_multiple_of(2), 0);
            let ours = decode(&damaged, 1 << 18).map(|image| image.rgba);
            match ours {
                Ok(_) => decoded += 1,
                Err(_) => refused += 1,
            }
            // Larger images are refused here, not by dwebp.
            if compare && round < 6 && ours != Err(heifer_webp_dec::Error::TooLarge) {
                let theirs = dwebp(&dir, &riff(b"VP8L", &damaged));
                assert!(ours.ok() == theirs, "stream {seed}, round {round}");
            }
        }
    }
    assert!(decoded > 1000 && refused > 1000, "{decoded} {refused}");
}
