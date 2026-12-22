//! Strip and tile compression and decompression: none, PackBits, LZW and Deflate.

use std::collections::HashMap;

use crate::error::Error;
use crate::tags::Compression;

pub(crate) fn decompress(
    compression: Compression,
    input: &[u8],
    expected: usize,
) -> Result<Vec<u8>, Error> {
    match compression {
        Compression::None => {
            let bytes = input.get(..expected).ok_or(Error::Decompression)?;
            Ok(bytes.to_vec())
        }
        Compression::PackBits => decode_packbits(input, expected),
        Compression::Lzw => decode_lzw(input, expected),
        Compression::Deflate => decode_deflate(input, expected),
        Compression::Other(value) => Err(Error::UnsupportedCompression(value)),
    }
}

pub(crate) fn compress(compression: Compression, input: &[u8]) -> Result<Vec<u8>, Error> {
    match compression {
        Compression::None => Ok(input.to_vec()),
        Compression::PackBits => Ok(encode_packbits(input)),
        Compression::Lzw => Ok(encode_lzw(input)),
        Compression::Deflate => encode_deflate(input),
        Compression::Other(value) => Err(Error::UnsupportedCompression(value)),
    }
}

fn decode_packbits(input: &[u8], expected: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(expected);
    let mut index = 0;
    while out.len() < expected && index < input.len() {
        let header = input[index] as i8;
        index += 1;
        if header >= 0 {
            let count = header as usize + 1;
            let end = index.checked_add(count).ok_or(Error::Decompression)?;
            let bytes = input.get(index..end).ok_or(Error::Decompression)?;
            let take = count.min(expected - out.len());
            out.extend_from_slice(&bytes[..take]);
            index = end;
        } else if header != -128 {
            let count = (-(header as i32)) as usize + 1;
            let value = *input.get(index).ok_or(Error::Decompression)?;
            index += 1;
            let take = count.min(expected - out.len());
            out.resize(out.len() + take, value);
        }
    }
    if out.len() < expected {
        return Err(Error::Decompression);
    }
    Ok(out)
}

fn encode_packbits(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 128 + 1);
    let mut index = 0;
    while index < input.len() {
        let run = run_length(input, index);
        if run >= 3 {
            // A run header is -(count - 1), from 0xFF (2 bytes) to 0x81 (128 bytes).
            out.push((1i16 - run as i16) as i8 as u8);
            out.push(input[index]);
            index += run;
            continue;
        }
        // Literal run: stop before the next run of at least 3 equal bytes.
        let start = index;
        let limit = (start + 128).min(input.len());
        while index < limit && run_length(input, index) < 3 {
            index += 1;
        }
        let count = index - start;
        out.push((count - 1) as u8);
        out.extend_from_slice(&input[start..index]);
    }
    out
}

fn run_length(input: &[u8], start: usize) -> usize {
    let value = input[start];
    let limit = (start + 128).min(input.len());
    let mut end = start + 1;
    while end < limit && input[end] == value {
        end += 1;
    }
    end - start
}

/// TIFF LZW (compression 5): MSB-first codes, clear 256, end 257, early code-size change.
fn decode_lzw(input: &[u8], expected: usize) -> Result<Vec<u8>, Error> {
    const CLEAR: u16 = 256;
    const END: u16 = 257;
    const FIRST: u16 = 258;
    const MAX: usize = 4096;

    let mut prefix = [0u16; MAX];
    let mut suffix = [0u8; MAX];
    let mut next_code = FIRST;
    let mut code_size = 9u8;
    let mut previous: Option<u16> = None;
    let mut previous_entry: Vec<u8> = Vec::new();
    let mut entry: Vec<u8> = Vec::new();
    let mut stack: Vec<u8> = Vec::new();
    let mut out = Vec::with_capacity(expected);
    let mut bits = BitReader::new(input);

    loop {
        let code = bits.read(code_size)?;
        if code == CLEAR {
            next_code = FIRST;
            code_size = 9;
            previous = None;
            previous_entry.clear();
            continue;
        }
        if code == END {
            break;
        }

        entry.clear();
        if code < next_code {
            if code < 256 {
                entry.push(code as u8);
            } else {
                let index = code as usize;
                if index >= MAX {
                    return Err(Error::Decompression);
                }
                stack.clear();
                let mut current = code;
                loop {
                    if current < 256 {
                        stack.push(current as u8);
                        break;
                    }
                    let at = current as usize;
                    if at >= MAX || stack.len() >= MAX {
                        return Err(Error::Decompression);
                    }
                    stack.push(suffix[at]);
                    current = prefix[at];
                }
                entry.extend(stack.iter().rev().copied());
            }
        } else if code == next_code {
            let first = *previous_entry.first().ok_or(Error::Decompression)?;
            entry.extend_from_slice(&previous_entry);
            entry.push(first);
        } else {
            return Err(Error::Decompression);
        }

        let room = expected.saturating_sub(out.len());
        if room == 0 {
            break;
        }
        if entry.len() > room {
            out.extend_from_slice(&entry[..room]);
            break;
        }
        out.extend_from_slice(&entry);

        if let Some(previous_code) = previous {
            if (next_code as usize) < MAX {
                prefix[next_code as usize] = previous_code;
                suffix[next_code as usize] = *entry.first().ok_or(Error::Decompression)?;
                next_code += 1;
                // TIFF switches one code early: the decoder reads the wider width once
                // `next_code` reaches `(1 << code_size) - 1`.
                if code_size < 12 && next_code == (1u16 << code_size) - 1 {
                    code_size += 1;
                }
            }
        }
        previous = Some(code);
        previous_entry.clear();
        previous_entry.extend_from_slice(&entry);
    }

    if out.len() < expected {
        return Err(Error::Decompression);
    }
    Ok(out)
}

fn encode_lzw(input: &[u8]) -> Vec<u8> {
    const CLEAR: u16 = 256;
    const END: u16 = 257;
    const FIRST: u16 = 258;
    const MAX: u16 = 4096;

    let mut writer = BitWriter::new();
    let mut table: HashMap<(u16, u8), u16> = HashMap::with_capacity(4096);
    let mut code_size = 9u8;
    let mut next_code = FIRST;
    writer.write(CLEAR, code_size);

    let Some((&first, rest)) = input.split_first() else {
        writer.write(END, code_size);
        return writer.finish();
    };
    let mut prefix = u16::from(first);
    for &byte in rest {
        if let Some(&code) = table.get(&(prefix, byte)) {
            prefix = code;
            continue;
        }
        writer.write(prefix, code_size);
        if next_code < MAX {
            table.insert((prefix, byte), next_code);
            next_code += 1;
            // The encoder's table is one code ahead of the decoder's, so the early change
            // happens at `1 << code_size` here instead of `(1 << code_size) - 1` there.
            if code_size < 12 && next_code == (1u16 << code_size) {
                code_size += 1;
            }
            if next_code == MAX - 1 {
                writer.write(CLEAR, code_size);
                table.clear();
                next_code = FIRST;
                code_size = 9;
            }
        } else {
            writer.write(CLEAR, code_size);
            table.clear();
            next_code = FIRST;
            code_size = 9;
        }
        prefix = u16::from(byte);
    }
    writer.write(prefix, code_size);
    writer.write(END, code_size);
    writer.finish()
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read(&mut self, count: u8) -> Result<u16, Error> {
        let total = self.data.len().checked_mul(8).ok_or(Error::Decompression)?;
        let end = self
            .bit
            .checked_add(count as usize)
            .ok_or(Error::Decompression)?;
        if end > total {
            return Err(Error::Decompression);
        }
        let mut value = 0u16;
        for _ in 0..count {
            let byte = self.data[self.bit / 8];
            let shift = 7 - (self.bit % 8);
            value = (value << 1) | u16::from((byte >> shift) & 1);
            self.bit += 1;
        }
        Ok(value)
    }
}

struct BitWriter {
    out: Vec<u8>,
    buffer: u32,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            buffer: 0,
            bits: 0,
        }
    }

    fn write(&mut self, value: u16, count: u8) {
        let width = u32::from(count);
        let mask = (1u32 << width) - 1;
        self.buffer = (self.buffer << width) | (u32::from(value) & mask);
        self.bits += count;
        while self.bits >= 8 {
            let shift = self.bits - 8;
            self.out.push((self.buffer >> shift) as u8);
            self.bits -= 8;
            self.buffer = if self.bits == 0 {
                0
            } else {
                self.buffer & ((1u32 << self.bits) - 1)
            };
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.buffer << (8 - self.bits)) as u8);
        }
        self.out
    }
}

#[cfg(feature = "deflate")]
fn decode_deflate(input: &[u8], expected: usize) -> Result<Vec<u8>, Error> {
    use miniz_oxide::inflate::{decompress_to_vec_with_limit, decompress_to_vec_zlib_with_limit};

    let mut out = decompress_to_vec_zlib_with_limit(input, expected)
        .or_else(|_| decompress_to_vec_with_limit(input, expected))
        .map_err(|_| Error::Decompression)?;
    if out.len() < expected {
        return Err(Error::Decompression);
    }
    out.truncate(expected);
    Ok(out)
}

#[cfg(not(feature = "deflate"))]
fn decode_deflate(_input: &[u8], _expected: usize) -> Result<Vec<u8>, Error> {
    Err(Error::UnsupportedCompression(8))
}

#[cfg(feature = "deflate")]
fn encode_deflate(input: &[u8]) -> Result<Vec<u8>, Error> {
    Ok(miniz_oxide::deflate::compress_to_vec_zlib(input, 6))
}

#[cfg(not(feature = "deflate"))]
fn encode_deflate(_input: &[u8]) -> Result<Vec<u8>, Error> {
    Err(Error::UnsupportedCompression(8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packbits_round_trip_patterns() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![1],
            vec![1, 2, 3],
            vec![7; 2],
            vec![7; 3],
            vec![7; 128],
            vec![7; 129],
            vec![7; 300],
            (0..=255).cycle().take(1000).collect(),
            [vec![9; 128], (0..50).collect(), vec![4; 128], vec![1, 2]].concat(),
        ];
        for case in cases {
            let encoded = encode_packbits(&case);
            let decoded = decode_packbits(&encoded, case.len()).unwrap();
            assert_eq!(decoded, case);
        }
    }

    #[test]
    fn lzw_round_trip_boundaries() {
        // Exercise dictionary growth across the 9/10/11/12-bit width changes and the table
        // reset threshold with random-looking data.
        let mut state = 0x1234_5678u32;
        let mut pseudo = Vec::with_capacity(200_000);
        for _ in 0..200_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pseudo.push((state >> 24) as u8);
        }
        let repetitive: Vec<u8> = (0..100_000).map(|i| (i % 7) as u8).collect();
        let runs = vec![42u8; 100_000];
        for case in [pseudo, repetitive, runs, vec![], vec![1], vec![1, 2]] {
            let encoded = encode_lzw(&case);
            let decoded = decode_lzw(&encoded, case.len()).unwrap();
            assert_eq!(decoded, case);
        }
    }

    #[test]
    fn deflate_round_trip() {
        let input: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        let encoded = compress(Compression::Deflate, &input);
        match encoded {
            Ok(encoded) => {
                let decoded = decompress(Compression::Deflate, &encoded, input.len()).unwrap();
                assert_eq!(decoded, input);
            }
            Err(Error::UnsupportedCompression(8)) => {}
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn malformed_packbits_and_lzw_fail() {
        assert_eq!(
            decompress(Compression::PackBits, &[0x05, 1], 6),
            Err(Error::Decompression)
        );
        assert_eq!(
            decompress(Compression::Lzw, &[0xff, 0xff], 10),
            Err(Error::Decompression)
        );
        assert!(matches!(
            decompress(Compression::Deflate, &[0, 1, 2], 4),
            Err(Error::Decompression) | Err(Error::UnsupportedCompression(8))
        ));
    }
}
