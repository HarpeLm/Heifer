//! Images in the layout a TIFF file stores them in, and the sample types behind them.

use crate::ifd::Endian;

/// An image that keeps the channels and the sample type of its file, unlike the 8- or 16-bit RGBA
/// of [`Image`](crate::Image).
#[derive(Debug, Clone, PartialEq)]
pub struct Samples {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Interleaved samples per pixel: the colours, then any other channel.
    pub channels: u16,
    /// How many of the channels are colours: 1 for gray, or 3 for red, green and blue.
    pub colours: u16,
    /// The channel that is alpha, counting from zero.
    pub alpha: Option<u16>,
    /// The samples, row-major.
    pub data: SampleData,
}

impl Samples {
    /// An image with the usual meaning of its channels: 1 for gray, 2 for gray and alpha, 3 for
    /// RGB, 4 for RGBA. With more, the first one is gray, and the others have no meaning.
    pub fn new(width: u32, height: u32, channels: u16, data: SampleData) -> Self {
        Self {
            width,
            height,
            channels,
            colours: if matches!(channels, 3 | 4) { 3 } else { 1 },
            alpha: matches!(channels, 2 | 4).then(|| channels - 1),
            data,
        }
    }
}

/// The samples of [`Samples`]. Integers use the whole range of their type, whatever the depth of
/// the file; alpha is straight.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SampleData {
    /// From files of 1 to 8 bits per sample.
    U8(Vec<u8>),
    /// From files of 9 to 16 bits per sample.
    U16(Vec<u16>),
    /// From files of 24 or 32 bits per sample.
    U32(Vec<u32>),
    /// From files of 64 bits per sample.
    U64(Vec<u64>),
    /// Signed integers of 8 bits, with their values as they are, like the next ones.
    I8(Vec<i8>),
    /// Signed integers of 16 bits.
    I16(Vec<i16>),
    /// Signed integers of 32 bits.
    I32(Vec<i32>),
    /// Signed integers of 64 bits.
    I64(Vec<i64>),
    /// From floating-point files of 16 or 32 bits per sample, with their values as they are: 0 is
    /// black, and 1 is white, but brighter values are allowed.
    F32(Vec<f32>),
    /// From floating-point files of 64 bits per sample.
    F64(Vec<f64>),
}

/// The type the samples of a strip or tile are unpacked to.
pub(crate) trait Raw: Copy + Default + Send + Sync {
    /// The highest value.
    const FULL: Self;
    /// The highest value of an integer of `bits` bits.
    fn highest(bits: u8) -> Self;
    /// Reads `out.len()` packed samples.
    fn unpack(bytes: &[u8], bits: u8, endian: Endian, out: &mut [Self]);
    /// Appends the samples packed in `bytes`, whose size is a whole number of bytes.
    fn append(bytes: &[u8], bits: u8, endian: Endian, out: &mut Vec<Self>);
    /// The samples as bytes, if they are.
    fn as_bytes(_samples: &mut [Self]) -> Option<&mut [u8]> {
        None
    }
    /// From the full range of 8 bits to that of this type.
    fn from_u8(value: u8) -> Self;
    /// From the full range of 16 bits to that of this type.
    fn from_u16(value: u16) -> Self;
    /// `self` scaled from `0..=from` to `0..=to`.
    fn scale(self, from: Self, to: Self) -> Self;
    /// What `scale` multiplies by, if that is a whole number: much faster than a division.
    fn factor(from: Self, to: Self) -> Option<Self>;
    fn times(self, factor: Self) -> Self;
    /// The bits of a signed integer as an unsigned one whose lowest value is 0.
    fn offset(self) -> Self {
        self
    }
    /// `highest - self`.
    fn invert(self, highest: Self) -> Self;
    /// The light that is left by an ink over black: `(1 - self) * (1 - black)`.
    fn ink(self, black: Self, highest: Self) -> Self;
    /// `self / alpha`: undoes the multiplication of a colour by its alpha.
    fn divide(self, alpha: Self, highest: Self) -> Self;
    /// From the full range to 8 bits.
    fn to_u8(self) -> u8;
    /// To 16 bits: an integer as it is, a floating-point value scaled.
    fn to_u16(self) -> u16;
}

/// Gives `$use` an iterator over integers of 16 bits or more, cut to their 16 high bits. A macro,
/// because each combination has its own type.
macro_rules! high_16_bits {
    ($bytes:expr, $bits:expr, $endian:expr, |$values:ident| $use:expr) => {
        high_16_bits!(@ $bytes, $bits, $endian, |$values| $use,
            (16, 2, |value| value, |value| value),
            (24, 3, |[_, b, c]| [b, c], |[a, b, _]| [a, b]),
            (32, 4, |[_, _, c, d]| [c, d], |[a, b, _, _]| [a, b]),
            (_, 8, |[_, _, _, _, _, _, g, h]| [g, h], |[a, b, _, _, _, _, _, _]| [a, b]))
    };
    (@ $bytes:expr, $bits:expr, $endian:expr, |$values:ident| $use:expr,
        $(($depth:pat, $size:literal, |$l:pat_param| $little:expr, |$b:pat_param| $big:expr)),+) => {
        match ($bits, $endian) {
            $(
                ($depth, Endian::Little) => {
                    let $values = $bytes.as_chunks::<$size>().0.iter()
                        .map(|&$l| u16::from_le_bytes($little));
                    $use;
                }
                ($depth, Endian::Big) => {
                    let $values = $bytes.as_chunks::<$size>().0.iter()
                        .map(|&$b| u16::from_be_bytes($big));
                    $use;
                }
            )+
        }
    };
}

/// Gives `$use` an iterator over floating-point samples, as values of `$type`.
macro_rules! floats {
    ($type:ty, $bytes:expr, $bits:expr, $endian:expr, |$values:ident| $use:expr) => {
        match ($bits, $endian) {
            (16, endian) => {
                let $values = $bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&value| <$type>::from(half(endian.u16(value))));
                $use;
            }
            (64, endian) => {
                let $values = $bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&value| f64::from_bits(endian.u64(value)) as $type);
                $use;
            }
            (_, Endian::Little) => {
                let $values = $bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&value| <$type>::from(f32::from_le_bytes(value)));
                $use;
            }
            (_, Endian::Big) => {
                let $values = $bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&value| <$type>::from(f32::from_be_bytes(value)));
                $use;
            }
        }
    };
}

/// The operations on integers, by way of the type `$wide`, twice as large.
macro_rules! integer_operations {
    ($wide:ty) => {
        const FULL: Self = Self::MAX;
        #[inline(always)]
        fn highest(bits: u8) -> Self {
            Self::MAX >> (Self::BITS - u32::from(bits).min(Self::BITS))
        }
        #[inline(always)]
        fn scale(self, from: Self, to: Self) -> Self {
            let (from, to) = (<$wide>::from(from), <$wide>::from(to));
            ((<$wide>::from(self) * to + from / 2) / from) as Self
        }
        fn factor(from: Self, to: Self) -> Option<Self> {
            (to % from == 0).then_some(to / from)
        }
        #[inline(always)]
        fn times(self, factor: Self) -> Self {
            self.wrapping_mul(factor)
        }
        #[inline(always)]
        fn offset(self) -> Self {
            self ^ (Self::MAX / 2 + 1)
        }
        #[inline(always)]
        fn invert(self, highest: Self) -> Self {
            highest.wrapping_sub(self)
        }
        #[inline(always)]
        fn ink(self, black: Self, highest: Self) -> Self {
            let highest = <$wide>::from(highest);
            let light = |ink| highest.wrapping_sub(<$wide>::from(ink));
            ((light(self) * light(black) + highest / 2) / highest) as Self
        }
        #[inline(always)]
        fn divide(self, alpha: Self, highest: Self) -> Self {
            if alpha == 0 {
                return 0;
            }
            let (alpha, highest) = (<$wide>::from(alpha), <$wide>::from(highest));
            ((<$wide>::from(self) * highest + alpha / 2) / alpha).min(highest) as Self
        }
    };
}

impl Raw for u8 {
    integer_operations!(u32);

    fn unpack(bytes: &[u8], bits: u8, _endian: Endian, out: &mut [Self]) {
        match bits {
            8 => out.copy_from_slice(&bytes[..out.len()]),
            1 => {
                let (samples, rest) = out.as_chunks_mut::<8>();
                for (samples, &byte) in samples.iter_mut().zip(bytes) {
                    *samples = spread(byte);
                }
                if let Some(&byte) = bytes.get(samples.len()) {
                    rest.copy_from_slice(&spread(byte)[..rest.len()]);
                }
            }
            _ => unpack_bits(bytes, bits, out, |value| value as u8),
        }
    }

    fn append(bytes: &[u8], _bits: u8, _endian: Endian, out: &mut Vec<Self>) {
        out.extend_from_slice(bytes);
    }

    fn as_bytes(samples: &mut [Self]) -> Option<&mut [u8]> {
        Some(samples)
    }

    #[inline(always)]
    fn from_u8(value: u8) -> Self {
        value
    }

    #[inline(always)]
    fn from_u16(value: u16) -> Self {
        value.to_u8()
    }

    #[inline(always)]
    fn to_u8(self) -> u8 {
        self
    }

    #[inline(always)]
    fn to_u16(self) -> u16 {
        u16::from(self)
    }
}

impl Raw for u16 {
    integer_operations!(u32);

    fn unpack(bytes: &[u8], bits: u8, endian: Endian, out: &mut [Self]) {
        match bits {
            16 | 24 | 32 | 64 => high_16_bits!(bytes, bits, endian, |values| fill(out, values)),
            _ => unpack_bits(bytes, bits, out, |value| value as u16),
        }
    }

    fn append(bytes: &[u8], bits: u8, endian: Endian, out: &mut Vec<Self>) {
        high_16_bits!(bytes, bits, endian, |values| out.extend(values));
    }

    #[inline(always)]
    fn from_u8(value: u8) -> Self {
        u16::from(value) * 257
    }

    #[inline(always)]
    fn from_u16(value: u16) -> Self {
        value
    }

    #[inline(always)]
    fn to_u8(self) -> u8 {
        ((u32::from(self) * 255 + 32767) / 65535) as u8
    }

    #[inline(always)]
    fn to_u16(self) -> u16 {
        self
    }
}

impl Raw for u32 {
    integer_operations!(u64);

    fn unpack(bytes: &[u8], bits: u8, endian: Endian, out: &mut [Self]) {
        if bits == 24 {
            let values = bytes.as_chunks::<3>().0.iter();
            fill(out, values.map(|&bytes| three_bytes(bytes, endian)));
        } else {
            let values = bytes.as_chunks::<4>().0.iter();
            fill(out, values.map(|&bytes| endian.u32(bytes)));
        }
    }

    fn append(bytes: &[u8], _bits: u8, endian: Endian, out: &mut Vec<Self>) {
        let values = bytes.as_chunks::<4>().0.iter();
        out.extend(values.map(|&bytes| endian.u32(bytes)));
    }

    fn from_u8(value: u8) -> Self {
        Self::from(value) * 0x0101_0101
    }

    fn from_u16(value: u16) -> Self {
        Self::from(value) * 0x0001_0001
    }

    fn to_u8(self) -> u8 {
        self.to_u16().to_u8()
    }

    fn to_u16(self) -> u16 {
        (self >> 16) as u16
    }
}

impl Raw for u64 {
    integer_operations!(u128);

    fn unpack(bytes: &[u8], _bits: u8, endian: Endian, out: &mut [Self]) {
        let values = bytes.as_chunks::<8>().0.iter();
        fill(out, values.map(|&bytes| endian.u64(bytes)));
    }

    fn append(bytes: &[u8], _bits: u8, endian: Endian, out: &mut Vec<Self>) {
        let values = bytes.as_chunks::<8>().0.iter();
        out.extend(values.map(|&bytes| endian.u64(bytes)));
    }

    fn from_u8(value: u8) -> Self {
        Self::from(value) * 0x0101_0101_0101_0101
    }

    fn from_u16(value: u16) -> Self {
        Self::from(value) * 0x0001_0001_0001_0001
    }

    fn to_u8(self) -> u8 {
        self.to_u16().to_u8()
    }

    fn to_u16(self) -> u16 {
        (self >> 48) as u16
    }
}

fn three_bytes([a, b, c]: [u8; 3], endian: Endian) -> u32 {
    match endian {
        Endian::Little => u32::from_le_bytes([a, b, c, 0]),
        Endian::Big => u32::from_be_bytes([0, a, b, c]),
    }
}

macro_rules! floating_point {
    ($($type:ty)+) => {
        $(impl Raw for $type {
    const FULL: Self = 1.0;

    fn highest(_bits: u8) -> Self {
        1.0
    }

    fn unpack(bytes: &[u8], bits: u8, endian: Endian, out: &mut [Self]) {
        floats!($type, bytes, bits, endian, |values| fill(out, values));
    }

    fn append(bytes: &[u8], bits: u8, endian: Endian, out: &mut Vec<Self>) {
        floats!($type, bytes, bits, endian, |values| out.extend(values));
    }

    fn from_u8(value: u8) -> Self {
        <$type>::from(value) / 255.0
    }

    fn from_u16(value: u16) -> Self {
        <$type>::from(value) / 65535.0
    }

    #[inline(always)]
    fn scale(self, _from: Self, _to: Self) -> Self {
        self
    }

    fn factor(_from: Self, _to: Self) -> Option<Self> {
        None
    }

    #[inline(always)]
    fn times(self, _factor: Self) -> Self {
        self
    }

    #[inline(always)]
    fn invert(self, highest: Self) -> Self {
        highest - self
    }

    #[inline(always)]
    fn ink(self, black: Self, highest: Self) -> Self {
        (highest - self) * (highest - black)
    }

    #[inline(always)]
    fn divide(self, alpha: Self, _highest: Self) -> Self {
        if alpha > 0.0 { self / alpha } else { 0.0 }
    }

    // `as` clamps to the range of the integer, and turns NaN into 0.
    #[inline(always)]
    fn to_u8(self) -> u8 {
        self.to_u16().to_u8()
    }

    #[inline(always)]
    fn to_u16(self) -> u16 {
        (self * 65535.0 + 0.5) as u16
    }
})+
    };
}

floating_point!(f32 f64);

fn fill<T>(out: &mut [T], values: impl Iterator<Item = T>) {
    for (sample, value) in out.iter_mut().zip(values) {
        *sample = value;
    }
}

/// The bits of a byte, from the highest one.
#[inline(always)]
fn spread(byte: u8) -> [u8; 8] {
    // One bit in each byte of a word, brought down to the lowest place of it.
    let bits = (u64::from(byte) * 0x0101_0101_0101_0101) & 0x0102_0408_1020_4080;
    ((bits + 0x7F7F_7F7F_7F7F_7F7F) >> 7 & 0x0101_0101_0101_0101).to_le_bytes()
}

/// Unpacks MSB-first samples of at most 16 bits.
fn unpack_bits<T>(bytes: &[u8], bits: u8, out: &mut [T], value: impl Fn(u32) -> T) {
    let bits = u32::from(bits);
    let mut bytes = bytes.iter();
    let (mut buffer, mut count) = (0u32, 0);
    for sample in out {
        while count < bits {
            buffer = buffer << 8 | u32::from(bytes.next().copied().unwrap_or(0));
            count += 8;
        }
        count -= bits;
        *sample = value(buffer >> count & ((1 << bits) - 1));
    }
}

/// Converts an IEEE 754 half-precision value.
fn half(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let magnitude = u32::from(bits & 0x7FFF);
    let value = match magnitude >> 10 {
        // Subnormal: a multiple of 2^-24.
        0 => (magnitude as f32 / 16_777_216.0).to_bits(),
        // Infinity or NaN.
        31 => 0x7F80_0000 | magnitude << 13,
        _ => (magnitude << 13) + ((127 - 15) << 23),
    };
    f32::from_bits(sign | value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_precision_values() {
        for (bits, value) in [
            (0x0000, 0.0),
            (0x3C00, 1.0),
            (0xC000, -2.0),
            (0x3555, 0.333_251_95),
            (0x7BFF, 65504.0),
            (0x0001, 5.960_464_5e-8),
            (0x7C00, f32::INFINITY),
        ] {
            assert_eq!(half(bits), value);
        }
        assert!(half(0x7E00).is_nan());
    }

    #[test]
    fn packed_samples_of_any_depth() {
        let mut out = [0u16; 2];
        u16::unpack(&[0xAB, 0xCD, 0xEF], 12, Endian::Big, &mut out);
        assert_eq!(out, [0xABC, 0xDEF]);
        let mut out = [0u8; 11];
        u8::unpack(&[0b1000_0101, 0b0110_0000], 1, Endian::Big, &mut out);
        assert_eq!(out, [1, 0, 0, 0, 0, 1, 0, 1, 0, 1, 1]);
        let mut out = [0u8; 5];
        u8::unpack(&[0b1100_0101, 0b1111_0000], 3, Endian::Big, &mut out);
        assert_eq!(out, [6, 1, 3, 7, 0]);
    }
}
