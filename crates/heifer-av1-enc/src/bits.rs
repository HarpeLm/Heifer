//! Bit writer for AV1 headers (AV1 §4.10): fixed-size fields, most significant bit first.

/// Writes bits into bytes, most significant bit first.
#[derive(Debug, Default)]
pub(crate) struct BitWriter {
    data: Vec<u8>,
    /// Bits used in the last byte of `data`, 0 when it is full or absent.
    bits: u32,
}

impl BitWriter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// `f(n)`: the `n` low bits of `value`.
    pub(crate) fn f(&mut self, n: u32, value: u32) {
        for i in (0..n).rev() {
            self.bit(value >> i & 1 == 1);
        }
    }

    pub(crate) fn bit(&mut self, bit: bool) {
        if self.bits == 0 {
            self.data.push(0);
        }
        if bit {
            *self.data.last_mut().expect("pushed above") |= 0x80 >> self.bits;
        }
        self.bits = (self.bits + 1) % 8;
    }

    /// `byte_alignment()`: zero bits up to a byte boundary.
    pub(crate) fn byte_align(&mut self) {
        self.bits = 0;
    }

    /// `trailing_bits()`: a one bit, then zero bits up to a byte boundary.
    pub(crate) fn trailing_bits(&mut self) {
        self.bit(true);
        self.byte_align();
    }

    /// The bytes written; a partial last byte is padded with zeros.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

/// `leb128()` of `value`.
pub(crate) fn leb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// An OBU of `obu_type` with a size field and no extension.
pub(crate) fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![obu_type << 3 | 2];
    leb128(&mut out, payload.len());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_packed_msb_first() {
        let mut w = BitWriter::new();
        w.f(3, 0b101);
        w.f(4, 0b1110);
        w.trailing_bits();
        w.f(8, 0xAB);
        assert_eq!(w.into_bytes(), [0b1011_1101, 0xAB]);
        let mut out = Vec::new();
        leb128(&mut out, 300);
        assert_eq!(out, [0xAC, 0x02]);
    }
}
