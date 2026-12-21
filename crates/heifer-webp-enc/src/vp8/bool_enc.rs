//! Boolean entropy encoder (RFC 6386 §7).

/// Writes bits of known probability; `finish` returns the bytes.
pub struct BoolEncoder {
    out: Vec<u8>,
    /// Bits not yet written: `8 + pending` of them, plus a carry bit above.
    low: u64,
    range: u32,
    pending: u32,
}

impl BoolEncoder {
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            out: Vec::with_capacity(bytes),
            low: 0,
            range: 255,
            pending: 0,
        }
    }

    /// Writes `bit`, which is `false` with probability `prob / 256`.
    #[inline]
    pub fn put(&mut self, bit: bool, prob: u8) {
        self.put_all(std::iter::once((bit, prob)));
    }

    /// Writes many bits: faster than one by one, as the state stays in registers.
    #[inline]
    pub fn put_all(&mut self, bits: impl Iterator<Item = (bool, u8)>) {
        let (mut low, mut range, mut pending) = (self.low, self.range, self.pending);
        for (bit, prob) in bits {
            let split = 1 + (((range - 1) * u32::from(prob)) >> 8);
            low += if bit { u64::from(split) } else { 0 };
            range = if bit { range - split } else { split };
            let shift = range.leading_zeros() - 24;
            range <<= shift;
            low <<= shift;
            pending += shift;
            if pending >= 40 {
                (self.low, self.pending) = (low, pending);
                self.flush_bytes(5);
                (low, pending) = (self.low, self.pending);
            }
        }
        (self.low, self.range, self.pending) = (low, range, pending);
    }

    /// Moves the top `n` bytes (at most 5) to the output, carry included.
    fn flush_bytes(&mut self, n: u32) {
        let keep = 8 + self.pending - 8 * n;
        let top = self.low >> keep;
        self.low &= (1 << keep) - 1;
        self.pending -= 8 * n;
        if top >> (8 * n) != 0 {
            for byte in self.out.iter_mut().rev() {
                *byte = byte.wrapping_add(1);
                if *byte != 0 {
                    break;
                }
            }
        }
        self.out
            .extend_from_slice(&top.to_be_bytes()[8 - n as usize..]);
    }

    /// Writes the low `bits` bits of `value`, highest first, with even probability.
    pub fn literal(&mut self, value: u32, bits: u32) {
        for i in (0..bits).rev() {
            self.put(value >> i & 1 != 0, 128);
        }
    }

    /// Writes a flag, then when `value` is not zero its magnitude on `bits` bits and its sign.
    pub fn optional_signed(&mut self, value: i32, bits: u32) {
        self.put(value != 0, 128);
        if value != 0 {
            self.literal(value.unsigned_abs(), bits);
            self.put(value < 0, 128);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        // Whole bytes only: the bits after the last one written are zeros.
        let pad = (8 - self.pending % 8) % 8;
        self.low <<= pad;
        self.pending += pad;
        while self.pending > 0 {
            let n = (self.pending / 8).min(5);
            self.flush_bytes(n);
        }
        self.flush_last();
        self.out
    }

    fn flush_last(&mut self) {
        self.pending = 8;
        self.low <<= 8;
        self.flush_bytes(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Straight from RFC 6386 §7.3, one bit at a time.
    struct Reader<'a> {
        data: &'a [u8],
        value: u32,
        range: u32,
        bits: u32,
    }

    impl<'a> Reader<'a> {
        fn new(data: &'a [u8]) -> Self {
            let mut r = Self {
                data,
                value: 0,
                range: 255,
                bits: 0,
            };
            r.value = r.byte() << 8 | r.byte();
            r
        }

        fn byte(&mut self) -> u32 {
            let Some((&first, rest)) = self.data.split_first() else {
                return 0;
            };
            self.data = rest;
            u32::from(first)
        }

        fn get(&mut self, prob: u8) -> bool {
            let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
            let bit = self.value >= split << 8;
            if bit {
                self.range -= split;
                self.value -= split << 8;
            } else {
                self.range = split;
            }
            while self.range < 128 {
                self.value <<= 1;
                self.range <<= 1;
                self.bits += 1;
                if self.bits == 8 {
                    self.bits = 0;
                    self.value |= self.byte();
                }
            }
            bit
        }
    }

    #[test]
    fn bits_come_back() {
        let mut seed = 1u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 16
        };
        for (len, constant) in [
            (0, None),
            (1, None),
            (7, None),
            (20_000, None),
            (20_000, Some(255u8)),
        ] {
            let bits: Vec<(bool, u8)> = (0..len)
                .map(|_| {
                    let prob = constant.unwrap_or((next() & 255).max(1) as u8);
                    // With a constant, always the unlikely bit: long runs of 0xFF and carries.
                    (constant.is_some() || next() & 255 > u32::from(prob), prob)
                })
                .collect();
            let mut w = BoolEncoder::with_capacity(0);
            for &(bit, prob) in &bits {
                w.put(bit, prob);
            }
            let bytes = w.finish();
            let mut r = Reader::new(&bytes);
            for (i, &(bit, prob)) in bits.iter().enumerate() {
                assert_eq!(r.get(prob), bit, "bit {i} of {len}");
            }
        }
    }
}
