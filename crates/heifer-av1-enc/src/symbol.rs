//! Symbol encoder: the inverse of the multi-symbol arithmetic decoder of AV1 §8.2, as in libaom's
//! `od_ec_encode_q15`. The CDFs adapt with the decoder's own `adapt`, so that both sides keep the
//! same probabilities.

use heifer_av1_dec::symbol::{Cdf4, adapt};

const EC_PROB_SHIFT: u32 = 6;
const EC_MIN_PROB: u32 = 4;

/// Writes the symbols of one tile.
#[derive(Debug, Clone)]
pub(crate) struct SymbolEncoder {
    low: u64,
    rng: u32,
    cnt: i32,
    /// Output bytes before carry propagation, one per `u16`.
    precarry: Vec<u16>,
    disable_update: bool,
    /// Adapts the CDFs without writing anything.
    pub(crate) dry: bool,
}

impl SymbolEncoder {
    pub(crate) fn new(disable_cdf_update: bool) -> Self {
        Self {
            low: 0,
            rng: 0x8000,
            cnt: -9,
            precarry: Vec::new(),
            disable_update: disable_cdf_update,
            dry: false,
        }
    }

    /// Writes `symbol` with `cdf` (the decoder's convention: increasing values ending with
    /// 32768, then the adaptation counter), adapting `cdf`.
    #[inline]
    pub(crate) fn symbol<const L: usize>(&mut self, cdf: &mut [u16; L], symbol: usize) {
        let n = L - 1;
        debug_assert!(symbol < n);
        self.encode(cdf, symbol);
        if !self.disable_update {
            adapt(cdf, symbol);
        }
    }

    /// `symbol()` with a packed CDF.
    pub(crate) fn symbol4(&mut self, cdf: &mut Cdf4, symbol: usize) {
        let mut unpacked = cdf.unpacked();
        self.symbol(&mut unpacked, symbol);
        *cdf = Cdf4::new(unpacked);
    }

    /// Writes `symbol` with a CDF that does not adapt.
    pub(crate) fn symbol_fixed(&mut self, cdf: &[u16], symbol: usize) {
        self.encode(cdf, symbol);
    }

    fn encode(&mut self, cdf: &[u16], symbol: usize) {
        if self.dry {
            return;
        }
        let nsyms = (cdf.len() - 1) as u32;
        let icdf = |i: usize| 32768 - u32::from(cdf[i]);
        let fl = if symbol > 0 { icdf(symbol - 1) } else { 32768 };
        let fh = icdf(symbol);
        let r = self.rng;
        let s = symbol as u32;
        let scaled = |f: u32, k: u32| {
            (((r >> 8) * (f >> EC_PROB_SHIFT)) >> (7 - EC_PROB_SHIFT)) + EC_MIN_PROB * (nsyms - k)
        };
        let mut low = self.low;
        let new_r = if fl < 32768 {
            let u = scaled(fl, s);
            let v = scaled(fh, s + 1);
            low += u64::from(r - u);
            u - v
        } else {
            r - scaled(fh, s + 1)
        };
        self.normalize(low, new_r);
    }

    /// `read_bool()`'s inverse: one bit with even odds.
    #[inline]
    pub(crate) fn bool(&mut self, bit: bool) {
        if self.dry {
            return;
        }
        // `encode()` with a CDF of `[16384, 32768]`.
        let v = ((self.rng >> 8) << 7) + EC_MIN_PROB;
        if bit {
            self.normalize(self.low + u64::from(self.rng - v), v);
        } else {
            self.normalize(self.low, self.rng - v);
        }
    }

    /// The part of `level` over 14, as an Exp-Golomb code.
    #[inline]
    pub(crate) fn escape(&mut self, level: u32) {
        if level > 14 {
            let x = level - 14;
            let length = 32 - x.leading_zeros();
            self.literal(length - 1, 0);
            self.literal(length, x);
        }
    }

    /// `read_literal(n)`'s inverse: `n` bits of `value`, most significant first.
    pub(crate) fn literal(&mut self, n: u32, value: u32) {
        for i in (0..n).rev() {
            self.bool(value >> i & 1 == 1);
        }
    }

    /// `read_ns(n)`'s inverse (`SymbolDecoder::read_ns`).
    pub(crate) fn ns(&mut self, n: u32, v: u32) {
        let w = n.ilog2() + 1;
        let m = (1 << w) - n;
        if v < m {
            self.literal(w - 1, v);
        } else {
            let x = v + m;
            self.literal(w - 1, x >> 1);
            self.literal(1, x & 1);
        }
    }

    /// `decode_signed_subexp_with_ref_bool()`'s inverse for loop restoration parameters.
    pub(crate) fn signed_subexp(&mut self, low: i32, high: i32, k: u32, r: i32, val: i32) {
        let recenter = |r: i32, x: i32| -> i32 {
            if x > 2 * r {
                x
            } else if x >= r {
                (x - r) << 1
            } else {
                ((r - x) << 1) - 1
            }
        };
        let mx = high - low;
        let r = r - low;
        let x = val - low;
        let v = if (r << 1) <= mx {
            recenter(r, x)
        } else {
            recenter(mx - 1 - r, mx - 1 - x)
        };
        let (mut i, mut mk) = (0u32, 0i32);
        loop {
            let b2 = if i > 0 { k + i - 1 } else { k };
            let a = 1 << b2;
            if mx <= mk + 3 * a {
                self.ns((mx - mk) as u32, (v - mk) as u32);
                break;
            } else if v >= mk + a {
                self.literal(1, 1);
                i += 1;
                mk += a;
            } else {
                self.literal(1, 0);
                self.literal(b2, (v - mk) as u32);
                break;
            }
        }
    }

    fn normalize(&mut self, mut low: u64, rng: u32) {
        let d = 16 - (32 - rng.leading_zeros()) as i32;
        let mut c = self.cnt;
        let mut s = c + d;
        if s >= 0 {
            c += 16;
            let mut m = (1u64 << c) - 1;
            if s >= 8 {
                self.precarry.push((low >> c) as u16);
                low &= m;
                c -= 8;
                m >>= 8;
            }
            self.precarry.push((low >> c) as u16);
            s = c + d - 24;
            low &= m;
        }
        self.low = low << d;
        self.rng = rng << d;
        self.cnt = s;
    }

    /// Flushes the coder and returns the tile data.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        let l = self.low;
        let mut c = self.cnt;
        let mut s = 10;
        let m = 0x3FFFu64;
        let mut e = ((l + m) & !m) | (m + 1);
        s += c;
        if s > 0 {
            let mut n = (1u64 << (c + 16)) - 1;
            loop {
                self.precarry.push((e >> (c + 16)) as u16);
                e &= n;
                s -= 8;
                c -= 8;
                n >>= 8;
                if s <= 0 {
                    break;
                }
            }
        }
        let mut out = vec![0u8; self.precarry.len()];
        let mut carry = 0u16;
        for i in (0..self.precarry.len()).rev() {
            let v = self.precarry[i] + carry;
            out[i] = v as u8;
            carry = v >> 8;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_av1_dec::SymbolDecoder;

    fn lcg(state: &mut u32) -> u32 {
        *state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        *state >> 16
    }

    #[test]
    fn decoder_reads_back_symbols_bools_and_literals() {
        for disable_update in [false, true] {
            let mut enc_a = [4000u16, 12000, 30000, 32768, 0];
            let mut enc_b = [16384u16, 32768, 0];
            let (mut dec_a, mut dec_b) = (enc_a, enc_b);
            let mut seed = 3;
            let script: Vec<(u32, u32)> = (0..4000)
                .map(|_| (lcg(&mut seed) % 4, lcg(&mut seed)))
                .collect();
            let mut enc = SymbolEncoder::new(disable_update);
            for &(kind, v) in &script {
                match kind {
                    0 => enc.symbol(&mut enc_a, (v % 4) as usize),
                    1 => enc.symbol(&mut enc_b, (v % 2) as usize),
                    2 => enc.bool(v & 1 == 1),
                    _ => enc.literal(7, v & 127),
                }
            }
            let data = enc.finish();
            let mut dec = SymbolDecoder::new(&data, disable_update).unwrap();
            for &(kind, v) in &script {
                match kind {
                    0 => assert_eq!(dec.read_symbol(&mut dec_a).unwrap(), (v % 4) as usize),
                    1 => assert_eq!(dec.read_symbol(&mut dec_b).unwrap(), (v % 2) as usize),
                    2 => assert_eq!(dec.read_bool().unwrap(), v & 1 == 1),
                    _ => assert_eq!(dec.read_literal(7).unwrap(), v & 127),
                }
            }
            dec.finish().unwrap();
            assert_eq!(enc_a, dec_a);
        }
    }

    #[test]
    fn ns_and_signed_subexp_round_trip() {
        fn read_ns(dec: &mut SymbolDecoder<'_>, n: u32) -> u32 {
            let w = n.ilog2() + 1;
            let m = (1 << w) - n;
            let v = dec.read_literal(w - 1).unwrap();
            if v < m {
                return v;
            }
            (v << 1) - m + dec.read_literal(1).unwrap()
        }
        fn inv_recenter(r: i32, v: i32) -> i32 {
            if v > 2 * r {
                v
            } else if v & 1 != 0 {
                r - ((v + 1) >> 1)
            } else {
                r + (v >> 1)
            }
        }
        fn read_signed_subexp(
            dec: &mut SymbolDecoder<'_>,
            low: i32,
            high: i32,
            k: u32,
            r: i32,
        ) -> i32 {
            let mx = high - low;
            let r = r - low;
            let (mut i, mut mk) = (0u32, 0i32);
            let v = loop {
                let b2 = if i > 0 { k + i - 1 } else { k };
                let a = 1 << b2;
                if mx <= mk + 3 * a {
                    break read_ns(dec, (mx - mk) as u32) as i32 + mk;
                } else if dec.read_literal(1).unwrap() == 1 {
                    i += 1;
                    mk += a;
                } else {
                    break dec.read_literal(b2).unwrap() as i32 + mk;
                }
            };
            let x = if (r << 1) <= mx {
                inv_recenter(r, v)
            } else {
                mx - 1 - inv_recenter(mx - 1 - r, v)
            };
            x + low
        }

        let mut enc = SymbolEncoder::new(true);
        for n in [2u32, 3, 5, 7, 16, 40, 128] {
            for v in 0..n {
                enc.ns(n, v);
            }
        }
        let specs = [
            (-5, 11, 1u32, 3),
            (-23, 9, 2, -7),
            (-17, 47, 3, 15),
            (-96, 32, 4, -32),
            (-32, 96, 4, 31),
        ];
        for &(low, high, k, r) in &specs {
            for val in (low..high).step_by(3) {
                enc.signed_subexp(low, high, k, r, val);
            }
        }
        let data = enc.finish();
        let mut dec = SymbolDecoder::new(&data, true).unwrap();
        for n in [2u32, 3, 5, 7, 16, 40, 128] {
            for v in 0..n {
                assert_eq!(read_ns(&mut dec, n), v, "ns({n}, {v})");
            }
        }
        for &(low, high, k, r) in &specs {
            for val in (low..high).step_by(3) {
                assert_eq!(
                    read_signed_subexp(&mut dec, low, high, k, r),
                    val,
                    "signed_subexp({low}..{high}, k={k}, r={r}, {val})"
                );
            }
        }
        dec.finish().unwrap();
    }
}
