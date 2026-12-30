//! Writing of headers and NAL units.

/// Bits of a header, with the names of the descriptors of H.265.
#[derive(Clone, Default)]
pub struct Bits {
    pub bytes: Vec<u8>,
    len: usize,
}

impl Bits {
    pub fn u(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            if self.len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            self.bytes[self.len / 8] |= ((v >> i & 1) as u8) << (7 - self.len % 8);
            self.len += 1;
        }
    }

    pub fn flag(&mut self, v: bool) -> bool {
        self.u(1, v.into());
        v
    }

    pub fn ue(&mut self, v: u32) {
        let n = 32 - (v + 1).leading_zeros();
        self.u(n - 1, 0);
        self.u(n, v + 1);
    }

    pub fn se(&mut self, v: i32) {
        self.ue(if v > 0 {
            2 * v as u32 - 1
        } else {
            2 * v.unsigned_abs()
        });
    }

    /// A 1, then zeros up to the next byte.
    pub fn end(&mut self) {
        self.u(1, 1);
        self.len = self.bytes.len() * 8;
    }
}

/// `data` with the bytes that prevent start codes inside of it.
pub fn escape(data: &[u8]) -> Vec<u8> {
    let (mut out, mut zeros) = (Vec::new(), 0);
    for &byte in data {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    if out.last() == Some(&0) {
        out.push(3);
    }
    out
}

pub fn nal(unit_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, unit_type << 1, 1];
    out.extend(escape(body));
    out
}

#[derive(Clone)]
pub struct Random(pub u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        let mut random = Self((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..9 {
            random.below(1);
        }
        random
    }

    pub fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as u32 % n
    }

    /// From `a` to `b`, both included.
    pub fn between(&mut self, a: i32, b: i32) -> i32 {
        a + self.below((b - a + 1) as u32) as i32
    }

    pub fn percent(&mut self, chance: u32) -> bool {
        self.below(100) < chance
    }

    pub fn one_of<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len() as u32) as usize]
    }
}
