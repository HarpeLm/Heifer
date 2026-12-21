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
    /// The range, always 128..=255 between two bools, in the 8 most significant bits like the part
    /// of `value` it is compared with.
    range: u64,
}

/// One unit of the range.
const UNIT: u64 = 1 << 56;

/// `(range - 1) * prob / 256`, rounded down and not shifted. Each bool depends on the range left
/// by the previous one, and this is most of that chain: a multiplication is all it takes.
#[inline(always)]
fn scale(range: u64, prob: u8) -> u64 {
    if cfg!(target_pointer_width = "64") {
        ((u128::from(range - UNIT) * u128::from(prob)) >> 64) as u64
    } else {
        (((range - UNIT) >> 56) * u64::from(prob)) >> 8
    }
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
            range: 255 * UNIT,
        }
    }

    /// Makes at least [`BOOLS_PER_REFILL`] bools available to [`Self::bool_loaded`].
    #[inline(always)]
    pub(super) fn refill(&mut self) {
        if self.bits < BOOLS_PER_REFILL * 7 + 1 {
            let next = match self.data.get(self.pos..).and_then(|d| d.first_chunk::<8>()) {
                Some(bytes) => u64::from_be_bytes(*bytes),
                None => last_bytes(self.data, self.pos),
            };
            self.value |= next >> self.bits;
            let bytes = (63 - self.bits) >> 3;
            self.pos += bytes as usize;
            self.bits += bytes * 8;
            // The partial byte below the loaded bits is loaded again by the next refill.
        }
    }

    /// Reads a bool that is false with probability `prob` / 256, from the bits already loaded.
    #[inline(always)]
    pub(super) fn bool_loaded(&mut self, prob: u8) -> bool {
        let split = scale(self.range, prob) + 1;
        let big_split = split << 56;
        if self.value >= big_split {
            self.normalize((self.range >> 56) - split, self.value - big_split);
            true
        } else {
            self.normalize(split, self.value);
            false
        }
    }

    #[inline(always)]
    fn normalize(&mut self, range: u64, value: u64) {
        let shift = range.leading_zeros();
        self.range = range << shift;
        self.value = value << (shift - 56);
        self.bits -= shift as i32 - 56;
    }

    /// Reads a sign from the bits already loaded, and applies it to `value` without a branch: signs
    /// are random. It cannot be the first bool of the partition.
    #[inline(always)]
    pub(super) fn signed_loaded(&mut self, value: i32) -> i32 {
        // The range is at most 254 after the first bool: each half needs a shift of 1.
        let split = (self.range >> 56).div_ceil(2);
        let big_split = split << 56;
        let bit = self.value >= big_split;
        let (range, value_left) = if bit {
            (self.range - big_split, self.value - big_split)
        } else {
            (big_split, self.value)
        };
        self.range = range << 1;
        self.value = value_left << 1;
        self.bits -= 1;
        if bit { -value } else { value }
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

/// The 8 bytes from `pos`, when the data ends among them or before: zeros follow it.
#[cold]
#[inline(never)]
fn last_bytes(data: &[u8], pos: usize) -> u64 {
    let mut bytes = [0; 8];
    let rest = data.get(pos..).unwrap_or_default();
    bytes[..rest.len()].copy_from_slice(rest);
    u64::from_be_bytes(bytes)
}
