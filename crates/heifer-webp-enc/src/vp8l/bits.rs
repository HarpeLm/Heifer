//! Bit writer, least significant bit first.

/// Up to 64 bits on their way to a [`BitWriter`].
#[derive(Clone, Copy, Default)]
pub(super) struct Bits {
    value: u64,
    count: u32,
}

impl Bits {
    /// Appends the `count` low bits of `value` (higher bits must be zero).
    #[inline]
    pub(super) fn put(&mut self, value: u32, count: u32) {
        self.value |= u64::from(value) << self.count;
        self.count += count;
    }
}

/// Bits are gathered in a 64-bit word and written out by whole bytes.
#[derive(Default)]
pub(super) struct BitWriter {
    out: Vec<u8>,
    word: u64,
    used: u32,
}

impl BitWriter {
    /// Appends the `count` low bits of `value` (at most 32; higher bits must be zero).
    #[inline]
    pub(super) fn put(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32 && u64::from(value) >> count == 0);
        self.word |= u64::from(value) << self.used;
        self.used += count;
        if self.used >= 32 {
            self.out
                .extend_from_slice(&(self.word as u32).to_le_bytes());
            self.word >>= 32;
            self.used -= 32;
        }
    }

    #[inline]
    pub(super) fn put_all(&mut self, bits: Bits) {
        self.put(bits.value as u32, bits.count.min(32));
        if bits.count > 32 {
            self.put((bits.value >> 32) as u32, bits.count - 32);
        }
    }

    /// Number of bits written so far.
    pub(super) fn bits(&self) -> u64 {
        self.out.len() as u64 * 8 + u64::from(self.used)
    }

    /// Appends everything `other` holds.
    pub(super) fn append(&mut self, other: &Self) {
        for word in other.out.chunks_exact(4) {
            self.put(u32::from_le_bytes([word[0], word[1], word[2], word[3]]), 32);
        }
        self.put(other.word as u32, other.used);
    }

    /// Pads the last byte with zeros and returns the bytes.
    pub(super) fn finish(mut self) -> Vec<u8> {
        let tail = self.used.div_ceil(8) as usize;
        self.out.extend_from_slice(&self.word.to_le_bytes()[..tail]);
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::BitWriter;

    #[test]
    fn bits_are_little_endian_across_words() {
        let mut w = BitWriter::default();
        w.put(0b101, 3);
        w.put(0xffff_ffff, 32);
        w.put(0, 2);
        w.put(1, 1);
        assert_eq!(w.bits(), 38);
        let mut copy = BitWriter::default();
        copy.put(1, 1);
        copy.append(&w);
        assert_eq!(copy.finish(), [0xfb, 0xff, 0xff, 0xff, 0x4f]);
        assert_eq!(w.finish(), [0xfd, 0xff, 0xff, 0xff, 0x27]);
    }
}
