//! Test helpers.

use crate::cabac::{ContextModel, RANGE_TAB_LPS};

/// Writes bits MSB-first, with Exp-Golomb helpers, to build test parameter sets.
#[derive(Clone, Default)]
pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    n: usize,
}

impl BitWriter {
    pub(crate) fn bit(&mut self, b: bool) -> &mut Self {
        if self.n % 8 == 0 {
            self.bytes.push(0);
        }
        if b {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.n % 8);
        }
        self.n += 1;
        self
    }
    pub(crate) fn bits(&mut self, v: u32, n: u32) -> &mut Self {
        for i in (0..n).rev() {
            self.bit(i < 32 && (v >> i) & 1 == 1);
        }
        self
    }
    pub(crate) fn ue(&mut self, v: u32) -> &mut Self {
        let x = v + 1;
        let len = 32 - x.leading_zeros();
        self.bits(0, len - 1).bits(x, len)
    }
    pub(crate) fn se(&mut self, v: i32) -> &mut Self {
        self.ue(if v > 0 {
            2 * v as u32 - 1
        } else {
            (-2 * v) as u32
        })
    }
    pub(crate) fn is_aligned(&self) -> bool {
        self.n % 8 == 0
    }
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        self.bit(true);
        while self.n % 8 != 0 {
            self.bit(false);
        }
        std::mem::take(&mut self.bytes)
    }
}

/// The arithmetic encoder of §9.3.4.7 in its simplest form, bit by bit, to write slice data.
pub(crate) struct CabacWriter {
    low: u32,
    range: u32,
    first: bool,
    outstanding: u32,
    out: BitWriter,
}

impl CabacWriter {
    pub(crate) fn new() -> Self {
        Self {
            low: 0,
            range: 510,
            first: true,
            outstanding: 0,
            out: BitWriter::default(),
        }
    }

    fn put(&mut self, b: bool) {
        if !std::mem::take(&mut self.first) {
            self.out.bit(b);
        }
        for _ in 0..std::mem::take(&mut self.outstanding) {
            self.out.bit(!b);
        }
    }

    /// Takes the top bit out of `low`, or leaves it for later if a carry can still change it.
    fn put_top_bit(&mut self, half: u32) {
        if self.low >= 2 * half {
            self.low -= 2 * half;
            self.put(true);
        } else if self.low < half {
            self.put(false);
        } else {
            self.low -= half;
            self.outstanding += 1;
        }
    }

    fn renormalize(&mut self) {
        while self.range < 256 {
            self.put_top_bit(256);
            self.range <<= 1;
            self.low <<= 1;
        }
    }

    /// A bin with a context.
    pub(crate) fn bin(&mut self, ctx: &mut ContextModel, bin: bool) {
        let lps = u32::from(RANGE_TAB_LPS[usize::from(ctx.state)][(self.range >> 6 & 3) as usize]);
        self.range -= lps;
        if u8::from(bin) != ctx.mps {
            self.low += self.range;
            self.range = lps;
        }
        ctx.update(u8::from(bin));
        self.renormalize();
    }

    /// The `n` low bits of `v` as bypass bins, most significant first.
    pub(crate) fn bypass(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            self.low <<= 1;
            if (v >> i) & 1 == 1 {
                self.low += self.range;
            }
            self.put_top_bit(512);
        }
    }

    /// `ivlCurrRange = 256` before aligned bypass bins (§9.3.4.3.6).
    pub(crate) fn align(&mut self) {
        self.range = 256;
    }

    /// A terminating bin equal to 0.
    pub(crate) fn go_on(&mut self) {
        self.range -= 2;
        self.renormalize();
    }

    /// A terminating bin equal to 1, then `raw` bytes from the next byte boundary, which end the
    /// data or come before what a new arithmetic encoder writes.
    pub(crate) fn stop(mut self, raw: &[u8]) -> Vec<u8> {
        self.low += self.range - 2;
        self.range = 2;
        self.renormalize();
        self.put(self.low >> 9 & 1 == 1);
        self.out.bit(self.low >> 8 & 1 == 1);
        // Its last bit is the stop bit that `finish` writes.
        let mut data = self.out.finish();
        data.extend_from_slice(raw);
        data
    }
}
