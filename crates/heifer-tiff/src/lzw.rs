//! TIFF LZW (compression 5): MSB-first codes of 9 to 12 bits that widen one code early.

use crate::error::Error;

const CLEAR: usize = 256;
const END: usize = 257;
const FIRST: usize = 258;
const MAX: usize = 4096;

/// Decodes `input` until `out` is full.
///
/// Every string of the table is the previous string plus one byte, so it already lies in the
/// output: the table only stores where, and a code is one copy.
pub(crate) fn decode(input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    // The first code clears the table: this is how it starts if the bits are in the other order.
    if matches!(input, [0, second, ..] if second & 1 == 1) {
        decode_codes::<true>(input, out)
    } else {
        decode_codes::<false>(input, out)
    }
}

/// With `OLD`, the codes are LSB-first and widen when they must, not one code early: files from
/// before TIFF 6.0 are like that.
fn decode_codes<const OLD: bool>(input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    // Start in the output (low 48 bits) and length (high 16 bits) of the string of each code.
    let mut table = [0u64; MAX];
    let mut next = FIRST;
    let mut width = 9u32;
    let mut previous: Option<(usize, usize)> = None;
    let mut buffer = 0u64;
    let mut bits = 0u32;
    let mut position = 0;
    let mut at = 0;

    while at < out.len() {
        if bits < width {
            if OLD {
                while bits < width {
                    let byte = *input.get(position).ok_or(Error::Decompression)?;
                    buffer |= u64::from(byte) << bits;
                    position += 1;
                    bits += 8;
                }
            } else if let Some(bytes) = input
                .get(position..)
                .and_then(|rest| rest.first_chunk::<4>())
            {
                buffer = (buffer << 32) | u64::from(u32::from_be_bytes(*bytes));
                position += 4;
                bits += 32;
            } else {
                while bits < width {
                    let byte = *input.get(position).ok_or(Error::Decompression)?;
                    buffer = (buffer << 8) | u64::from(byte);
                    position += 1;
                    bits += 8;
                }
            }
        }
        bits -= width;
        let code = if OLD {
            let code = buffer as usize & ((1 << width) - 1);
            buffer >>= width;
            code
        } else {
            (buffer >> bits) as usize & ((1 << width) - 1)
        };

        let start = at;
        if code < 256 {
            out[at] = code as u8;
            at += 1;
        } else if code == CLEAR {
            next = FIRST;
            width = 9;
            previous = None;
            continue;
        } else if code == END {
            break;
        } else {
            let (from, length) = if code < next {
                let entry = table[code & (MAX - 1)];
                ((entry & 0xFFFF_FFFF_FFFF) as usize, (entry >> 48) as usize)
            } else if let (true, Some((from, length))) = (code == next, previous) {
                // The string being defined: the previous one plus its own first byte, which is
                // the byte this copy writes first.
                (from, length + 1)
            } else {
                return Err(Error::Decompression);
            };
            at = copy(out, from, at, length);
        }

        if let Some((from, length)) = previous {
            if next < MAX {
                table[next] = from as u64 | ((length as u64 + 1) << 48);
                next += 1;
                if next == (1 << width) - usize::from(!OLD) && width < 12 {
                    width += 1;
                }
            }
        }
        previous = Some((start, at - start));
    }
    if at < out.len() {
        return Err(Error::Decompression);
    }
    Ok(())
}

/// Copies `length` bytes from `from` to `at` (`from < at`), stopping at the end of `out`. Returns
/// the end of the copy.
#[inline]
fn copy(out: &mut [u8], from: usize, at: usize, length: usize) -> usize {
    let distance = at - from;
    // Most strings are short: one 16-byte copy whose excess the next code overwrites.
    if length <= 16 && distance >= 16 && at + 16 <= out.len() {
        out.copy_within(from..from + 16, at);
        return at + length;
    }
    let end = (at + length).min(out.len());
    let apart = distance.min(end - at);
    out.copy_within(from..from + apart, at);
    for index in at + apart..end {
        out[index] = out[index - distance];
    }
    end
}

/// Encodes `input` as one strip, appended to `out`.
pub(crate) fn encode(input: &[u8], out: &mut Vec<u8>) {
    let mut writer = Writer {
        out,
        buffer: 0,
        bits: 0,
    };
    writer.put(CLEAR, 9);
    let Some((&first, rest)) = input.split_first() else {
        writer.put(END, 9);
        return writer.finish();
    };

    // Open addressing: prefix code and byte (20 bits) above the code of the string (12 bits).
    // No string has code 0, so 0 marks a free slot.
    const SLOTS: usize = 1 << 14;
    let mut slots = vec![0u32; SLOTS];
    let slots: &mut [u32; SLOTS] = slots.as_mut_slice().try_into().expect("SLOTS entries");
    let mut next = FIRST;
    let mut width = 9;
    let mut prefix = usize::from(first);
    'bytes: for &byte in rest {
        let key = (prefix as u32) << 8 | u32::from(byte);
        let mut slot = (key.wrapping_mul(0x9E37_79B1) >> 18) as usize;
        loop {
            let entry = slots[slot & (SLOTS - 1)];
            if entry >> 12 == key && entry != 0 {
                prefix = (entry & 0xFFF) as usize;
                continue 'bytes;
            }
            if entry == 0 {
                break;
            }
            slot += 1;
        }
        writer.put(prefix, width);
        slots[slot & (SLOTS - 1)] = key << 12 | next as u32;
        next += 1;
        // The table is one code ahead of the decoder's, which widens at `(1 << width) - 1`.
        if next == 1 << width {
            width += 1;
        }
        if next == MAX - 1 {
            writer.put(CLEAR, width);
            slots.fill(0);
            next = FIRST;
            width = 9;
        }
        prefix = usize::from(byte);
    }
    writer.put(prefix, width);
    // The decoder defines one more string after that code, and may widen.
    if next + 1 == 1 << width {
        width += 1;
    }
    writer.put(END, width);
    writer.finish();
}

struct Writer<'a> {
    out: &'a mut Vec<u8>,
    buffer: u64,
    bits: u32,
}

impl Writer<'_> {
    #[inline]
    fn put(&mut self, code: usize, width: u32) {
        self.buffer = (self.buffer << width) | code as u64;
        self.bits += width;
        if self.bits >= 32 {
            self.bits -= 32;
            let word = (self.buffer >> self.bits) as u32;
            self.out.extend_from_slice(&word.to_be_bytes());
        }
    }

    fn finish(self) {
        let bytes = self.bits.div_ceil(8);
        let word = (self.buffer << (bytes * 8 - self.bits)) as u32;
        self.out
            .extend_from_slice(&word.to_be_bytes()[4 - bytes as usize..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_codes_are_reversed_and_widen_late() {
        // Bytes as they are: each one still defines a code, so the width grows.
        let bytes: Vec<u8> = (0..3000).map(|i| (i * i / 7) as u8).collect();
        let mut codes = vec![(CLEAR, 9)];
        for (index, &byte) in bytes.iter().enumerate() {
            let defined = FIRST + index.saturating_sub(1);
            codes.push((byte.into(), (defined.ilog2() + 1).max(9)));
        }
        // Padding.
        codes.push((0, 16));
        let mut packed = Vec::new();
        let (mut buffer, mut bits) = (0u32, 0);
        for (code, width) in codes {
            buffer |= (code as u32) << bits;
            bits += width;
            while bits >= 8 {
                packed.push(buffer as u8);
                buffer >>= 8;
                bits -= 8;
            }
        }
        let mut out = vec![0; bytes.len()];
        decode(&packed, &mut out).unwrap();
        assert_eq!(out, bytes);
    }

    #[test]
    fn round_trips_every_width_and_reset() {
        let mut state = 0x1234_5678u32;
        let mut noise = Vec::new();
        for _ in 0..200_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            noise.push((state >> 24) as u8);
        }
        let mut cases = vec![
            (0..100_000).map(|i| (i % 7) as u8).collect(),
            vec![42; 100_000],
            vec![],
        ];
        // Every length, so that the end code falls on every width change.
        cases.extend((1..5000).map(|length| noise[..length].to_vec()));
        cases.push(noise);
        for case in cases {
            let mut encoded = Vec::new();
            encode(&case, &mut encoded);
            let mut decoded = vec![0; case.len()];
            decode(&encoded, &mut decoded).unwrap();
            assert_eq!(decoded, case);
        }
    }

    #[test]
    fn malformed_streams_are_errors() {
        for input in [
            &[][..],
            &[0xFF, 0xFF],
            &[0x80],
            &[0x80, 0x40, 0x40, 0xFF, 0xFF],
        ] {
            assert_eq!(decode(input, &mut [0; 10]), Err(Error::Decompression));
        }
    }
}
