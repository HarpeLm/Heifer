//! Symbol encoder: the inverse of the multi-symbol arithmetic decoder of AV1 §8.2, as in libaom's
//! `od_ec_encode_q15`. The CDFs adapt with the decoder's own `adapt`, so that both sides keep the
//! same probabilities.

use heifer_av1_dec::symbol::adapt;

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
}

impl SymbolEncoder {
    pub(crate) fn new(disable_cdf_update: bool) -> Self {
        Self {
            low: 0,
            rng: 0x8000,
            cnt: -9,
            precarry: Vec::new(),
            disable_update: disable_cdf_update,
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

    /// Writes `symbol` with a CDF that does not adapt.
    pub(crate) fn symbol_fixed(&mut self, cdf: &[u16], symbol: usize) {
        self.encode(cdf, symbol);
    }

    fn encode(&mut self, cdf: &[u16], symbol: usize) {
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
        self.encode(&[16384, 32768, 0], usize::from(bit));
    }

    /// `read_literal(n)`'s inverse: `n` bits of `value`, most significant first.
    pub(crate) fn literal(&mut self, n: u32, value: u32) {
        for i in (0..n).rev() {
            self.bool(value >> i & 1 == 1);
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
}
