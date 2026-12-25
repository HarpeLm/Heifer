//! Deflate (RFC 1951) in its zlib wrapper (RFC 1950), both ways, for the heifer codecs whose files
//! contain such data: PNG and TIFF.
//!
//! All code is safe Rust (`#![forbid(unsafe_code)]`), and damaged data return an [`Error`].
//!
//! ```
//! let data = b"heifer heifer heifer".repeat(10);
//! let mut compressed = Vec::new();
//! heifer_deflate::encode(&data, &mut compressed);
//! let mut decoded = vec![0; data.len()];
//! heifer_deflate::decode(&compressed, &mut decoded)?;
//! assert_eq!(decoded, data);
//! # Ok::<(), heifer_deflate::Error>(())
//! ```

#![forbid(unsafe_code)]

mod deflate;
mod inflate;
mod optimal;
mod parts;

pub use deflate::encode;
pub use inflate::{Inflate, copy, decode, decode_to_vec};
pub use parts::{Level, encode_part, join_adler32};

/// Why data could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data are damaged, or end too early.
    Corrupt,
    /// The decompressed data are larger than allowed.
    TooLarge,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Corrupt => "damaged Deflate data",
            Self::TooLarge => "decompressed data exceed the limit",
        })
    }
}

impl std::error::Error for Error {}

pub(crate) const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
pub(crate) const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
pub(crate) const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
pub(crate) const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// Order in which the lengths of the code length code are stored.
pub(crate) const LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// The lengths of the fixed literal/length code.
pub(crate) fn fixed_lengths() -> [u8; 288] {
    let mut lengths = [8u8; 288];
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    lengths
}

/// The Adler-32 checksum of `data`.
pub fn adler32(data: &[u8]) -> u32 {
    adler32_from(1, data)
}

/// Goes on with a checksum, in rows of 32 bytes so that the compiler vectorizes it.
pub(crate) fn adler32_from(sum: u32, data: &[u8]) -> u32 {
    const MODULO: u32 = 65521;
    let (mut a, mut b) = (sum & 0xFFFF, sum >> 16);
    // 5536 bytes: the most that cannot overflow `b`, rounded down to whole rows.
    for part in data.chunks(5536) {
        let (rows, rest) = part.as_chunks::<32>();
        // The sum of each column, and the sum of what it was before each row.
        let mut sums = [0u16; 32];
        let mut earlier = [0u32; 32];
        for rows in rows.chunks(16) {
            // Those of 16 rows alone fit in 16 bits.
            let (mut new, mut before) = ([0u16; 32], [0u16; 32]);
            for row in rows {
                for ((new, before), &byte) in new.iter_mut().zip(&mut before).zip(row) {
                    *before += *new;
                    *new += u16::from(byte);
                }
            }
            for i in 0..32 {
                earlier[i] += rows.len() as u32 * u32::from(sums[i]) + u32::from(before[i]);
                sums[i] += new[i];
            }
        }
        b += 32 * (a * rows.len() as u32 + earlier.iter().sum::<u32>());
        for (&sum, weight) in sums.iter().zip((1..=32).rev()) {
            a += u32::from(sum);
            b += weight * u32::from(sum);
        }
        for &byte in rest {
            a += u32::from(byte);
            b += a;
        }
        a %= MODULO;
        b %= MODULO;
    }
    b << 16 | a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deflate::code_lengths;

    fn round_trip(input: &[u8]) -> usize {
        let mut encoded = Vec::new();
        encode(input, &mut encoded);
        let mut decoded = vec![0; input.len()];
        decode(&encoded, &mut decoded).unwrap();
        assert!(decoded == input);
        encoded.len()
    }

    #[test]
    fn round_trips_stored_fixed_and_dynamic_blocks() {
        let mut state = 1u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 24
        };
        let noise: Vec<u8> = (0..200_000).map(|_| random() as u8).collect();
        let skewed: Vec<u8> = (0..300_000)
            .map(|_| (random().leading_zeros() * 3) as u8)
            .collect();
        let far: Vec<u8> = [&noise[..40_000], &noise[..40_000], &noise[8_000..39_000]].concat();
        for length in 0..300 {
            round_trip(&noise[..length]);
            round_trip(&vec![7; length]);
            round_trip(&skewed[..length]);
        }
        assert!(round_trip(&noise) < 200_100);
        assert!(round_trip(&skewed) < 120_000);
        // The second part is out of the window, the third one is just inside.
        assert!(round_trip(&far) < 82_000);
        assert!(round_trip(&vec![0; 1_000_000]) < 1_200);
        let pattern: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        assert!(round_trip(&pattern) < 1_500);
    }

    #[test]
    fn encoded_bytes_do_not_change() {
        // Lengths and checksums of what version 1.0.0 of heifer-tiff wrote.
        let mut state = 1u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let noise: Vec<u8> = (0..70_000).map(|_| random()).collect();
        let mixed: Vec<u8> = (0..400_000usize)
            .map(|at| match at / 1000 % 4 {
                0 => 0,
                1 => random().leading_zeros() as u8,
                2 => ((at * at) >> 9) as u8 & 31,
                _ => (at % 37) as u8,
            })
            .collect();
        let results = [&noise[..], &mixed, &noise[..5]].map(|input| {
            let mut encoded = Vec::new();
            encode(input, &mut encoded);
            (encoded.len(), adler32(&encoded))
        });
        assert_eq!(
            results,
            [
                (70_021, 3_627_357_906),
                (47_864, 888_598_023),
                (13, 760_546_783)
            ]
        );
    }

    #[test]
    fn damaged_streams_are_errors() {
        let input: Vec<u8> = (0..5000u32).map(|i| ((i * i) >> 5) as u8).collect();
        let mut encoded = Vec::new();
        encode(&input, &mut encoded);
        // Without its last bits, a stream may still have all of its output.
        for length in 0..encoded.len() - 4 {
            let mut out = vec![0; input.len()];
            let result = decode(&encoded[..length], &mut out);
            assert!(result.is_err() || out == input, "{length}");
            assert!(result.is_err() || length + 6 >= encoded.len(), "{length}");
        }
        // The checksum notices what the codes let through, unless the output is full too early.
        let unnoticed = (2..encoded.len())
            .filter(|&index| {
                let mut damaged = encoded.clone();
                damaged[index] ^= 0x10;
                decode(&damaged, &mut vec![0; input.len()]).is_ok()
            })
            .count();
        assert!(
            unnoticed < encoded.len() / 2,
            "{unnoticed} of {}",
            encoded.len()
        );
        let mut out = vec![0; input.len()];
        // Too short for the output, and longer than it.
        assert!(decode(&encoded, &mut vec![0; input.len() + 1]).is_err());
        let mut start = vec![0; 1234];
        decode(&encoded, &mut start).unwrap();
        assert_eq!(start, input[..1234]);
        // What follows the wanted data is not looked at, whatever it is.
        let first = [&encoded[..2], &[0, 3, 0, 252, 255, 1, 2, 3][..]].concat();
        for rest in [
            &[][..],
            &[0xFF; 9],
            &[0; 9],
            &[5, 0, 0],
            &[3],
            &[0x63, 0xFF, 0xFF],
        ] {
            let stream = [&first[..], rest].concat();
            let mut start = [0; 3];
            decode(&stream, &mut start).unwrap();
            assert_eq!(start, [1, 2, 3]);
            assert!(decode(&stream, &mut [0; 99]).is_err());
        }
        // But a wrong checksum is, after an end.
        let ended = [&first[..], &[3, 0, 0, 13, 0, 7]].concat();
        assert!(decode(&ended, &mut [0; 3]).is_ok());
        let ended = [&first[..], &[3, 0, 0, 13, 0, 8]].concat();
        assert!(decode(&ended, &mut [0; 3]).is_err());
        // Without the zlib wrapper.
        decode(&encoded[2..encoded.len() - 4], &mut out).unwrap();
        assert_eq!(out, input);
    }

    #[test]
    fn adler32_follows_its_definition() {
        let noise: Vec<u8> = (0..12_000u32).map(|i| ((i * i) >> 7) as u8).collect();
        for data in [vec![255; 12_000], noise] {
            for length in [0, 1, 31, 32, 511, 512, 513, 5535, 5536, 5537, 12_000] {
                let (mut a, mut b) = (65_520, 65_520);
                for &byte in &data[..length] {
                    a = (a + u32::from(byte)) % 65_521;
                    b = (b + a) % 65_521;
                }
                let sum = adler32_from((65_520 << 16) | 65_520, &data[..length]);
                assert_eq!(sum, (b << 16) | a, "{length}");
            }
        }
    }

    #[test]
    fn pieces_give_the_same_data() {
        let input: Vec<u8> = (0..90_000u32)
            .map(|i| {
                if i % 700 < 300 {
                    7
                } else {
                    ((i % 6000 * (i % 6000) * 77) >> 13) as u8
                }
            })
            .collect();
        let mut encoded = Vec::new();
        encode(&input, &mut encoded);
        let stored = [
            &[0x78, 1, 1, 0xF4, 1, 0x0B, 0xFE],
            &input[..500],
            &adler32(&input[..500]).to_be_bytes(),
        ]
        .concat();
        // Literals with short codes, of which two are read at once.
        let mut state = 1u32;
        let noise: Vec<u8> = (0..90_000)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8 % 28
            })
            .collect();
        let mut literals = Vec::new();
        encode(&noise, &mut literals);
        let streams = [
            (&encoded, &input[..]),
            (&stored, &input[..500]),
            (&literals, &noise[..]),
        ];
        for (encoded, input) in streams {
            for piece in [1, 2, 7, 100, 291, 5000, 32768, 80_000] {
                let mut stream = Inflate::new(encoded);
                let mut out = vec![0; input.len()];
                let mut at = 0;
                while at < input.len() {
                    let end = (at + piece).min(input.len());
                    at = stream.fill(&mut out[..end], at).unwrap();
                    assert_eq!(at, end);
                }
                assert!(out == input, "{piece}");
                assert_eq!(stream.finish(), Ok(()));
            }
        }
        let last = encoded.len() - 1;
        encoded[last] ^= 1;
        assert_eq!(decode_to_vec(&encoded, 1 << 20), Err(Error::Corrupt));
    }

    #[test]
    fn fixed_codes_come_back_after_dynamic_ones() {
        // Written by zlib: a fixed block, a dynamic one, and a fixed one.
        let stream = "4a4c4a4e042100000000ffff2c8d8911002108036b4d50a0ff0a6ec173189e25448564cb778b7c54\
            523be8a54b4eb9e16c79e9ed2ed1867731a3587d78101abbb2dfe9580e049d080cc76046d2dca40f\
            eec4ff43bced070000ffff4b4c4a4e042100";
        let stream: Vec<u8> = (0..stream.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&stream[at..at + 2], 16).unwrap())
            .collect();
        let middle = "acaabbabeaabbaabdagaahbcbaaaaebaafabhaababbbbbfbababbebbehbbhahgabafabbcbaacbbbh\
            abfbbbgfhbaafabbaabbhabbbgdccaebbabaabbbaabcbaafbdhaahaaababbbbcbaabbb";
        let data = format!("abcabcab{middle}abcabcab");
        assert_eq!(decode_to_vec(&stream, 1000).unwrap(), data.as_bytes());
    }

    #[test]
    fn few_blocks_are_read_after_the_data() {
        // A stored block of one byte, empty blocks, an empty last one and a wrong checksum.
        let end = |empty: usize| {
            let start = [0x78, 1, 0, 1, 0, 254, 255, 7];
            let blocks = [0, 0, 0, 255, 255].repeat(empty);
            let stream = [&start[..], &blocks, &[1, 0, 0, 255, 255, 0, 0, 0, 0]].concat();
            let mut out = [0];
            let result = decode(&stream, &mut out);
            assert_eq!(out, [7]);
            result
        };
        assert_eq!(end(0), Err(Error::Corrupt));
        assert_eq!(end(40), Err(Error::Corrupt));
        assert_eq!(end(1000), Ok(()));
    }

    #[test]
    fn unknown_lengths_have_a_limit() {
        for length in [0, 1, 1023, 1024, 1025, 70_000] {
            let input = vec![3; length];
            let mut encoded = Vec::new();
            encode(&input, &mut encoded);
            assert_eq!(decode_to_vec(&encoded, length).unwrap(), input);
            assert_eq!(decode_to_vec(&encoded, usize::MAX).unwrap(), input);
            if length > 0 {
                assert_eq!(decode_to_vec(&encoded, length - 1), Err(Error::TooLarge));
            }
            assert!(decode_to_vec(&encoded[..encoded.len() - 5], length).is_err());
        }
    }

    #[test]
    fn code_lengths_respect_the_limit() {
        let mut counts = [0u32; 30];
        let (mut a, mut b) = (1u32, 1u32);
        for count in &mut counts {
            *count = a;
            (a, b) = (b, a + b);
        }
        let lengths = code_lengths(&counts, 15);
        let room: usize = lengths.iter().map(|&length| 1usize << (15 - length)).sum();
        assert_eq!(room, 1 << 15);
        assert!(lengths[29] < lengths[0]);
    }
}
