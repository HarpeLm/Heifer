//! Boolean entropy decoder (RFC 6386 §7).

/// Reads the bools of one partition. Past the end it reads zeros; see [`BoolReader::past_end`].
#[derive(Clone, Copy)]
pub(super) struct BoolReader<'a> {
    data: &'a [u8],
    /// Bytes loaded so far, zeros after the end of `data` included.
    pos: usize,
    /// The next bits of the stream, from the most significant one.
    value: u64,
    /// How many bits of `value` are loaded.
    bits: i32,
    /// Always 128..=255 between two bools.
    range: u32,
}

/// Bools that can always be read after a [`BoolReader::refill`]: each one uses at most 7 bits, and
/// needs 8 loaded ones.
const BOOLS_PER_REFILL: i32 = 5;

impl<'a> BoolReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            value: 0,
            bits: 0,
            range: 255,
        }
    }

    /// Makes at least [`BOOLS_PER_REFILL`] bools available to [`Self::bool_loaded`].
    #[inline(always)]
    pub(super) fn refill(&mut self) {
        if self.bits < BOOLS_PER_REFILL * 7 + 1 {
            let next = match self.data.get(self.pos..).and_then(|d| d.first_chunk::<8>()) {
                Some(bytes) => u64::from_be_bytes(*bytes),
                None => self.last_bytes(),
            };
            self.value |= next >> self.bits;
            let bytes = (63 - self.bits) >> 3;
            self.pos += bytes as usize;
            self.bits += bytes * 8;
            // The partial byte below the loaded bits is loaded again by the next refill.
        }
    }

    /// The next 8 bytes when the data ends among them.
    #[cold]
    #[inline(never)]
    fn last_bytes(&self) -> u64 {
        let mut bytes = [0; 8];
        let rest = self.data.get(self.pos..).unwrap_or_default();
        bytes[..rest.len()].copy_from_slice(rest);
        u64::from_be_bytes(bytes)
    }

    /// Reads a bool that is false with probability `prob` / 256, from the bits already loaded.
    #[inline(always)]
    pub(super) fn bool_loaded(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let big_split = u64::from(split) << 56;
        let bit = self.value >= big_split;
        if bit {
            self.range -= split;
            self.value -= big_split;
        } else {
            self.range = split;
        }
        let shift = self.range.leading_zeros() - 24;
        self.range <<= shift;
        self.value <<= shift;
        self.bits -= shift as i32;
        bit
    }

    /// Reads a sign from the bits already loaded, and applies it to `value` without a branch: signs
    /// are random.
    #[inline(always)]
    pub(super) fn signed_loaded(&mut self, value: i32) -> i32 {
        let split = (self.range + 1) >> 1;
        let big_split = u64::from(split) << 56;
        let bit = self.value >= big_split;
        self.range = if bit { self.range - split } else { split };
        self.value -= if bit { big_split } else { 0 };
        let shift = self.range.leading_zeros() - 24;
        self.range <<= shift;
        self.value <<= shift;
        self.bits -= shift as i32;
        let mask = -i32::from(bit);
        (value ^ mask) - mask
    }

    /// Reads a bool that is false with probability `prob` / 256.
    #[inline(always)]
    pub(super) fn bool(&mut self, prob: u8) -> bool {
        self.refill();
        self.bool_loaded(prob)
    }

    /// Reads a one-bit flag.
    pub(super) fn flag(&mut self) -> bool {
        self.bool(128)
    }

    /// Reads an unsigned number of `n` bits.
    pub(super) fn literal(&mut self, n: u32) -> u8 {
        (0..n).fold(0, |v, _| (v << 1) | u8::from(self.flag()))
    }

    /// Reads a flag, then, if it is set, a magnitude of `n` bits and its sign; 0 otherwise.
    pub(super) fn optional_signed(&mut self, n: u32) -> i32 {
        if !self.flag() {
            return 0;
        }
        let magnitude = i32::from(self.literal(n));
        if self.flag() { -magnitude } else { magnitude }
    }

    /// Whether bools were read from beyond the end of the data.
    pub(super) fn past_end(&self) -> bool {
        self.pos * 8 > self.data.len() * 8 + self.bits as usize
    }
}
