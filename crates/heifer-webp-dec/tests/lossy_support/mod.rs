//! Inputs for the lossy decoder tests: random VP8 streams that use every feature of key frames.

use heifer_webp_dec::vp8::tables::COEFF_UPDATE_PROBS;

/// Pseudo-random numbers (xorshift64*), the same on every machine.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as u32
    }

    /// A number below `n`.
    pub fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }

    pub fn chance(&mut self, percent: u32) -> bool {
        self.below(100) < percent
    }
}

/// The boolean encoder of RFC 6386 §7.3.
struct BoolWriter {
    out: Vec<u8>,
    range: u32,
    bottom: u32,
    bit_count: u32,
}

impl BoolWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            range: 255,
            bottom: 0,
            bit_count: 24,
        }
    }

    fn carry(&mut self) {
        for byte in self.out.iter_mut().rev() {
            *byte = byte.wrapping_add(1);
            if *byte != 0 {
                break;
            }
        }
    }

    fn bool(&mut self, prob: u8, bit: bool) {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        if bit {
            let (bottom, overflow) = self.bottom.overflowing_add(split);
            assert!(!overflow);
            self.bottom = bottom;
            self.range -= split;
        } else {
            self.range = split;
        }
        while self.range < 128 {
            self.range <<= 1;
            if self.bottom >> 31 != 0 {
                self.carry();
            }
            self.bottom <<= 1;
            self.bit_count -= 1;
            if self.bit_count == 0 {
                self.out.push((self.bottom >> 24) as u8);
                self.bottom &= 0xff_ffff;
                self.bit_count = 8;
            }
        }
    }

    fn literal(&mut self, bits: u32, value: u32) {
        for i in (0..bits).rev() {
            self.bool(128, value >> i & 1 != 0);
        }
    }

    fn flag(&mut self, value: bool) {
        self.literal(1, u32::from(value));
    }

    /// A flag, then a magnitude and a sign if `value` is not 0.
    fn optional_signed(&mut self, bits: u32, value: i32) {
        self.flag(value != 0);
        if value != 0 {
            self.literal(bits, value.unsigned_abs());
            self.flag(value < 0);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        // Zero bits push the last ones out.
        self.literal(32, 0);
        self.out
    }
}

/// What a random stream uses.
#[derive(Debug, Clone)]
pub struct Features {
    pub width: u32,
    pub height: u32,
    /// Base-2 logarithm of the number of token partitions.
    pub log2_partitions: u32,
    pub segments: bool,
    pub segment_map: bool,
    pub segment_values: bool,
    pub absolute: bool,
    pub simple_filter: bool,
    pub level: u32,
    pub sharpness: u32,
    pub filter_deltas: bool,
    pub skip: bool,
    pub quantizer: u32,
    pub new_probs: bool,
}

impl Features {
    pub fn random(rng: &mut Rng) -> Self {
        let side = |rng: &mut Rng| 1 + rng.below(100);
        Self {
            width: side(rng),
            height: side(rng),
            log2_partitions: rng.below(4),
            segments: rng.chance(60),
            segment_map: rng.chance(80),
            segment_values: rng.chance(90),
            absolute: rng.chance(50),
            simple_filter: rng.chance(30),
            level: if rng.chance(10) { 0 } else { rng.below(64) },
            sharpness: if rng.chance(40) { 0 } else { rng.below(8) },
            filter_deltas: rng.chance(50),
            skip: rng.chance(70),
            quantizer: rng.below(128) >> rng.below(4),
            new_probs: rng.chance(70),
        }
    }
}

/// The payload of a `VP8 ` chunk with these features. After the header, the partitions are random
/// bytes: any bytes are valid modes and tokens, spread as the probabilities say.
pub fn random_stream(rng: &mut Rng, f: &Features) -> Vec<u8> {
    let mut w = BoolWriter::new();
    let signed = |rng: &mut Rng, max: u32| rng.below(2 * max + 1) as i32 - max as i32;
    w.literal(2, rng.below(4));
    w.flag(f.segments);
    if f.segments {
        w.flag(f.segment_map);
        w.flag(f.segment_values);
        if f.segment_values {
            w.flag(f.absolute);
            for bits in [7, 6] {
                for _ in 0..4 {
                    let value = match (f.absolute, bits) {
                        (true, 7) => rng.below(40) as i32,
                        (true, _) => rng.below(64) as i32,
                        (false, _) => signed(rng, 20),
                    };
                    w.optional_signed(bits, value);
                }
            }
        }
        if f.segment_map {
            for _ in 0..3 {
                w.flag(true);
                w.literal(8, rng.below(256));
            }
        }
    }
    w.flag(f.simple_filter);
    w.literal(6, f.level);
    w.literal(3, f.sharpness);
    w.flag(f.filter_deltas);
    if f.filter_deltas {
        w.flag(true);
        for _ in 0..8 {
            let value = signed(rng, 30);
            w.optional_signed(6, value);
        }
    }
    w.literal(2, f.log2_partitions);
    w.literal(7, f.quantizer);
    for _ in 0..5 {
        let value = if rng.chance(50) { signed(rng, 15) } else { 0 };
        w.optional_signed(4, value);
    }
    w.flag(rng.chance(50));
    // Few and small coefficients: a smooth picture is what makes the loop filters work.
    let end = rng.below(256);
    for (i, &update) in (COEFF_UPDATE_PROBS.as_flattened().as_flattened())
        .as_flattened()
        .iter()
        .enumerate()
    {
        let new = f.new_probs && rng.chance(80);
        w.bool(update, new);
        if new {
            let prob = match i % 11 {
                0 => end,
                1 | 2 => 100 + rng.below(156),
                _ => 200 + rng.below(56),
            };
            w.literal(8, prob);
        }
    }
    w.flag(f.skip);
    if f.skip {
        w.literal(8, rng.below(256));
    }

    let macroblocks = f.width.div_ceil(16) * f.height.div_ceil(16);
    let random = |rng: &mut Rng, len: u32| (0..len).map(|_| rng.next() as u8).collect::<Vec<_>>();
    let mut first = w.finish();
    first.extend(random(rng, macroblocks * 32 + 16));
    let mut stream = frame_tag(first.len(), f.width, f.height);
    // The two high bits of the sizes ask for scaling.
    stream[7] |= (rng.below(4) << 6) as u8;
    stream[9] |= (rng.below(4) << 6) as u8;
    stream.extend(first);
    let count = 1 << f.log2_partitions;
    let partitions: Vec<_> = (0..count)
        .map(|_| {
            let mut bytes = random(rng, (macroblocks / count + 8) * 1000);
            // The range starts at 255, and the value of a real stream is always below it.
            bytes[0] = bytes[0].min(254);
            bytes
        })
        .collect();
    for partition in &partitions[1..] {
        stream.extend(&(partition.len() as u32).to_le_bytes()[..3]);
    }
    // The sizes above are those of all partitions but the last: put the others first.
    stream.extend(partitions[1..].concat());
    stream.extend(&partitions[0]);
    stream
}

/// The 10 bytes before the first partition of a key frame.
pub fn frame_tag(first_partition: usize, width: u32, height: u32) -> Vec<u8> {
    let tag = 1 << 4 | (first_partition as u32) << 5;
    let mut out = tag.to_le_bytes()[..3].to_vec();
    out.extend([0x9d, 0x01, 0x2a]);
    out.extend((width as u16).to_le_bytes());
    out.extend((height as u16).to_le_bytes());
    out
}

/// A WebP file with this `VP8 ` payload.
pub fn riff(payload: &[u8]) -> Vec<u8> {
    let padded = payload.len().next_multiple_of(2);
    let mut out = b"RIFF".to_vec();
    out.extend((padded as u32 + 12).to_le_bytes());
    out.extend(b"WEBPVP8 ");
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(payload);
    out.resize(20 + padded, 0);
    out
}

/// The `VP8 ` payload of a WebP file.
pub fn vp8_chunk(file: &[u8]) -> &[u8] {
    let mut rest = &file[12..];
    loop {
        let len = u32::from_le_bytes(rest[4..8].try_into().unwrap()) as usize;
        if &rest[..4] == b"VP8 " {
            return &rest[8..8 + len];
        }
        rest = &rest[8 + len.next_multiple_of(2)..];
    }
}
