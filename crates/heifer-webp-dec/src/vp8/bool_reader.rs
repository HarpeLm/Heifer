//! Boolean entropy decoder (RFC 6386 §7).

/// Reads the bools of one partition. Past the end it reads zeros; see [`BoolReader::past_end`].
#[derive(Clone, Copy)]
pub(super) struct BoolReader<'a> {
    /// What is not loaded yet.
    data: &'a [u8],
    /// Zero bytes loaded after the end of the data.
    padding: u32,
    /// The next bits of the stream, from the most significant one.
    value: u64,
    /// How many bits of `value` are loaded, at most 63.
    bits: u32,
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

/// Most bits that a bool uses.
const BOOL_BITS: u32 = 7;

impl<'a> BoolReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            padding: 0,
            value: 0,
            bits: 0,
            range: 255 * UNIT,
        }
    }

    /// Makes at least 8 bools available to [`Self::bool_loaded`]. Always loads: testing whether that
    /// is needed costs more, as the answer is hard to predict.
    #[inline(always)]
    pub(super) fn refill(&mut self) {
        let next = match self.data.first_chunk::<8>() {
            Some(bytes) => u64::from_be_bytes(*bytes),
            None => last_bytes(self.data),
        };
        self.value |= next >> self.bits;
        // The partial byte below the loaded bits is loaded again by the next refill.
        let bytes = (!self.bits >> 3 & 7) as usize;
        self.bits |= 56;
        self.data = match self.data.get(bytes..) {
            Some(rest) => rest,
            None => {
                self.padding += (bytes - self.data.len()) as u32;
                &[]
            }
        };
    }

    /// Like [`Self::refill`] for `bools` bools, when enough of them are nearly always left.
    #[inline(always)]
    pub(super) fn ensure(&mut self, bools: u32) {
        // A bool also needs the 8 bits it is compared with.
        if self.bits < bools * BOOL_BITS + 1 {
            self.refill();
        }
    }

    /// Reads a bool that is false with probability `prob` / 256, from the bits already loaded.
    #[inline(always)]
    pub(super) fn bool_loaded(&mut self, prob: u8) -> bool {
        let below = scale(self.range, prob);
        let split = below + 1;
        let big_split = split << 56;
        if self.value >= big_split {
            // This is `range - split`, without waiting for the addition that gives `split`.
            self.normalize(((self.range - UNIT) >> 56) - below, self.value - big_split);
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
        self.bits = self.bits + 56 - shift;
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
        self.padding * 8 > self.bits
    }
}

/// The last bytes, fewer than 8, and zeros after them.
#[cold]
#[inline(never)]
fn last_bytes(data: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    bytes[..data.len()].copy_from_slice(data);
    u64::from_be_bytes(bytes)
}
