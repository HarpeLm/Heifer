//! Little-endian bit reader over a 64-bit window.

use crate::Error;

/// Reads bits, least significant first. Past the end of the data it returns zeros:
/// [`check`](Self::check) tells whether any of them was consumed.
#[derive(Clone)]
pub(super) struct BitReader<'a> {
    data: &'a [u8],
    /// The next bits. Bits above `count` may already hold data that the next refill reads again.
    bits: u64,
    count: u32,
    /// Zero bits appended after the end of the data.
    padding: u64,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bits: 0,
            count: 0,
            padding: 0,
        }
    }

    /// Makes at least 56 bits available.
    #[inline(always)]
    pub fn refill(&mut self) {
        if let Some(next) = self.data.first_chunk::<8>() {
            self.bits |= u64::from_le_bytes(*next) << self.count;
            self.data = &self.data[((63 - self.count) >> 3) as usize..];
            self.count |= 56;
        } else {
            *self = self.clone().refill_at_end();
        }
    }

    // By value: a reference would keep the reader in memory instead of registers in the loops that
    // read pixels.
    #[cold]
    #[inline(never)]
    fn refill_at_end(mut self) -> Self {
        while self.count < 56 {
            if let Some((&byte, rest)) = self.data.split_first() {
                self.bits |= u64::from(byte) << self.count;
                self.data = rest;
            } else {
                self.padding += 8;
            }
            self.count += 8;
        }
        self
    }

    /// The next bits, without consuming them. Valid up to the count left by the last refill.
    #[inline(always)]
    pub fn peek(&self) -> u64 {
        self.bits
    }

    /// Drops `count` bits, which the last refill made available.
    #[inline(always)]
    pub fn consume(&mut self, count: u32) {
        self.bits >>= count;
        self.count -= count;
    }

    /// Reads `count` bits (at most 32) that the last refill made available.
    #[inline(always)]
    pub fn take(&mut self, count: u32) -> u32 {
        let value = self.bits & ((1 << count) - 1);
        self.consume(count);
        value as u32
    }

    /// Refills, then reads `count` bits (at most 32).
    #[inline]
    pub fn read(&mut self, count: u32) -> u32 {
        self.refill();
        self.take(count)
    }

    /// Reads one bit.
    #[inline]
    pub fn flag(&mut self) -> bool {
        self.read(1) != 0
    }

    /// Fails when bits past the end of the data were consumed.
    #[inline(always)]
    pub fn check(&self) -> Result<(), Error> {
        if self.padding > u64::from(self.count) {
            return Err(Error::UnexpectedEof);
        }
        Ok(())
    }
}
